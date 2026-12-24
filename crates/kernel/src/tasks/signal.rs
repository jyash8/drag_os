use super::*;

use crate::arch::x86_64::abi::StackT;

pub enum Delivery {
    None,
    Handled,
    Die(i32),
    Stopped,
}

// ── Alternate signal stack (sigaltstack(2), SA_ONSTACK) ─────────────────
// Linux uapi values: include/uapi/linux/signal.h + asm-generic/signal-defs.h.
/// `ss_flags`: the thread is executing on the alternate stack. Read-only:
/// derived from the user stack pointer, never stored (Linux `sas_ss_flags`).
pub const SS_ONSTACK: i32 = 1;
/// `ss_flags`: no alternate stack is installed.
pub const SS_DISABLE: i32 = 2;
/// `ss_flags`: disarm the alternate stack while a handler runs; sigreturn
/// re-arms it from the ucontext saved at delivery. Linux `(1U << 31)`.
pub const SS_AUTODISARM: i32 = i32::MIN;
/// `sa_flags`: run the handler on the alternate stack.
pub const SA_ONSTACK: u64 = 0x0800_0000;
/// Minimum `ss_size` for an enabled alternate stack. Linux keeps the
/// historical 2048 even though an XSAVE signal frame can exceed it.
pub const MINSIGSTKSZ: u64 = 2048;

/// Linux `__on_sig_stack`: `sp` lies inside `(ss_sp, ss_sp + ss_size]`.
/// The half-open-at-the-bottom interval is why `sp == ss_sp + ss_size`
/// (the initial frame top) counts as on-stack.
pub fn on_sig_stack_raw(ss: &StackT, sp: u64) -> bool {
    ss.ss_size != 0 && sp > ss.ss_sp && sp - ss.ss_sp <= ss.ss_size
}

/// Linux `on_sig_stack`: like [`on_sig_stack_raw`], but an
/// `SS_AUTODISARM` stack reports "not on it": by construction it is
/// disarmed for the whole handler, so the kernel cannot be on it unless
/// user state is corrupted.
pub fn on_sig_stack(ss: &StackT, sp: u64) -> bool {
    if ss.ss_flags & SS_AUTODISARM != 0 {
        return false;
    }
    on_sig_stack_raw(ss, sp)
}

/// Linux `sas_ss_flags`: the read-only view of the alternate stack at `sp`.
pub fn sas_ss_flags(ss: &StackT, sp: u64) -> i32 {
    if ss.ss_size == 0 {
        return SS_DISABLE;
    }
    if on_sig_stack(ss, sp) {
        SS_ONSTACK
    } else {
        0
    }
}

/// Linux `do_sigaltstack`: install `new` (when `Some`) on `t` and return the
/// previous settings. `sp` is the caller's user stack pointer; `SS_ONSTACK`
/// in the returned flags is derived from it, never stored.
///
/// The errno order is Linux's: `EPERM` while running on the stack, `EINVAL`
/// for unknown flag bits, `ENOMEM` for an undersized enabled stack. The
/// no-op short-circuit is also Linux's: an identical request succeeds
/// before the size check.
pub fn do_sigaltstack(t: &mut Thread, new: Option<StackT>, sp: u64) -> Result<StackT, u64> {
    let old = StackT {
        ss_sp: t.alt_stack.ss_sp,
        ss_flags: sas_ss_flags(&t.alt_stack, sp) | (t.alt_stack.ss_flags & SS_AUTODISARM),
        ss_size: t.alt_stack.ss_size,
    };
    if let Some(mut ss) = new {
        if on_sig_stack(&t.alt_stack, sp) {
            return Err(crate::syscalls::EPERM);
        }
        // SS_AUTODISARM is the only settable flag bit; SS_ONSTACK is
        // accepted as a mode (legacy interface) but, like Linux, is
        // stored verbatim rather than interpreted.
        let mode = ss.ss_flags & !SS_AUTODISARM;
        if mode != SS_DISABLE && mode != SS_ONSTACK && mode != 0 {
            return Err(crate::syscalls::EINVAL);
        }
        if t.alt_stack.ss_sp == ss.ss_sp
            && t.alt_stack.ss_size == ss.ss_size
            && t.alt_stack.ss_flags == ss.ss_flags
        {
            return Ok(old);
        }
        if mode == SS_DISABLE {
            ss.ss_sp = 0;
            ss.ss_size = 0;
        } else if ss.ss_size < MINSIGSTKSZ {
            return Err(crate::syscalls::ENOMEM);
        }
        t.alt_stack = ss;
    }
    Ok(old)
}

/// Where `deliver_pending` places the signal frame for a given stack
/// base: `(fp_addr, frame_addr)` -- the XSAVE image (64-byte aligned)
/// and the `RtSigFrame` below it (16-byte aligned, minus the 8-byte
/// pretcode slot). This is the single definition of the layout, shared
/// by delivery and the alternate-stack pre-fault, so the two can never
/// disagree about which pages a delivery will touch.
pub fn sigframe_layout(base: u64) -> Option<(u64, u64)> {
    /// Size of the `FP_XSTATE_MAGIC2` trailer.
    const FP_TRAILER: u64 = 4;
    let aligned = base & !0xF;
    // checked_sub guards against integer underflow: a base smaller than
    // the frame would otherwise wrap around into kernel address space.
    let fp = aligned
        .checked_sub(FP_XSTATE_BYTES + FP_TRAILER)
        .map(|a| a & !63u64)?;
    let frame = fp
        .checked_sub(crate::arch::x86_64::abi::RT_SIGFRAME_SIZE)
        .map(|a| (a & !15u64).wrapping_sub(8))?;
    Some((fp, frame))
}

/// Make the pages of `[lo, hi)` mapped+writable, best-effort, touching
/// at most two pages (the most a signal frame can span). `cr3` is the
/// address space the caller will write through: the mapped/writable fast
/// path is judged against it; the demand/COW handling itself runs on the
/// live CR3, which at any pre-delivery safe point is the same address
/// space.
///
/// Read first: a read of a demand page installs it (arriving read-only --
/// zero page or file-backed COW). A kernel uaccess WRITE would just hit
/// the asm fixup and fail silently, so COW is broken through the fault
/// path explicitly (`cow_write_fault`, which takes mm READ and may
/// allocate -- callers must hold no lock).
pub fn prefault_user_pages_writable(lo: u64, hi: u64, cr3: PhysAddr) {
    let mut a = lo & !0xfff;
    let mut n = 0;
    while a < hi && n < 2 {
        n += 1;
        if !crate::memory::space::user_pages_mapped_cr3(cr3, a, 1, true) {
            if crate::memory::uaccess::read::<u8>(a).is_ok() {
                let _ = crate::memory::space::cow_write_fault(
                    a,
                    shared::boot::boot_info::HHDM_BASE.0,
                    0,
                );
            }
        }
        a += 0x1000;
    }
}

/// Pre-fault the alternate-stack pages a pending SA_ONSTACK delivery will
/// write, at a point on the signal path where faulting is still legal.
///
/// Delivery builds the signal frame under the Thread lock (and, from
/// `resume_with_signals`, CPUS/SCHEDULER), where a demand fault would
/// re-enter locks the delivery frame holds and self-deadlock. It
/// therefore requires the frame pages already mapped AND writable, and
/// silently falls back to the normal stack otherwise. After `fork()` the
/// shared alt-stack pages are COW read-only again, so a thread that
/// installed its alt stack before forking would lose SA_ONSTACK delivery;
/// pre-faulting at `sigaltstack(2)` time cannot fix that, because fork
/// re-COWs afterwards. This is the re-fault at a later safe point.
///
/// Callers must hold no scheduler, thread or mm lock (the syscall-return
/// boundary before `deliver_self_signal_sync` takes the thread lock is
/// one). Best-effort: every failure leaves delivery exactly as it was
/// (normal-stack fallback), never losing the signal.
pub fn prefault_altstack_for_delivery(t: &ThreadHandle, user_rsp: u64) {
    // Snapshot under brief locks, then drop them: the COW break below
    // takes the mm lock and can allocate frames, so it must run with no
    // lock held (AGENTS.md §1).
    let (pending, sigmask, proc, alt) = {
        let g = t.lock();
        (g.pending, g.sigmask, g.process.clone(), g.alt_stack)
    };
    // Disabled, or already running on it: delivery would not switch to
    // the alt stack (`sas_ss_flags != 0`), so there is nothing to do.
    if alt.ss_size == 0 || sas_ss_flags(&alt, user_rsp) != 0 {
        return;
    }
    let (want, cr3) = {
        let p = proc.lock();
        let ready = (pending | p.pending) & (!sigmask | SIG_KILLSTOP_MASK);
        let mut want = false;
        let mut bits = ready;
        while bits != 0 {
            let sig = bits.trailing_zeros() as usize;
            bits &= bits - 1;
            let a = p.sigactions[sig];
            if a.sa_handler != crate::arch::x86_64::abi::SIG_DFL
                && a.sa_handler != crate::arch::x86_64::abi::SIG_IGN
                && a.sa_flags & SA_ONSTACK != 0
            {
                want = true;
                break;
            }
        }
        (want, p.cr3)
    };
    if !want {
        return;
    }
    let alt_top = alt.ss_sp.saturating_add(alt.ss_size);
    let Some((fp_addr, frame_addr)) = sigframe_layout(alt_top) else {
        return;
    };
    // Delivery additionally requires the frame to lie inside the alt
    // stack and the FP area to fit below its top; otherwise it falls back
    // regardless of what is faulted in here.
    if !on_sig_stack_raw(&alt, frame_addr) {
        return;
    }
    let fp_end = match fp_addr.checked_add(FP_XSTATE_BYTES + 4) {
        Some(e) if e <= alt_top => e,
        _ => return,
    };
    prefault_user_pages_writable(
        core::cmp::min(frame_addr, fp_addr),
        core::cmp::max(
            frame_addr + crate::arch::x86_64::abi::RT_SIGFRAME_SIZE,
            fp_end,
        ),
        cr3,
    );
}

/// The `Err` code `resume_with_signals` returns for [`Delivery::Stopped`].
///
/// Named rather than a bare `-1` because the scheduler matches on it, and
/// `-1` is indistinguishable from a real exit code at the call site: a
/// silently mismatched constant would kill the process with status 255
/// instead of stopping it.
///
/// Negative so it can never collide with a `Die(128 + sig)` code, which is
/// always positive.
pub const STOPPED: i32 = -1;

/// The `Err` code `resume_with_signals` returns for an exec-purged
/// sibling that was RUNNING on another CPU at purge time. Such a
/// sibling must die at the next user-mode boundary (thread-only,
/// SIGKILL-shaped) after its current syscall drops its locks —
/// marking it Dead mid-syscall and exiting it at the next tick
/// leaked any raw lock it held (FRAME_ALLOCATOR deadlock class).
/// Dispatch sites map this to `exit_current_thread`, NOT the
/// group-wide `exit_signal`.
pub const PURGE_KILLED: i32 = -2;

/// Stop the calling process on behalf of terminal job control (SIGTTIN /
/// SIGTTOU), applying the stop *immediately* rather than queueing a signal for
/// later delivery.
///
/// Why not just queue the signal: a thread that discovers it is in the
/// background is inside a syscall, so its saved frame is a *kernel* frame
/// (`cs == 0x8`), and `can_deliver` refuses to deliver to those (invariant 8).
/// The signal would sit pending forever. Returning `EINTR` instead is also
/// wrong — the caller sees a failed read and exits, which is not a stop.
///
/// Linux keeps the task asleep and stopped in the same `read`. This does the
/// equivalent: mark the process stopped (so `pick_next` skips it) and let the
/// caller park. `sys_kill(SIGCONT)` clears the flag and calls
/// [`wake_parked_for_pid`], which is what lets the read continue.
///
/// Returns false when there is no current thread to stop.
pub(crate) fn stop_self_for_tty_io(sig: i32) -> bool {
    // Capture ppid before dropping the process lock. We must not hold
    // process.lock() while taking SCHEDULER (wake_parked_for_pid) — that would
    // violate the global lock order (process.lock() is innermost).
    let ppid = match mark_self_stopped(sig) {
        Some(ppid) => ppid,
        None => return false,
    };
    crate::smp::signal_runnable();
    // Wake parent's waitpid(WUNTRACED): a child that stops itself (SIGTTIN from
    // a background terminal read, SIGTTOU from a background write, etc.) sets
    // its own status to Stopped but nothing else notifies the parent. The
    // parent may be parked in CHILD_WAIT_QUEUE waiting for the child to change
    // state — wake it so it rescans and finds the stopped child.
    //
    // Only the wake, deliberately NOT a pending-SIGCHLD bit. That bit is what
    // `sys_wait4`'s pre-park check and `block_current_thread` key off, and it
    // is cleared only when a zombie is reaped. Setting it for a *stop* would
    // make a blocking `waitpid(pid, NULL, 0)` (no WUNTRACED) on a merely-stopped
    // child re-scan forever instead of parking: the scan finds nothing, the bit
    // is still set, `block_current_thread` returns immediately, and the loop
    // spins. The parked case is fully covered by the wake; the unparked case is
    // covered because the parent's own scan sees the already-stopped child.
    if ppid != 0 {
        crate::tasks::wake_parked_for_pid(ppid);
    }
    true
}

/// Mark the calling process stopped on `sig` and return its `ppid`, or `None`
/// when there is no current thread. Does the process/status bookkeeping only;
/// callers do the parent wake-up (which takes SCHEDULER and so must run with
/// `process.lock()` released).
fn mark_self_stopped(sig: i32) -> Option<u64> {
    let t = current_thread()?;
    let ppid = {
        let proc_tmp = t.lock().process.clone(); let mut p = proc_tmp.lock();
        p.status = ProcessStatus::Stopped;
        p.stopped.store(true, core::sync::atomic::Ordering::Release);
        p.stop_signal = sig;
        p.ppid
    };
    Some(ppid)
}

/// Is `sig` currently ignored (`SIG_IGN`) or blocked for the calling process?
///
/// Terminal job-control uses this to match Linux: a process that ignores or
/// blocks `SIGTTIN`/`SIGTTOU` is *not* stopped by a background terminal
/// read/write — the operation is allowed to proceed. Shells and job-control
/// programs routinely set `SIGTTOU` to `SIG_IGN` around `tcsetpgrp`, and
/// `n_tty` / `tty_check_change` honour it. Without this, such a program would
/// be stopped anyway, diverging from Linux.
pub(crate) fn signal_is_ignored_or_blocked(sig: i32) -> bool {
    // `sigactions` covers every valid signal 1..=NSIG (index sig-1).
    if sig < 1 || sig > NSIG {
        return false;
    }
    let t = match current_thread() {
        Some(t) => t,
        None => return false,
    };
    let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
    let handler = p.sigactions[(sig - 1) as usize].sa_handler;
    handler == 1 /* SIG_IGN */ || (t.lock().sigmask & (1u64 << (sig - 1))) != 0
}

/// Convert the delivery of a pending signal into a **ptrace-stop**.
///
/// When `p` is traced (`tracer_pid != 0`), any pending signal except
/// `SIGKILL` (must always kill) and `SIGCONT` (must always resume) stops the
/// process so its tracer can inspect it before it is delivered — Linux's
/// ptrace model. The signal bit is *consumed* here: like Linux, the stop
/// signal is not delivered unless the tracer explicitly re-delivers it via
/// `PTRACE_CONT(pid, sig)` / `PTRACE_DETACH`.
///
/// Reuses the job-control stop state (`ProcessStatus::Stopped` + `stopped` +
/// `stop_signal`), which is exactly what `waitpid(WUNTRACED)` decodes as a
/// stopped status. Returns the trapped signal, or `None` when `p` is not
/// traced or nothing trap-eligible is pending.
///
/// Does **not** wake the tracer: callers run in different lock contexts and
/// decide that themselves (the syscall boundary may wake freely; the tick
/// path holds SCHEDULER and cannot).
pub(crate) fn ptrace_trap(t: &mut Thread, p: &mut Process) -> Option<i32> {
    if p.tracer_pid == 0 {
        return None;
    }
    let ready = (t.pending | p.pending) & !t.sigmask;
    let mut bits = ready;
    let mut trap = 0i32;
    while bits != 0 {
        let s = bits.trailing_zeros() as i32 + 1;
        bits &= bits - 1;
        if s != SIGKILL && s != SIGCONT {
            trap = s;
            break;
        }
    }
    if trap == 0 {
        return None;
    }
    // Consume the signal; the tracer re-delivers it via CONT/DETACH.
    t.pending &= !(1u64 << (trap - 1));
    p.pending &= !(1u64 << (trap - 1));
    t.sigqueue.retain(|i| i.signo != trap);
    p.sigqueue.retain(|i| i.signo != trap);
    if p.status != ProcessStatus::Stopped {
        p.status = ProcessStatus::Stopped;
        p.stopped.store(true, core::sync::atomic::Ordering::Release);
    }
    p.stop_signal = trap;
    p.ptrace_sig = trap;
    // Non-restartable stop: drop any restart block the interrupted call
    // left behind. Leaf-lock order here is Thread/Process -> RESTART_BLOCKS
    // (the table is never held while a thread lock is taken), see
    // `restart_block_clear_for`.
    restart_block_clear_for(t.id);
    Some(trap)
}

/// Apply a pending, unblocked, SIG_DFL job-control stop or fatal signal
/// synchronously at the syscall boundary.
///
/// DragOS delivers signals only on interrupt frames (timer/yield), and
/// `can_deliver` refuses kernel frames (invariant 8). A process that loops on
/// syscalls — `while (1) pause()`, a tight `read`/`write` loop — therefore
/// spends almost all its time on kernel frames and can go arbitrarily long
/// without a stop or fatal signal taking effect: `sysretq` has no signal path
/// of its own. Linux applies these dispositions at the syscall's user-return
/// boundary, so a terminal `SIGTSTP` or a `SIGTERM` always lands; this mirrors
/// that from the syscall dispatcher's exit.
///
/// Only SIG_DFL stop signals (SIGSTOP/SIGTSTP/SIGTTIN/SIGTTOU) and SIG_DFL
/// fatal signals are acted on here. Custom handlers, SIG_IGN, ignore-by-default
/// signals (SIGCHLD etc.) and masked signals are left for the tick path, which
/// is the only path that can build a user-frame handler — matching
/// `check_fatal_signal`. This is the disposition-level analogue of that
/// function, extended to stops.
///
/// A stop marks the process stopped and parks the thread until `SIGCONT`
/// (`park_until_stopped_cleared` re-tests on every wake, so a resume racing the
/// park is caught). A fatal signal terminates immediately via `exit_group`.
pub(crate) fn apply_pending_signals_sync() {
    loop {
        let mut t = match current_thread() {
            Some(t) => t,
            None => return,
        };
        // PID-1 sync guard, pre-pass (spec §4): resolve the delivery
        // verdicts for the fatal/stop candidates this iteration would
        // act on, with no lock held (init_delivery_verdict takes only
        // brief internal locks; sender resolution drops ours first).
        // The candidate scan below mirrors the pre-pass scan — the
        // verdicts are keyed by sig and the application point re-checks
        // is-init under the lock, failing closed, so a diverged scan
        // (concurrent queue/collect race) can only defer, never kill.
        // The ptrace branch in the main block still takes precedence
        // when it traps; the verdicts are then simply unused.
        let (fatal_verdict, stop_verdict) = {
            let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
            let g = t.lock();
            let ready0 = (g.pending | p.pending) & !g.sigmask;
            let mut stop0 = 0i32;
            let mut fatal0 = 0i32;
            let mut bits = ready0;
            while bits != 0 {
                let s = bits.trailing_zeros() as i32 + 1;
                bits &= bits - 1;
                if p.sigactions[(s - 1) as usize].sa_handler != SIG_DFL {
                    continue;
                }
                if sig_default_nonfatal(s) {
                    if matches!(s, SIGSTOP | SIGTSTP | SIGTTIN | SIGTTOU) && stop0 == 0 {
                        stop0 = s;
                    }
                } else if fatal0 == 0 {
                    fatal0 = s;
                }
            }
            drop(p);
            drop(g);
            (
                if fatal0 != 0 {
                    init_delivery_verdict(&t.lock(), fatal0).map(|v| (fatal0, v))
                } else {
                    None
                },
                if stop0 != 0 {
                    init_delivery_verdict(&t.lock(), stop0).map(|v| (stop0, v))
                } else {
                    None
                },
            )
        };
        let ppid = {
            let proc_tmp = t.lock().process.clone(); let mut p = proc_tmp.lock();
            let g = t.lock();
            let ready = (g.pending | p.pending) & !g.sigmask;
            // Drop the thread guard before the ptrace/fatal/stop
            // branches: all three re-lock this thread (inner ptrace
            // guard, stop-branch clears, exit_signal's t.lock()) --
            // holding `g` across them is a same-CPU reentry panic
            // (observed in FF runs, wave2). `ready` is a copy; every
            // later use re-locks fresh, as the verdict pre-pass above
            // already does.
            drop(g);
            if ready == 0 {
                return;
            }
            // ptrace: a traced process stops on any pending signal (except
            // SIGKILL / SIGCONT) instead of delivering it, so its tracer can
            // inspect it first. The syscall boundary holds no scheduler lock,
            // so waking the tracer's waitpid is safe here.
            if p.tracer_pid != 0 {
                let mut bits = ready;
                let mut trap = 0i32;
                while bits != 0 {
                    let s = bits.trailing_zeros() as i32 + 1;
                    bits &= bits - 1;
                    if s != SIGKILL && s != SIGCONT {
                        trap = s;
                        break;
                    }
                }
                if trap != 0 {
                    // Consume the signal; the tracer re-delivers it via
                    // PTRACE_CONT / PTRACE_DETACH.
                    p.pending &= !(1u64 << (trap - 1));
                    p.sigqueue.retain(|i| i.signo != trap);
                    if p.status != ProcessStatus::Stopped {
                        p.status = ProcessStatus::Stopped;
                        p.stopped.store(true, core::sync::atomic::Ordering::Release);
                    }
                    p.stop_signal = trap;
                    p.ptrace_sig = trap;
                    // store snapshot (thread `t` is the running thread now)
                    p.ptrace_thread = Some(t.clone());
                    let tracer = p.tracer_pid;
                    let ppid = p.ppid;
                    drop(p);
                    {
                        let mut g = t.lock();
                        g.pending &= !(1u64 << (trap - 1));
                        g.sigqueue.retain(|i| i.signo != trap);
                    }
                    // A ptrace stop is a non-restartable stop: the tracer
                    // sees the interrupted call's result and decides what
                    // to deliver, so a pending restart block is dropped.
                    // No thread guard is held here.
                    restart_block_clear();
                    crate::smp::signal_runnable();
                    wake_parked_for_pid(tracer);
                    if ppid != 0 {
                        wake_parked_for_pid(ppid);
                    }
                    let proc = current_thread().map(|t| t.lock().process.clone());
                    park_until_stopped_cleared(|| match &proc {
                        Some(p) => !p.lock().stopped.load(core::sync::atomic::Ordering::Acquire),
                        None => true,
                    });
                    continue;
                }
            }
            let mut stop = 0i32;
            let mut fatal = 0i32;
            let mut bits = ready;
            while bits != 0 {
                let s = bits.trailing_zeros() as i32 + 1;
                bits &= bits - 1;
                // SIG_DFL only: anything else needs a user frame (tick path).
                if p.sigactions[(s - 1) as usize].sa_handler != 0 {
                    continue;
                }
                if sig_default_nonfatal(s) {
                    if matches!(s, SIGSTOP | SIGTSTP | SIGTTIN | SIGTTOU) && stop == 0 {
                        stop = s;
                    }
                    // SIGCHLD / SIGURG / SIGWINCH / SIGIO / SIGCONT: leave for
                    // the tick path (the SIGCHLD bit is also waitpid's wake bit).
                } else if fatal == 0 {
                    fatal = s;
                }
            }
            // PID-1 guard (spec §4), mirroring deliver_pending: a
            // namespace init with SIG_DFL (established by the scan
            // above) must not die or stop here unless the pre-pass
            // proved an ancestor-namespace sender for SIGKILL/SIGSTOP
            // (keyed match; kernel-internal pid-0 sends keep their
            // deliver_pending semantics via the shared helper).
            // Blocked candidates are deferred — the pending bits stay
            // queued for the tick path's guarded delivery to drop —
            // instead of exit_signal / stop+park. A permitted stop
            // still acts if only the fatal candidate was blocked.
            let init_now = is_init_process(&p);
            if init_now && fatal != 0 {
                let permitted = fatal == SIGKILL
                    && matches!(fatal_verdict, Some((s, true)) if s == fatal);
                if !permitted {
                    fatal = 0; // defer to the tick-path guard
                }
            }
            if init_now && stop != 0 {
                let permitted = stop == SIGSTOP
                    && matches!(stop_verdict, Some((s, true)) if s == stop);
                if !permitted {
                    return; // defer; bits stay queued for deliver_pending
                }
            }
            if fatal != 0 {
                // Drop the process lock before exit_group (it re-locks this
                // process during teardown; the spinlock is non-reentrant).
                drop(p);
                // A fatal signal is a non-restartable stop: any pending
                // restart block for this thread dies with it.
                restart_block_clear();
                exit_signal(fatal);
            }
            if stop == 0 {
                return;
            }
            // Consume the stop bit and mark stopped, exactly as
            // `deliver_pending`'s stop branch does at a user boundary.
            t.lock().pending &= !(1u64 << (stop - 1));
            p.pending &= !(1u64 << (stop - 1));
            p.status = ProcessStatus::Stopped;
            p.stopped.store(true, core::sync::atomic::Ordering::Release);
            p.stop_signal = stop;
            p.ppid
        };
        set_current_thread(Some(t));
        crate::smp::signal_runnable();
        if ppid != 0 {
            wake_parked_for_pid(ppid);
        }
        let proc = current_thread().map(|t| t.lock().process.clone());
        park_until_stopped_cleared(|| match &proc {
            Some(p) => !p.lock().stopped.load(core::sync::atomic::Ordering::Acquire),
            None => true,
        });
        // Resumed by SIGCONT: loop in case more signals are already pending.
    }
}

// ── SA_RESTART: transparent syscall restart after a handler ─────────────
//
// Linux shape (kernel/signal.c get_signal): an interruptible syscall
// returns an internal restart code instead of EINTR -- `-ERESTARTSYS`
// (restart if the delivered handler is SA_RESTART, else EINTR),
// `-ERESTARTNOINTR` (always restart), `-ERESTARTNOHAND` (restart only
// when no handler runs) and `-ERESTART_RESTARTBLOCK` (restart through
// the per-task restart block, used to resume a partial sleep). At the
// return-to-user boundary, before the handler frame is built, the
// kernel either rewinds the syscall frame
// (`regs->ax = regs->orig_ax; regs->ip -= 2;` -- re-execute the 2-byte
// `syscall` instruction with the original argument registers) or turns
// the code into `-EINTR`.
//
// DragOS's `-EINTR` returns are spread over park sites in many modules
// that share no restart-code type, so the classification happens at the
// one common boundary instead: the syscall dispatcher (syscalls/mod.rs,
// return-to-user tail) asks [`syscall_restartable`] and
// [`restart_signal_ready`], then calls [`rewind_user_frame`] before
// `deliver_self_signal_sync`. [`ERESTARTSYS`] names the internal code in
// that decision; it never reaches user mode -- when delivery declines,
// the dispatcher returns the original `-EINTR`.
//
// The restart block (Linux `task_struct.restart_block`, below) makes the
// restart survive to `restart_syscall(2)`: the delivered frame carries
// `rax = 219` instead of the interrupted call's number, so `rt_sigreturn`
// resumes at `restart_syscall`, which re-dispatches the recorded call
// with its recorded arguments. The existing rewind is what puts the
// frame back on the `syscall` instruction, so `rt_sigreturn` itself
// needs no restart awareness.

/// Linux's internal restart code for an interrupted syscall that should
/// restart when the delivered handler has SA_RESTART. Never returned to
/// user mode: the dispatcher resolves it into either a frame rewind or
/// the original `-EINTR` (see the section comment above).
pub const ERESTARTSYS: u64 = (-512i64) as u64;

/// Is `sys_no` restartable when interrupted by a SA_RESTART handler?
///
/// Only calls whose `-EINTR` path provably performed no side effect are
/// listed: a restart re-executes the call with the original arguments,
/// so anything that already consumed input, produced output, reaped a
/// child or moved a queue cursor must not be here. Deliberately absent
/// (Linux returns plain EINTR for them too, or they are not idempotent):
/// poll/ppoll/select/pselect6, epoll_wait/epoll_pwait/epoll_pwait2,
/// pause, rt_sigsuspend, rt_sigtimedwait, SysV msgsnd/msgrcv/semop/
/// semtimedop, io_uring_enter and ioctl (the sub-request cannot be
/// identified at this boundary).
pub fn syscall_restartable(sys_no: u64) -> bool {
    matches!(
        sys_no,
        // Blocking byte streams: -EINTR means nothing was transferred.
        0   // read
        | 1  // write
        | 17 // pread64
        | 18 // pwrite64
        | 19 // readv
        | 20 // writev
        // Child waits: the scan runs first, -EINTR never reaps.
        | 61  // wait4
        | 247 // waitid
        // Lock waits: F_SETLKW / flock re-test the lock table on restart.
        | 72 // fcntl
        | 73 // flock
        // Futex family: the waiter re-checks its word after the restart.
        | 202 // futex
        | 449 // futex_waitv
        | 455 // futex_wait
        // Socket waits that return -EINTR before transferring anything.
        | 43 | 288 // accept4
        | 45 // recvfrom
        | 47 // recvmsg
        // Sleeps: the dispatcher moves the `rem` timespec into `req`
        // before rewinding a relative sleep, so only the remainder is
        // slept; TIMER_ABSTIME sleeps restart unchanged (req is absolute).
        | 35  // nanosleep
        | 230 // clock_nanosleep
    )
}

/// Does the signal `deliver_pending` will pick next run a SA_RESTART
/// handler?
///
/// Mirrors its pick -- the lowest ready bit of
/// `(thread | process) pending & !sigmask` -- and
/// `deliver_self_signal_sync`'s custom-handler gate, so the restart
/// decision and the actual delivery agree on which signal is next.
/// False for SIG_DFL/SIG_IGN and for a handler without SA_RESTART.
pub fn restart_signal_ready() -> bool {
    let Some(t) = current_thread() else { return false };
    let (t_pending, mask, process) = {
        let g = t.lock();
        (g.pending, g.sigmask, g.process.clone())
    };
    let p = process.lock();
    let ready = (t_pending | p.pending) & !mask;
    if ready == 0 {
        return false;
    }
    let action = p.sigactions[ready.trailing_zeros() as usize];
    action.sa_handler != SIG_DFL
        && action.sa_handler != SIG_IGN
        && action.sa_flags & crate::arch::x86_64::abi::SA_RESTART != 0
}

/// Rewind this CPU's saved user return RIP by the 2 bytes of the
/// `syscall` instruction, so the handler about to be delivered resumes
/// at the syscall itself: `rt_sigreturn` restores the rewound context
/// (`mc.rip`, `mc.rax`) and the call re-executes with its original
/// argument registers from the sigframe.
///
/// Returns the previous RIP for [`unrewind_user_frame`], or `None` when
/// the saved RIP cannot name a `syscall` instruction.
pub fn rewind_user_frame() -> Option<u64> {
    let rip = crate::smp::with_cpu_state_ref(|s| s.user_rip);
    if rip < 2 {
        return None;
    }
    crate::smp::with_cpu_state(|s| s.user_rip = rip - 2);
    Some(rip)
}

/// Undo [`rewind_user_frame`]: delivery declined, so no handler runs and
/// the syscall must return its original `-EINTR` at the unre-wound RIP.
pub fn unrewind_user_frame(saved_rip: u64) {
    crate::smp::with_cpu_state(|s| s.user_rip = saved_rip);
}

// ── restart_syscall(2): the per-thread restart block ────────────────────
//
// Linux keeps `task_struct.restart_block`: an interrupted syscall leaves
// the call to re-enter plus its arguments there, the delivered handler
// runs with `rax = __NR_restart_syscall` and a rewound frame, and
// `restart_syscall` re-dispatches the recorded call
// (`restart->fn(restart)`). DragOS implements the same shape on top of
// the frame rewind above:
//
//   * the dispatcher tail records a block (nr, args, saved RIP/RSP/
//     RFLAGS) when it decides to restart, and builds the handler frame
//     with `rax = 219` (`RESTART_SYSCALL`) instead of the interrupted
//     call's number;
//   * `rt_sigreturn` restores that frame unchanged (the rip rewind is
//     already baked into it -- sig.rs needs no change);
//   * the `219` arm of the dispatcher takes the block and re-dispatches
//     the recorded call in kernel context, returning its result as
//     `restart_syscall`'s own (see `restart_reissue` in syscalls/mod.rs);
//   * a return that does not restart retires a block left on its exact
//     frame, and a non-restartable stop (ptrace stop, fatal signal)
//     clears it, so a later `restart_syscall` can never re-enter a call
//     with stale arguments.
//
// Storage: `Thread` is defined in tasks.rs, outside this worker's owned
// files, so the block cannot be a `Thread` field. The saved user frame
// is not usable either -- at restart time the sigframe's position is not
// recoverable from the restored registers. The block therefore lives in
// a per-thread table keyed by tid: thread ids come from a monotonic u64
// counter and are never reused, so a dead thread's entry can never be
// mistaken for a live one. This is per-thread state in a table, not a
// single global shared by all threads.
//
// Lock order: `RESTART_BLOCKS` is a leaf. It is taken with no other
// kernel lock held (the dispatcher tail and the synchronous signal
// boundary), or under an already-held Thread/Process guard in
// `ptrace_trap` -- never the reverse (no path takes it and then locks a
// thread), so it cannot participate in a cycle.

/// x86-64 `__NR_restart_syscall`: the number the delivered frame carries
/// when the dispatcher restarts an interrupted call through the block.
pub const RESTART_SYSCALL: u64 = 219;

/// One interrupted syscall awaiting restart through `restart_syscall`.
#[derive(Clone, Copy)]
pub struct RestartBlock {
    /// Syscall number to re-enter.
    pub nr: u64,
    /// Original arguments (rdi, rsi, rdx, r10, r8, r9).
    pub args: [u64; 6],
    /// User RIP captured at syscall entry: the instruction after the
    /// `syscall`. The block belongs to exactly this frame -- a 219 only
    /// consumes it when it runs at this saved RIP and RSP.
    pub saved_rip: u64,
    /// User RSP captured at syscall entry.
    pub saved_sp: u64,
    /// User RFLAGS captured at syscall entry.
    pub saved_rflags: u64,
    /// For a relative sleep: the req timespec whose contents already hold
    /// the unslept remainder (0 = not a sleep).
    pub sleep_req: u64,
    /// The unslept remainder, kept here too so a handler that clobbered
    /// `req` cannot change what is re-slept at restart.
    pub sleep_rem: [u8; 16],
}

static RESTART_BLOCKS: SpinLock<Vec<(u64, RestartBlock)>> =
    SpinLock::named("RESTART_BLOCKS", Vec::new());

/// Number of entries in `RESTART_BLOCKS`, readable without the lock: the
/// hot-path gate for [`restart_block_retire`], which every syscall exit
/// calls and which must not contend the table while no block exists.
static RESTART_BLOCK_COUNT: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);

/// Upper bound on the table. Entries are removed when their call is
/// restarted or retired, so this only bites after abnormal exits (a
/// thread killed while its handler runs). Tids are never reused, so the
/// oldest entry is evicted rather than growing the table without bound.
const RESTART_BLOCKS_MAX: usize = 64;

/// Record (or replace) the calling thread's restart block.
pub fn restart_block_record(
    nr: u64,
    args: [u64; 6],
    saved_rip: u64,
    saved_sp: u64,
    saved_rflags: u64,
    sleep: Option<(u64, [u8; 16])>,
) {
    let Some(tid) = current_thread().map(|t| t.lock().id) else {
        return;
    };
    let block = RestartBlock {
        nr,
        args,
        saved_rip,
        saved_sp,
        saved_rflags,
        sleep_req: sleep.map(|s| s.0).unwrap_or(0),
        sleep_rem: sleep.map(|s| s.1).unwrap_or([0u8; 16]),
    };
    let mut table = RESTART_BLOCKS.lock();
    let slot = table.iter().position(|(id, _)| *id == tid);
    if let Some(slot) = slot {
        table[slot].1 = block;
    } else {
        if table.len() >= RESTART_BLOCKS_MAX {
            table.remove(0);
        }
        table.push((tid, block));
    }
    RESTART_BLOCK_COUNT.store(table.len(), core::sync::atomic::Ordering::Release);
}

/// Take the calling thread's restart block when it belongs to the frame
/// returning at `user_rip`/`user_sp`; `None` otherwise (the caller then
/// behaves exactly like Linux's `restart_syscall` with no block pending:
/// `-EINTR`).
pub fn restart_block_take(user_rip: u64, user_sp: u64) -> Option<RestartBlock> {
    let tid = current_thread().map(|t| t.lock().id)?;
    let mut table = RESTART_BLOCKS.lock();
    let idx = table.iter().position(|(id, b)| {
        *id == tid && b.saved_rip == user_rip && b.saved_sp == user_sp
    })?;
    let block = table.remove(idx).1;
    RESTART_BLOCK_COUNT.store(table.len(), core::sync::atomic::Ordering::Release);
    Some(block)
}

/// Retire a block left on the frame `(nr, user_rip, user_sp)` after that
/// call returned without restarting (it completed, or finished with
/// `-EINTR` and no restartable handler). Syscalls made by the handler
/// never match: they run at a different RIP.
pub fn restart_block_retire(nr: u64, user_rip: u64, user_sp: u64) {
    if RESTART_BLOCK_COUNT.load(core::sync::atomic::Ordering::Acquire) == 0 {
        return;
    }
    let Some(tid) = current_thread().map(|t| t.lock().id) else {
        return;
    };
    let mut table = RESTART_BLOCKS.lock();
    let before = table.len();
    table.retain(|(id, b)| {
        !(*id == tid && b.nr == nr && b.saved_rip == user_rip && b.saved_sp == user_sp)
    });
    if table.len() != before {
        RESTART_BLOCK_COUNT.store(table.len(), core::sync::atomic::Ordering::Release);
    }
}

/// Drop `tid`'s block: a non-restartable stop (ptrace stop, fatal signal)
/// or a rolled-back restart. Does not lock a thread, so it is callable from
/// paths that already hold one.
pub fn restart_block_clear_for(tid: u64) {
    if RESTART_BLOCK_COUNT.load(core::sync::atomic::Ordering::Acquire) == 0 {
        return;
    }
    let mut table = RESTART_BLOCKS.lock();
    let before = table.len();
    table.retain(|(id, _)| *id != tid);
    if table.len() != before {
        RESTART_BLOCK_COUNT.store(table.len(), core::sync::atomic::Ordering::Release);
    }
}

/// [`restart_block_clear_for`] for the calling thread.
pub fn restart_block_clear() {
    if let Some(t) = current_thread() {
        restart_block_clear_for(t.lock().id);
    }
}

// ── Core dumps (Linux `sig_kernel_coredump()` default actions) ──────────
//
// `exit_signal` calls `try_core_dump` before `exit_group`, so the dying
// thread's address space is still installed and no locks are held. The
// output is a minimal ELF64 `ET_CORE` written to `core` in the process's
// cwd (Linux's default core_pattern):
//
//   PT_NOTE   NT_PRSTATUS (GP registers, prstatus) + NT_PRFPREG
//             (legacy FXSAVE image)
//   PT_LOAD   one per contiguous run of present pages inside readable,
//             writable user VMAs (stack/heap/data/anon/file-private)
//
// Deliberately not modelled: core_pattern expansions (`%p`, `%e`, piped
// cores), NT_FILE / NT_AUXV / NT_PRPSINFO, and PR_SET_DUMPABLE state.
// A setuid/setgid image is skipped by the credential-mismatch test (the
// SUID_DUMP_DISABLE rule; a program that drops privileges with setuid(2)
// after exec is dumped where Linux would still refuse -- a permissive
// approximation). The dump is bounded by RLIMIT_CORE and by
// CORE_MAX_BYTES, is best-effort, and never faults the dying thread:
// user memory is read with nofault copies and anything unreadable is
// zero-filled.

/// Linux `sig_kernel_coredump()`: the SIG_DFL actions that dump core --
/// SIGQUIT(3), SIGILL(4), SIGTRAP(5), SIGABRT(6), SIGBUS(7), SIGFPE(8),
/// SIGSEGV(11), SIGXCPU(24), SIGXFSZ(25), SIGSYS(31). SIGKILL and the
/// job-control stop family never dump.
pub fn sig_default_core(sig: i32) -> bool {
    matches!(sig, 3 | 4 | 5 | 6 | 7 | 8 | 11 | 24 | 25 | 31)
}

/// Hard cap on the memory image of one dump, even with RLIMIT_CORE
/// infinity: a core dump must never fill the disk from a dying process.
/// 8 MiB covers a typical process's writable set; RLIMIT_CORE can only
/// lower it.
const CORE_MAX_BYTES: usize = 8 * 1024 * 1024;
/// Page granularity of the dump (and of the run list): a PT_LOAD starts on
/// a page and its length is a whole number of pages, so p_offset and
/// p_vaddr stay congruent modulo p_align.
const CORE_PAGE: u64 = 4096;

const PT_LOAD: u32 = 1;
const PT_NOTE: u32 = 4;
const PF_W: u32 = 2;
const PF_R: u32 = 4;
const NT_PRSTATUS: u32 = 1;
const NT_PRFPREG: u32 = 2;

/// Linux `elf_prstatus` for x86-64 (include/uapi/linux/elfcore.h):
/// `elf_siginfo` + cursig + signal sets + pids + four timevals +
/// `elf_gregset_t` (27 words) + fpvalid.
#[repr(C)]
#[derive(Clone, Copy)]
struct CorePrstatus {
    si_signo: i32,
    si_code: i32,
    si_errno: i32,
    cursig: i16,
    _pad0: i16,
    sigpend: u64,
    sighold: u64,
    pid: i32,
    ppid: i32,
    pgrp: i32,
    sid: i32,
    utime: [u64; 2],
    stime: [u64; 2],
    cutime: [u64; 2],
    cstime: [u64; 2],
    reg: [u64; 27],
    fpvalid: i32,
    _pad1: i32,
}
// A layout drift would silently misalign every following note field for
// gdb/readelf: pin the Linux size at compile time.
const _: [(); 336] = [(); core::mem::size_of::<CorePrstatus>()];

/// `user_fpregs_struct` (x86-64 FXSAVE area) carried by NT_PRFPREG.
const CORE_FP_BYTES: usize = 512;

/// Both notes: headers + "CORE\0" names + descriptors, 4-byte aligned.
const CORE_NOTE_BYTES: usize =
    12 + 8 + core::mem::size_of::<CorePrstatus>() + 12 + 8 + CORE_FP_BYTES;

fn core_put_u16(buf: &mut [u8], off: usize, v: u16) {
    buf[off..off + 2].copy_from_slice(&v.to_le_bytes());
}
fn core_put_u32(buf: &mut [u8], off: usize, v: u32) {
    buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
}
fn core_put_u64(buf: &mut [u8], off: usize, v: u64) {
    buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

/// The user register state of the dying thread, in the shape the notes
/// need. `gpr` is CpuContext slot order
/// [rax,rbx,rcx,rdx,rsi,rdi,rbp,r8,r9,r10,r11,r12,r13,r14,r15].
struct CoreRegs {
    gpr: [u64; 15],
    rip: u64,
    rsp: u64,
    rflags: u64,
    cs: u64,
    ss: u64,
}

/// Best-effort user context at death, from the most trustworthy source:
///
/// 1. the saved resume frame at `stack_ptr`, accepted only when it is
///    unmistakably a *user* CpuContext (both selectors plus canonical
///    user rip/rsp). Kernel frames (`cs == 8`) are rejected, and so is
///    the differently-shaped syscall-entry frame -- its word at the
///    CpuContext `cs` offset is the alignment padding (0), never 0x23.
/// 2. CpuState's user return triple plus `syscall_user_regs`, captured at
///    syscall entry -- this is the exact state for a death decided at the
///    syscall boundary (`apply_pending_signals_sync`, invalid sigreturn),
///    where `stack_ptr` still names a stale parked frame.
/// 3. zeros.
fn core_user_regs(t: &Thread) -> CoreRegs {
    const USER_TOP: u64 = 0x0000_8000_0000_0000;
    let sp = t.stack_ptr;
    if kernel_ptr_ok(sp) && sp & 7 == 0 {
        let ctx = unsafe { &*(sp as *const CpuContext) };
        if ctx.cs == USER_CODE_SELECTOR as u64
            && ctx.ss == USER_DATA_SELECTOR as u64
            && ctx.rip != 0
            && ctx.rip < USER_TOP
            && ctx.rsp < USER_TOP
        {
            return CoreRegs {
                gpr: [
                    ctx.rax, ctx.rbx, ctx.rcx, ctx.rdx, ctx.rsi, ctx.rdi, ctx.rbp, ctx.r8,
                    ctx.r9, ctx.r10, ctx.r11, ctx.r12, ctx.r13, ctx.r14, ctx.r15,
                ],
                rip: ctx.rip,
                rsp: ctx.rsp,
                rflags: ctx.rflags,
                cs: ctx.cs,
                ss: ctx.ss,
            };
        }
    }
    // This thread's own syscall-entry snapshot, never the per-CPU
    // CpuState: a preemption could have left another thread's user
    // context there (same class as the sys_fork bug).
    let rip = t.syscall_user_regs[2];
    let rflags = t.syscall_user_regs[10];
    let rsp = t.syscall_user_rsp;
    if rip != 0 && rip < USER_TOP {
        return CoreRegs {
            gpr: t.syscall_user_regs,
            rip,
            rsp,
            rflags,
            cs: USER_CODE_SELECTOR as u64,
            ss: USER_DATA_SELECTOR as u64,
        };
    }
    CoreRegs {
        gpr: [0; 15],
        rip: 0,
        rsp: 0,
        rflags: 0x202,
        cs: USER_CODE_SELECTOR as u64,
        ss: USER_DATA_SELECTOR as u64,
    }
}

/// `elf_gregset_t` order for x86-64 (struct user_regs_struct):
/// r15,r14,r13,r12,rbp,rbx,r11,r10,r9,r8,rax,rcx,rdx,rsi,rdi,orig_rax,
/// rip,cs,eflags,rsp,ss,fs_base,gs_base,ds,es,fs,gs.
fn core_gregset(r: &CoreRegs, fs_base: u64, gs_base: u64) -> [u64; 27] {
    let g = &r.gpr;
    [
        g[14], g[13], g[12], g[11], g[6], g[1], g[10], g[9], g[8], g[7], g[0], g[2], g[3],
        g[4], g[5],
        g[0], // orig_rax: not preserved; rax is the documented approximation
        r.rip, r.cs, r.rflags, r.rsp, r.ss, fs_base, gs_base, 0, 0, 0, 0,
    ]
}

/// Timer ticks are 1 ms (time.rs); a prstatus timeval is (sec, usec).
fn ticks_to_timeval(ticks: u64) -> [u64; 2] {
    [ticks / 1000, (ticks % 1000) * 1000]
}

fn build_core_notes(pr: &CorePrstatus, fp: &[u8; CORE_FP_BYTES], out: &mut [u8; CORE_NOTE_BYTES]) {
    let mut o = 0usize;
    // NT_PRSTATUS: name "CORE\0" (namesz 5, padded to 8).
    core_put_u32(out, o, 5);
    o += 4;
    core_put_u32(out, o, core::mem::size_of::<CorePrstatus>() as u32);
    o += 4;
    core_put_u32(out, o, NT_PRSTATUS);
    o += 4;
    out[o..o + 5].copy_from_slice(b"CORE\0");
    o += 8;
    let prb = unsafe {
        core::slice::from_raw_parts(
            pr as *const CorePrstatus as *const u8,
            core::mem::size_of::<CorePrstatus>(),
        )
    };
    out[o..o + prb.len()].copy_from_slice(prb);
    o += prb.len();
    // NT_PRFPREG.
    core_put_u32(out, o, 5);
    o += 4;
    core_put_u32(out, o, CORE_FP_BYTES as u32);
    o += 4;
    core_put_u32(out, o, NT_PRFPREG);
    o += 4;
    out[o..o + 5].copy_from_slice(b"CORE\0");
    o += 8;
    out[o..o + CORE_FP_BYTES].copy_from_slice(fp);
    o += CORE_FP_BYTES;
    debug_assert_eq!(o, CORE_NOTE_BYTES);
}

fn build_core_ehdr(buf: &mut [u8; 64], phnum: u16, phoff: u64) {
    buf[..4].copy_from_slice(b"\x7fELF");
    buf[4] = 2; // ELFCLASS64
    buf[5] = 1; // ELFDATA2LSB
    buf[6] = 1; // EV_CURRENT
    core_put_u16(buf, 16, 4); // ET_CORE
    core_put_u16(buf, 18, 62); // EM_X86_64
    core_put_u32(buf, 20, 1); // EV_CURRENT
    core_put_u64(buf, 32, phoff);
    core_put_u16(buf, 52, 64); // e_ehsize
    core_put_u16(buf, 54, 56); // e_phentsize
    core_put_u16(buf, 56, phnum);
}

fn build_core_phdr(
    buf: &mut [u8; 56],
    p_type: u32,
    flags: u32,
    off: u64,
    vaddr: u64,
    size: u64,
    align: u64,
) {
    core_put_u32(buf, 0, p_type);
    core_put_u32(buf, 4, flags);
    core_put_u64(buf, 8, off);
    core_put_u64(buf, 16, vaddr);
    // p_paddr stays 0.
    core_put_u64(buf, 32, size); // p_filesz
    core_put_u64(buf, 40, size); // p_memsz
    core_put_u64(buf, 48, align);
}

fn core_write_all(v: &mut VNode, mut data: &[u8]) -> bool {
    while !data.is_empty() {
        match v.write(data) {
            Ok(0) => return false,
            Ok(n) => data = &data[n..],
            Err(_) => return false,
        }
    }
    true
}

/// Claim and write one core dump for the current process.
///
#[cfg(feature = "diag")]
static CORE_DIAG_COUNT: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
#[cfg(feature = "diag")]
const CORE_DIAG_LIMIT: u32 = 8;

#[cfg(feature = "diag")]
#[inline]
fn core_diag_slot() -> bool {
    CORE_DIAG_COUNT.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < CORE_DIAG_LIMIT
}

/// Called only for a fatal SIG_DFL core signal, before the process is torn
/// down. Best-effort: every failure (no writable cwd, no file, contended
/// VMA lock, short write) just ends the dump; the process exits normally.
pub fn try_core_dump(sig: i32) {
    try_core_dump_ctx(sig, false)
}

/// `try_core_dump` with the calling context: `from_irq` skips the dump -
/// it does synchronous VFS I/O that can park, which is forbidden in an
/// interrupt handler (artifacts/blk-handler-rca).
pub fn try_core_dump_ctx(sig: i32, from_irq: bool) {
    if from_irq {
        crate::dprintln!("[core-skip] from_irq sig={}", sig);
        return;
    }
    let Some(t) = current_thread() else {
        #[cfg(feature = "diag")]
        if core_diag_slot() {
            crate::dprintln!("[core-skip] gate=no-thread sig={}", sig);
        }
        return;
    };
    let proc = thread_process(&t);
    #[cfg(feature = "diag")]
    let mut skip_already: Option<(u64, u8)> = None;
    {
        // One dump per process, never reset: the process is dying, and a
        // fault inside the dump (which could deliver another fatal signal
        // on this thread) must not recurse into a second one.
        let mut p = proc.lock();
        if p.core_dump_state != 0 {
            #[cfg(feature = "diag")]
            {
                skip_already = Some((p.pid, p.core_dump_state));
            }
            #[cfg(not(feature = "diag"))]
            return;
        } else {
            p.core_dump_state = 1;
        }
    }
    #[cfg(feature = "diag")]
    if let Some((pid, state)) = skip_already {
        if core_diag_slot() {
            crate::dprintln!(
                "[core-skip] gate=already-dumped pid={} sig={} state={}",
                pid, sig, state
            );
        }
        return;
    }
    core_dump_inner(sig, &t, &proc);
}

fn core_dump_inner(sig: i32, t: &ThreadHandle, proc: &alloc::sync::Arc<SpinLock<Process>>) {
    // The dump runs on the dying thread's stack at a point where an outer
    // frame may still hold FRAME_ALLOCATOR (a fatal fault inside an
    // allocation path). The VFS write below allocates through it, so a
    // self-held allocator would be a same-CPU reentry deadlock: skip the
    // dump rather than risk it (same guard class as exit_thread_internal's
    // funnel assert).
    if crate::memory::FRAME_ALLOCATOR.is_locked_by_current_cpu() {
        #[cfg(feature = "diag")]
        if core_diag_slot() {
            crate::dprintln!("[core-skip] gate=frame-held sig={}", sig);
        }
        return;
    }
    // ── Snapshot (locks only, no I/O) ──────────────────────────────────
    let (pid, ppid, pgrp, sid, utime, stime, cutime, cstime, rlim, uid, euid, gid, egid, mm) = {
        let p = proc.lock();
        (
            p.pid,
            p.ppid,
            p.pgid,
            p.sid,
            p.utime,
            p.stime,
            p.cutime,
            p.cstime,
            p.rlimits[RLIMIT_CORE],
            p.uid,
            p.euid,
            p.gid,
            p.egid,
            p.mm.clone(),
        )
    };
    // Linux refuses a non-dumpable mm (setuid/setgid exec sets
    // SUID_DUMP_DISABLE). Approximated from credentials -- see the
    // section comment.
    if euid != uid || egid != gid {
        #[cfg(feature = "diag")]
        if core_diag_slot() {
            crate::dprintln!(
                "[core-skip] gate=setuid pid={} sig={} uid={} euid={} gid={} egid={}",
                pid, sig, uid, euid, gid, egid
            );
        }
        return;
    }
    let cap = match rlim.rlim_cur {
        0 => {
            #[cfg(feature = "diag")]
            if core_diag_slot() {
                crate::dprintln!(
                    "[core-skip] gate=rlimit pid={} sig={} soft={} hard={}",
                    pid, sig, rlim.rlim_cur, rlim.rlim_max
                );
            }
            return;
        }
        RLIM_INFINITY => CORE_MAX_BYTES,
        v => core::cmp::min(v as usize, CORE_MAX_BYTES),
    } & !(CORE_PAGE as usize - 1);
    if cap == 0 {
        #[cfg(feature = "diag")]
        if core_diag_slot() {
            crate::dprintln!(
                "[core-skip] gate=rlimit-cap pid={} sig={} soft={} hard={}",
                pid, sig, rlim.rlim_cur, rlim.rlim_max
            );
        }
        return;
    }
    let vmas: Vec<crate::memory::vma::Vma> = match mm.vmas.try_lock() {
        Some(g) => g.vmas.clone(),
        None => {
            #[cfg(feature = "diag")]
            if core_diag_slot() {
                crate::dprintln!("[core-skip] gate=vma-lock-contended pid={} sig={}", pid, sig);
            }
            Vec::new()
        }
    };
    let (regs, fp, fs_base, gs_base) = {
        let g = t.lock();
        let regs = core_user_regs(&g);
        // Snapshot the live FPU state first: the buffer holds dispatch-time
        // state, while the CPU holds this thread's current (user-modified)
        // registers.
        g.fpu_save();
        let mut fp = [0u8; CORE_FP_BYTES];
        fp.copy_from_slice(&g.fpu.data[..CORE_FP_BYTES]);
        (regs, fp, g.fs_base, g.gs_base)
    };

    // ── Segment plan: contiguous runs of present pages ─────────────────
    let cr3 = crate::arch::x86_64::cpu::read_cr3();
    let mut runs: Vec<(u64, u64)> = Vec::new();
    let mut total = 0usize;
    for v in &vmas {
        if total >= cap {
            break;
        }
        if v.prot & crate::memory::vma::PROT_READ == 0
            || v.prot & crate::memory::vma::PROT_WRITE == 0
        {
            continue;
        }
        if matches!(&v.kind, crate::memory::vma::VmaKind::Device { .. }) {
            continue; // MMIO window, not memory
        }
        if crate::vdso::is_vdso_range(v.start) {
            continue; // shared kernel-owned image: no per-process content
        }
        let start = v.start & !(CORE_PAGE - 1);
        let end = (v.end + CORE_PAGE - 1) & !(CORE_PAGE - 1);
        let mut va = start;
        while va < end && total < cap {
            if crate::memory::space::user_pages_mapped_cr3(cr3, va, CORE_PAGE as usize, false) {
                if let Some(last) = runs.last_mut() {
                    if last.0 + last.1 == va {
                        last.1 += CORE_PAGE;
                        total += CORE_PAGE as usize;
                        va += CORE_PAGE;
                        continue;
                    }
                }
                runs.push((va, CORE_PAGE));
                total += CORE_PAGE as usize;
            }
            va += CORE_PAGE;
        }
    }

    // ── Notes ──────────────────────────────────────────────────────────
    let pr = CorePrstatus {
        si_signo: sig,
        si_code: 0, // SI_USER
        si_errno: 0,
        cursig: sig as i16,
        _pad0: 0,
        sigpend: 0,
        sighold: 0,
        pid: pid as i32,
        ppid: ppid as i32,
        pgrp: pgrp as i32,
        sid: sid as i32,
        utime: ticks_to_timeval(utime),
        stime: ticks_to_timeval(stime),
        cutime: ticks_to_timeval(cutime),
        cstime: ticks_to_timeval(cstime),
        reg: core_gregset(&regs, fs_base, gs_base),
        fpvalid: 1,
        _pad1: 0,
    };
    let mut notes = [0u8; CORE_NOTE_BYTES];
    build_core_notes(&pr, &fp, &mut notes);

    // ── Layout ─────────────────────────────────────────────────────────
    // ehdr | phdrs | notes | pad to page | segment data
    // Segment data starts page-aligned and every run is a whole number of
    // pages, so p_offset == p_vaddr (mod 4096) holds for every PT_LOAD.
    let phnum = 1 + runs.len();
    if phnum > u16::MAX as usize {
        #[cfg(feature = "diag")]
        if core_diag_slot() {
            crate::dprintln!(
                "[core-skip] gate=phnum-overflow pid={} sig={} phnum={}",
                pid, sig, phnum
            );
        }
        return;
    }
    let note_off = 64 + (phnum as u64) * 56;
    let data_off = (note_off + CORE_NOTE_BYTES as u64 + CORE_PAGE - 1) & !(CORE_PAGE - 1);

    // ── Write ──────────────────────────────────────────────────────────
    crate::dprintln!(
        "[core] pid={} sig={} vmas={} runs={} mem={}",
        pid, sig, vmas.len(), runs.len(), total
    );
    let mut v = match crate::fs::lookup("core") {
        Some(v) => v,
        None => match crate::fs::create("core", false, 0o600) {
            Some(v) => v,
            None => {
                #[cfg(feature = "diag")]
                if core_diag_slot() {
                    crate::dprintln!(
                        "[core-skip] gate=create pid={} sig={} path=core",
                        pid, sig
                    );
                }
                return;
            }
        },
    };
    if v.truncate(0).is_err() {
        #[cfg(feature = "diag")]
        if core_diag_slot() {
            crate::dprintln!(
                "[core-skip] gate=truncate pid={} sig={} path=core",
                pid, sig
            );
        }
        return;
    }
    let mut ehdr = [0u8; 64];
    build_core_ehdr(&mut ehdr, phnum as u16, 64);
    if !core_write_all(&mut v, &ehdr) {
        #[cfg(feature = "diag")]
        if core_diag_slot() {
            crate::dprintln!(
                "[core-skip] gate=write-ehdr pid={} sig={} path=core",
                pid, sig
            );
        }
        return;
    }
    let mut ph = [0u8; 56];
    build_core_phdr(&mut ph, PT_NOTE, PF_R, note_off, 0, CORE_NOTE_BYTES as u64, 4);
    if !core_write_all(&mut v, &ph) {
        #[cfg(feature = "diag")]
        if core_diag_slot() {
            crate::dprintln!(
                "[core-skip] gate=write-phdr-note pid={} sig={} path=core",
                pid, sig
            );
        }
        return;
    }
    let mut seg_off = data_off;
    for (idx, &(start, len)) in runs.iter().enumerate() {
        build_core_phdr(&mut ph, PT_LOAD, PF_R | PF_W, seg_off, start, len, CORE_PAGE);
        if !core_write_all(&mut v, &ph) {
            #[cfg(feature = "diag")]
            if core_diag_slot() {
                crate::dprintln!(
                    "[core-skip] gate=write-phdr-load pid={} sig={} idx={}",
                    pid, sig, idx
                );
            }
            return;
        }
        seg_off += len;
    }
    if !core_write_all(&mut v, &notes) {
        #[cfg(feature = "diag")]
        if core_diag_slot() {
            crate::dprintln!(
                "[core-skip] gate=write-notes pid={} sig={} path=core",
                pid, sig
            );
        }
        return;
    }
    let pad = [0u8; 256];
    let mut left = data_off - (note_off + CORE_NOTE_BYTES as u64);
    while left > 0 {
        let n = core::cmp::min(left as usize, pad.len());
        if !core_write_all(&mut v, &pad[..n]) {
            #[cfg(feature = "diag")]
            if core_diag_slot() {
                crate::dprintln!(
                    "[core-skip] gate=write-pad pid={} sig={} left={}",
                    pid, sig, left
                );
            }
            return;
        }
        left -= n as u64;
    }
    // Page data, 1 KiB at a time (bounded stack use on a dying thread).
    // Unreadable pages are zero-filled so the promised p_filesz stays
    // exact even if a sibling unmaps something mid-dump.
    let mut chunk = [0u8; 1024];
    for &(start, len) in &runs {
        let mut off = 0u64;
        while off < len {
            let n = core::cmp::min(chunk.len() as u64, len - off) as usize;
            let ok = crate::memory::uaccess::copy_from_user_nofault(&mut chunk[..n], start + off);
            if !ok {
                chunk[..n].fill(0);
            }
            if !core_write_all(&mut v, &chunk[..n]) {
                #[cfg(feature = "diag")]
                if core_diag_slot() {
                    crate::dprintln!(
                        "[core-skip] gate=write-data pid={} sig={} start={:#x} off={:#x}",
                        pid, sig, start, off
                    );
                }
                return;
            }
            off += n as u64;
        }
    }
    #[cfg(feature = "diag")]
    if core_diag_slot() {
        crate::dprintln!(
            "[core-ok] path=core pid={} sig={} bytes={} notes={} loads={}",
            pid,
            sig,
            data_off + total as u64,
            CORE_NOTE_BYTES,
            runs.len()
        );
    }
}
