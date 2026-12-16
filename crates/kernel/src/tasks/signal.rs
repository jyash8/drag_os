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
            return Err(crate::arch::x86_64::syscalls::EPERM);
        }
        // SS_AUTODISARM is the only settable flag bit; SS_ONSTACK is
        // accepted as a mode (legacy interface) but, like Linux, is
        // stored verbatim rather than interpreted.
        let mode = ss.ss_flags & !SS_AUTODISARM;
        if mode != SS_DISABLE && mode != SS_ONSTACK && mode != 0 {
            return Err(crate::arch::x86_64::syscalls::EINVAL);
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
            return Err(crate::arch::x86_64::syscalls::ENOMEM);
        }
        t.alt_stack = ss;
    }
    Ok(old)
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
