use super::*;

pub static THREADS_ACTIVE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
pub static CHILD_WAIT_QUEUE: SpinLock<VecDeque<ThreadHandle>> = SpinLock::named("CHILD_WAIT_QUEUE", VecDeque::new());
pub static VFORK_WAIT_QUEUE: SpinLock<VecDeque<ThreadHandle>> = SpinLock::named("VFORK_WAIT_QUEUE", VecDeque::new());
pub static KEYBOARD_WAIT_QUEUE: SpinLock<VecDeque<ThreadHandle>> = SpinLock::named("KEYBOARD_WAIT_QUEUE", VecDeque::new());
pub static INPUT_WAIT_QUEUE: SpinLock<VecDeque<ThreadHandle>> = SpinLock::named("INPUT_WAIT_QUEUE", VecDeque::new());
pub static PIPE_WAIT_QUEUE: SpinLock<VecDeque<ThreadHandle>> = SpinLock::named("PIPE_WAIT_QUEUE", VecDeque::new());
pub static FUTEX_WAIT_QUEUE: SpinLock<VecDeque<ThreadHandle>> = SpinLock::named("FUTEX_WAIT_QUEUE", VecDeque::new());
pub static SYNCOBJ_WAIT_QUEUE: SpinLock<VecDeque<ThreadHandle>> = SpinLock::named("SYNCOBJ_WAIT_QUEUE", VecDeque::new());
pub static IO_WAIT_QUEUE: SpinLock<VecDeque<ThreadHandle>> = SpinLock::named("IO_WAIT_QUEUE", VecDeque::new());

/// Monotonic count of io-worker wakeups (per-ring). Same lost-wakeup
/// closure shape as PIPE_WAKE_SEQ: a worker records the sequence when
/// it finds its ring queue empty; the park branch re-checks it.
pub static IO_WAKE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Monotonic count of pipe/pty/socket broadcast wakeups.
///
/// A `PipeWait` waiter records this at the point it last checked its buffer and
/// re-checks it in the park branch. If it advanced, a producer pushed *after*
/// the empty-check but before the park — the wake found `PIPE_WAIT_QUEUE`
/// empty and would otherwise be lost. Comparing a sequence avoids having the
/// generic park branch know which subsystem (pty, pipe, socket, eventfd) owns
/// the buffer. Bumped only under `SCHEDULER`, in `wake_pipe_waiters`.
pub static PIPE_WAKE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Ferrite-style activity generation for epoll_wait: bumped on every
/// fd-activity wake (pipe/socket/input/keyboard/timer-wheel expiry).
/// epoll_wait skips its readiness rescan when unchanged since the
/// last scan (timerfd-bearing sets excluded: their readiness is
/// clock-derived). Bumped under SCHEDULER in the wake helpers (and
/// lock-free in wake_socket_id/expire_timers).
pub static FD_ACTIVITY_GEN: AtomicU64 = AtomicU64::new(0);

static NEXT_PID: AtomicU64 = AtomicU64::new(1);
pub fn next_pid() -> u64 {
    NEXT_PID.fetch_add(1, Ordering::Relaxed)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingBlock {
    Keyboard,
    ChildWait,
    PipeWait,
    // bitset: FUTEX_BITSET_MATCH_ANY for plain WAIT (Linux forces it),
    // the caller's val3 for WAIT_BITSET. WAKE_BITSET only matches
    // waiters whose bitset intersects the wake bitset (Linux
    // futex_wake: `!(this->bitset & bitset)` skips).
    Futex { uaddr: u64, expected: u32, deadline: u64, pid: u64, private: bool, bitset: u32 },
    // ponytail: epoll_wait park. Lives on PIPE_WAIT_QUEUE (broad fd-activity
    // wakes hit it there); the tick sweep expires deadline!=MAX. No park-time
    // re-check (unlike Futex): re-scanning epoll sets under SCHEDULER would
    // invert lock order, so a wake landing in the scan->park window is lost
    // and delivery waits for the next broad wake or the deadline — bounded
    // (calloop always passes finite timeouts) and the same shape as PipeWait.
    EpollWait { deadline: u64 },
    // ponytail: PTY VTIME read park. Same queue/seq/deadline machinery as
    // EpollWait (broad pipe wakes on data arrival, tick sweep on expiry);
    // a distinct variant so thread dumps name the real reason.
    PipeWaitDeadline { deadline: u64 },
    // Per-socket poll park (Ferrite per-endpoint WaitQueue): lives on the
    // socket's own queue in syscalls/net.rs SOCK_WQS, not PIPE_WAIT_QUEUE;
    // woken by targeted socket readiness (net::poll activity scan) or the
    // tick sweep at deadline. id = socket Arc ptr. v1: inet/udp only
    // (unix keeps the broad pipe queue until its send wake is wired).
    SocketWait { id: u64, deadline: u64 },
    // ponytail: per-open evdev stream key (OpenFile Arc ptr) + device so the
    // park re-checks the same reader the blocked read() drains — Linux-like.
    Input { reader: usize, dev: usize },
    // Terminal job control (SIGTTIN/SIGTTOU): the thread stopped itself
    // because it is in a background process group and must sleep until
    // SIGCONT clears `Process::stopped`. Parked on PIPE_WAIT_QUEUE, which
    // `wake_parked_for_pid` sweeps on resume. Re-checked on every wake by
    // `park_until_stopped_cleared`, so a resume that raced the park is not
    // lost — see that function for why that matters.
    JobControl,
    // Timer-backed nanosleep: parks on FUTEX_WAIT_QUEUE; the per-tick sweep
    // in wake_expired_waiters wakes the thread when now >= deadline.
    // Unlike Futex, no futex-word re-check — always wake on expiry.
    // Interruptible by signal: sys_nanosleep checks pending on resume.
    Sleep { deadline: u64 },
    // ponytail: DRM syncobj wait. Parked on SYNCOBJ_WAIT_QUEUE; wake on signal.
    Syncobj { handle: u32, deadline: u64, pid: u64 },
    // Virtio-gpu execbuffer completion wait. Parks on SYNCOBJ_WAIT_QUEUE
    // (same queue discipline/purge/signal sweeps); woken by the tick reaper
    // via wake_virtgpu_fence_waiters when the host fence resolves, or by
    // the deadline sweep.
    VirtgpuFence { fence_id: u64, deadline: u64, pid: u64 },
    // Kernel-thread (io_uring worker) park on its ring's work queue.
    // Lives on IO_WAIT_QUEUE; woken by `wake_io_waiters(ring_id)` with
    // the PIPE_WAKE_SEQ-style lost-wakeup re-check in the park branch.
    IoWait { ring_id: u64 },
    // CLONE_VFORK parent park (suspended in clone/vfork until the
    // child execs or exits). Unit variant: the sticky done-flag Arc
    // lives on `Thread::vfork_wait` (probed by the smp park arm),
    // keeping this enum Copy+Eq. No deadline (event-only).
    VforkWait,
}

impl PendingBlock {
    /// Expiry deadline (TICKS) for timed variants; None = event-only.
    pub fn deadline(&self) -> Option<u64> {
        match self {
            PendingBlock::Futex { deadline, .. }
            | PendingBlock::Sleep { deadline }
            | PendingBlock::EpollWait { deadline }
            | PendingBlock::PipeWaitDeadline { deadline }
            | PendingBlock::SocketWait { deadline, .. }
            | PendingBlock::Syncobj { deadline, .. }
            | PendingBlock::VirtgpuFence { deadline, .. } => Some(*deadline),
            _ => None,
        }
    }
}

/// Dump every thread's scheduling state: runnable, running, and blocked (with
/// the reason it is blocked on).
///
/// This exists because "the UI is stuck" was measurable but not diagnosable.
/// `[input-stats]` says a consumer stopped draining; it cannot say whether the
/// consumer is parked in `Input`, spinning on a spinlock, or blocked on a
/// pipe/fd/syncobj. Two wrong diagnoses came from inferring that from counters,
/// so the state has to be observable rather than inferred.
///
/// Print outside every lock: clone each queue under its own guard, drop the
/// guard, then print. Holding SCHEDULER or a wait-queue lock across a debugcon
/// write is exactly the lock-order inversion this codebase's invariants forbid.
pub(crate) fn dump_thread_states(reason: &str) {
    use alloc::string::ToString;
    fn line(t: &ThreadHandle, class: &str, queue: &str) {
        let Some(g) = t.try_lock() else {
            crate::dprintln!("  [{:<8}] {:<14} tid=<contended>", class, queue);
            return;
        };
        let (pid, exe) = g
            .process
            .try_lock()
            .map(|p| (p.pid, p.exe_path.clone()))
            .unwrap_or((0, alloc::string::String::new()));
        let blk = match &g.pending_block {
            None => "-".to_string(),
            Some(crate::tasks::PendingBlock::Input { reader, dev }) => {
                alloc::format!("Input{{reader={reader:#x},dev={dev}}}")
            }
            Some(crate::tasks::PendingBlock::PipeWait) => "PipeWait".to_string(),
            Some(crate::tasks::PendingBlock::JobControl) => "JobControl".to_string(),
            Some(crate::tasks::PendingBlock::Keyboard) => "Keyboard".to_string(),
            Some(crate::tasks::PendingBlock::ChildWait) => "ChildWait".to_string(),
            Some(crate::tasks::PendingBlock::VforkWait) => "VforkWait".to_string(),
            Some(crate::tasks::PendingBlock::Sleep { deadline }) => {
                alloc::format!("Sleep{{deadline={deadline}}}")
            }
            Some(crate::tasks::PendingBlock::Futex { .. }) => "Futex".to_string(),
            Some(crate::tasks::PendingBlock::EpollWait { .. }) => "EpollWait".to_string(),
            Some(crate::tasks::PendingBlock::PipeWaitDeadline { .. }) => "PipeWaitDeadline".to_string(),
            Some(crate::tasks::PendingBlock::SocketWait { .. }) => "SocketWait".to_string(),
            Some(crate::tasks::PendingBlock::Syncobj { handle, .. }) => {
                alloc::format!("Syncobj{{handle={handle}}}")
            }
            Some(crate::tasks::PendingBlock::VirtgpuFence { fence_id, .. }) => {
                alloc::format!("VirtgpuFence{{id={fence_id}}}")
            }
            Some(crate::tasks::PendingBlock::IoWait { ring_id }) => {
                alloc::format!("IoWait{{ring={ring_id}}}")
            }
            // No catch-all `Some(_)`: every variant is listed, so a new
            // `PendingBlock` becomes a *compile error* here rather than
            // silently printing "other". That is the point of this dump —
            // it exists because states were undiagnosable, and a block
            // reason that silently degrades to "other" is the failure mode
            // it was written to prevent.
        };
        crate::dprintln!(
            "  [{:<8}] {:<14} tid={} pid={} exe={} last_syscall={} block={} state={:#x}",
            class,
            queue,
            g.id,
            pid,
            exe,
            g.last_syscall_nr,
            blk,
            g.sched_state.load(core::sync::atomic::Ordering::Relaxed)
        );
    }

    crate::dprintln!("[threads] dump: {}", reason);

    // Runnable.
    //
    // try_lock, NOT lock: this runs from the timer tick, i.e. interrupt context
    // with IF=0. A blocking acquire here would spin with interrupts masked
    // waiting for a SCHEDULER holder on the *other* CPU, which cannot make
    // progress because the thing it is waiting for may need this very
    // interrupt to run. That is a self-inflicted deadlock — and the diagnostic
    // must never be able to cause the failure it is diagnosing.
    {
        let run: Vec<ThreadHandle> = {
            let s = match SCHEDULER.try_lock() {
                Some(s) => s,
                _ => {
                    crate::dprintln!("[threads] dump: skipped (SCHEDULER held elsewhere)");
                    return;
                }
            };
            s.iter_threads().cloned().collect()
        };
        crate::dprintln!("[threads] runnable: {}", run.len());
        for t in &run {
            line(t, "RUNNABLE", "sched");
        }
    }

    // TEMP-DIAG: per-CPU RQ contents + GS fault counters.
    {
        for cpu in 0..crate::smp::MAX_CPUS {
            if let Some(rq) = crate::sched::RQS[cpu].try_lock() {
                let handles = rq.snapshot_handles();
                crate::dprintln!("[threads] RQ{} len={} min_vruntime={}", cpu, handles.len(), rq.min_vruntime);
                for t in &handles {
                    line(t, "RUNNABLE", &alloc::format!("rq{cpu}"));
                }
            } else {
                crate::dprintln!("[threads] RQ{}: <busy>", cpu);
            }
        }
    }

    // Running / current per CPU.
    for cpu in 0..crate::smp::MAX_CPUS {
        let cur: Option<ThreadHandle> = crate::smp::CPUS[cpu]
            .try_lock()
            .and_then(|s| s.as_ref()?.current.clone());
        if let Some(t) = cur {
            line(&t, "RUNNING", &alloc::format!("cpu{cpu}"));
        }
    }

    // Blocked, per queue.
    macro_rules! dump_q {
        ($q:expr, $name:expr) => {{
            let v: Vec<ThreadHandle> = match $q.try_lock() {
                Some(g) => g.iter().cloned().collect(),
                None => alloc::vec::Vec::new(),
            };
            if !v.is_empty() {
                crate::dprintln!("[threads] blocked in {}: {}", $name, v.len());
                for t in &v {
                    line(t, "BLOCKED", $name);
                }
            }
        }};
    }
    dump_q!(INPUT_WAIT_QUEUE, "INPUT_WAIT_QUEUE");
    dump_q!(PIPE_WAIT_QUEUE, "PIPE_WAIT_QUEUE");
    dump_q!(KEYBOARD_WAIT_QUEUE, "KEYBOARD_WAIT_QUEUE");
    dump_q!(CHILD_WAIT_QUEUE, "CHILD_WAIT_QUEUE");
    dump_q!(VFORK_WAIT_QUEUE, "VFORK_WAIT_QUEUE");
    dump_q!(FUTEX_WAIT_QUEUE, "FUTEX_WAIT_QUEUE");
    dump_q!(SYNCOBJ_WAIT_QUEUE, "SYNCOBJ_WAIT_QUEUE");
    dump_q!(IO_WAIT_QUEUE, "IO_WAIT_QUEUE");
}

/// Whether a parked thread's `pending_block` variant proves it holds
/// NO constructed lock guard, so exec purge may Dead-erase it (it can
/// never resume, and nothing is leaked). Exhaustive on purpose: a new
/// variant is a compile error here until its park sites are audited.
///
/// Dead-eligible (every park site drops its guards before parking;
/// the parked thread's kernel stack sits in `block_current_thread`'s
/// `sti; int 0x81`, reached via the smp park arms' register-then-
/// recheck, smp.rs:719-1047):
/// - Keyboard (syscalls/mod.rs:427,439 — no guard in scope),
///   Input (fs/vfs.rs:992 transient `input_pop`; fsio/poll.rs:431),
///   PipeWait (fs/vfs.rs:858,896 `drop(pipe_buf)` first; net.rs and
///   ipc/sysv.rs sites park after scoped guard blocks),
///   PipeWaitDeadline (fs/pty.rs:894 — pty guard scoped out at :855),
///   EpollWait (syscalls/epoll.rs:1092 after the scan loop; :1148
///   after `drop(st)`), JobControl (wait.rs:937; callers
///   fs/pty.rs:932, tasks/signal.rs:294,370 park with only transient
///   pred-closure locks), ChildWait (syscalls/proc.rs:1153,1284 —
///   transient `.lock().pending` reads), VforkWait (wait.rs:974;
///   proc.rs:775,989 park after the SCHEDULER push temp drops),
///   Futex (syscalls/misc.rs:301 `sys_futex` holds no guard into the
///   park; seccomp USER_NOTIF `drop(p)` syscalls/mod.rs:693 before
///   :701), Syncobj (drivers/drm/mod.rs:4451,4636 — SYNCOBJS guards
///   live only inside the `satisfied`/find closures),
///   VirtgpuFence (drivers/drm/virtgpu.rs:1802 "Park (without the GPU
///   lock)", park at :1843), SocketWait (fsio/poll.rs:417 — its only
///   park site; the signal-check guard is scoped out at :384-392).
///
/// Boundary-only (a guard CAN be held across the park — erasing such
/// a thread strands the guard forever):
/// - Sleep: parked on FUTEX_WAIT_QUEUE (smp.rs:948) but the variant
///   is shared by guard-free sleeps (nanosleep, poll timeouts) and
///   guard-HOLDING slices: virtio-blk's unrouted wait parks Sleep at
///   drivers/virtio/blk.rs:686,870 while the caller holds the raw
///   `BLK_DEV` guard (blk.rs:41,418,943), and SleepMutex contenders
///   park Sleep slices (arch/sync/spinlock.rs:823) underneath
///   whatever outer guards their caller holds (e.g. ext4 inode/
///   superblock SleepMutex holders doing I/O). Ambiguous variant
///   => boundary, per "when in doubt, boundary-death is the safe
///   class".
/// - IoWait: drivers/virtio/blk.rs:681,860 park IoWait under
///   `BLK_DEV` (same cites); the guard-free io_uring/poll IoWait
///   sites share the variant, so it is boundary as a class.
/// - None: no park in flight to audit => boundary.
fn purge_dead_eligible(pb: Option<PendingBlock>) -> bool {
    match pb {
        Some(
            PendingBlock::Keyboard
            | PendingBlock::Input { .. }
            | PendingBlock::PipeWait
            | PendingBlock::PipeWaitDeadline { .. }
            | PendingBlock::EpollWait { .. }
            | PendingBlock::JobControl
            | PendingBlock::ChildWait
            | PendingBlock::VforkWait
            | PendingBlock::Futex { .. }
            | PendingBlock::Syncobj { .. }
            | PendingBlock::VirtgpuFence { .. }
            | PendingBlock::SocketWait { .. },
        ) => true,
        Some(PendingBlock::Sleep { .. } | PendingBlock::IoWait { .. }) | None => false,
    }
}

/// Pull a set of threads out of the run queue *and* every wait queue.
///
/// Adding a thread to a new wait queue without also covering it here is how a
/// reaped sibling comes back to life: it stays parked on a queue nobody prunes,
/// a later `wake_*_waiters` re-enqueues it, and it then runs against a process
/// that is already gone. `exit_group` had exactly that hole — it cleared
/// `SCHEDULER` but not the wait queues (see the call in `exit_current_thread`).
///
/// Takes one lock at a time, never two: the global order is
/// `SCHEDULER -> CPUS[k] -> wait-queues -> process.lock()`, and a wait queue is
/// always released before the next is taken.
///
/// Classification (verifier #11 item 2: the constructed-guard residue
/// of the FRAME_TO_KEY incident — the cli-before-CAS fix in
/// arch/sync/spinlock.rs closed only the acquire window, so a sibling
/// PREEMPTED while holding a constructed guard is Runnable, and one
/// parked in a blk/SleepMutex slice is Sleeping-on-Sleep/IoWait;
/// Dead-erasing either strands its guard forever):
/// - Dead (unreachable + provably guard-free): state ST_SLEEPING with
///   a `purge_dead_eligible` pending variant, not current anywhere —
///   full retain-removal (SCHEDULER heap + wait queues + own socket
///   queue), RQ erase, `mark_dead`, `purge_killed` (straggler
///   hardening), and `purge_done` when not current. Already-ST_DEAD
///   handles confirm the same way (idempotent).
/// - Boundary (everything else: RUNNING, RUNNABLE, NEW, Sleeping on
///   Sleep/IoWait or with no pending variant, current anywhere):
///   `purge_killed` + WAKE_PENDING only — NO retain-removal, NO RQ
///   erase, NO `mark_dead`. The thread must run to its next
///   user-mode boundary to drop its guards (`resume_with_signals`
///   fails it thread-only there, tasks.rs:3459; the exit tail sets
///   `purge_done`). Retain-removing a Sleeping boundary thread would
///   strand it: its queue entry + deadline/completion wake IS its
///   resume path back into the syscall that drops the guard (blk
///   Sleep slices expire via the timer wheel; routed IoWait wakes on
///   the INTx completion peek; both bounded by blk's 5 s deadline —
///   blk.rs io_legacy/wait_head). A guard-free sleeper misclassified
///   here (e.g. nanosleep sharing the Sleep variant) is merely
///   slower to reap: the exec barrier's bounded spin + flush belt in
///   sys_execve_path covers the residue.
///
/// Race discipline: every wake claim (broadcast drains, timer-wheel
/// expiry in time.rs `expire_timers`, signal sweeps) clears
/// `pending_block` under `t.lock()` before enqueueing, and enqueue's
/// CAS gate refuses ST_DEAD. So: snapshot (state, pending) and set
/// `purge_killed` under each thread lock; retain-remove provisional
/// Dead ids; then RE-CONFIRM under the thread lock (state still
/// Sleeping, pending unchanged) before `mark_dead` — a thread woken
/// mid-purge fails the re-confirm and downgrades to boundary, and a
/// thread claimed after the mark finds the CAS gate closed. Inside
/// the re-confirm lock only atomic stores happen (no nested locks).
pub(crate) fn purge_threads_from_queues(
    ids: &alloc::collections::BTreeSet<u64>,
    handles: &[ThreadHandle],
) {
    if ids.is_empty() {
        return;
    }

    // Boundary death: purge_killed at the next user boundary (the
    // current syscall completes and drops its locks first), plus
    // WAKE_PENDING so a RUNNING sibling's tick skips any mid-park
    // sleep and reaches that boundary instead of parking into a wait
    // queue nobody will wake again. pending_block is cleared ONLY
    // for RUNNING (its tick consumes WAKE_PENDING and clears it
    // itself, smp.rs:712); for a Sleeping boundary thread the
    // pending variant is its resume routing and must stay.
    let boundary_death = |h: &ThreadHandle| {
        {
            let mut g = h.lock();
            g.purge_killed = true;
            if crate::sched_rq::state_of(h) == crate::sched_rq::ST_RUNNING {
                g.pending_block = None;
            }
        }
        crate::sched_rq::set_wake_pending(h);
    };

    // Belt for the already-DEAD straggler dispatched before marking:
    // a confirmed-Dead thread (Sleeping at re-confirm, or already
    // DEAD) cannot be current — dispatch requires a wake claim under
    // this same thread lock — so a try_lock miss (contended CPUS)
    // cannot hide a current carrier here. A current straggler is
    // left purge_done=false; its tick Dead-exit sets it via
    // exit_thread_internal (was_purged, purge_killed set in phase 1).
    let is_current_anywhere = |h: &ThreadHandle| -> bool {
        for cpu in 0..crate::smp::MAX_CPUS {
            if let Some(slot) = crate::smp::CPUS[cpu].try_lock() {
                if slot
                    .as_ref()
                    .and_then(|c| c.current.as_ref())
                    .map_or(false, |c| alloc::sync::Arc::ptr_eq(c, h))
                {
                    return true;
                }
            }
        }
        false
    };

    // Phase 1 — classify under each thread lock; purge_killed=true on
    // BOTH classes (Dead: straggler hardening so a thread dispatched
    // before marking never takes group/last-thread paths against the
    // new image; boundary: the death machinery itself).
    let mut boundary_ids = alloc::collections::BTreeSet::new();
    let mut dead_candidates: Vec<(ThreadHandle, Option<PendingBlock>)> = Vec::new();
    let mut boundary: Vec<ThreadHandle> = Vec::new();
    for h in handles {
        let (id, state, pb) = {
            let mut g = h.lock();
            g.purge_killed = true;
            (g.id, crate::sched_rq::state_of(h), g.pending_block)
        };
        if state == crate::sched_rq::ST_DEAD
            || (state == crate::sched_rq::ST_SLEEPING && purge_dead_eligible(pb))
        {
            dead_candidates.push((h.clone(), pb));
        } else {
            boundary_ids.insert(id);
            boundary.push(h.clone());
        }
    }

    // Phase 2 — retain-remove only non-boundary ids (one lock at a
    // time; boundary threads keep every queue entry and RQ link —
    // their wake path is how they reach the boundary). Ids with no
    // handle keep the old retain-out behaviour.
    let retain_ids: alloc::collections::BTreeSet<u64> =
        ids.difference(&boundary_ids).copied().collect();
    if !retain_ids.is_empty() {
        SCHEDULER.lock().retain(|t| !retain_ids.contains(&t.lock().id));
        PIPE_WAIT_QUEUE.lock().retain(|t| !retain_ids.contains(&t.lock().id));
        INPUT_WAIT_QUEUE.lock().retain(|t| !retain_ids.contains(&t.lock().id));
        KEYBOARD_WAIT_QUEUE.lock().retain(|t| !retain_ids.contains(&t.lock().id));
        CHILD_WAIT_QUEUE.lock().retain(|t| !retain_ids.contains(&t.lock().id));
        VFORK_WAIT_QUEUE.lock().retain(|t| !retain_ids.contains(&t.lock().id));
        FUTEX_WAIT_QUEUE.lock().retain(|t| !retain_ids.contains(&t.lock().id));
        SYNCOBJ_WAIT_QUEUE.lock().retain(|t| !retain_ids.contains(&t.lock().id));
        // SocketWait parks on its own per-socket queue, which the
        // retains above never covered (a Dead-erased waiter lingered
        // there until a drain discarded it — harmless only because
        // pending_block stayed Some and the enqueue CAS refused DEAD).
        for (h, pb) in &dead_candidates {
            if let Some(PendingBlock::SocketWait { id: sid, .. }) = pb {
                crate::arch::x86_64::syscalls::net::socket_wq_remove(*sid, h);
            }
        }
    }

    // Phase 3 — confirm Dead under the thread lock, then erase +
    // mark done. A candidate woken since phase 1 (pending cleared by
    // its claim, state moved on) fails the re-confirm and downgrades
    // to boundary death: it is Runnable/Running-bound and must run
    // its syscall out. RQ erase after the mark covers only the belt
    // case (a Sleeping thread is not tree-linked; a post-mark wake
    // cannot link a DEAD thread — the enqueue CAS gate refuses it).
    for (h, pb) in &dead_candidates {
        let confirmed = {
            let g = h.lock();
            let st = crate::sched_rq::state_of(h);
            let ok = st == crate::sched_rq::ST_DEAD
                || (st == crate::sched_rq::ST_SLEEPING && g.pending_block == *pb);
            if ok {
                crate::sched_rq::mark_dead(h);
            }
            ok
        };
        if confirmed {
            for cpu in 0..crate::smp::MAX_CPUS {
                crate::sched::RQS[cpu].lock().remove(h);
            }
            if !is_current_anywhere(h) {
                h.lock()
                    .purge_done
                    .store(true, core::sync::atomic::Ordering::Release);
            }
        } else {
            boundary_death(h);
        }
    }
    for h in &boundary {
        boundary_death(h);
    }
}

/// Pre-wake pass over CPUS slots for the non-futex/non-syncobj wait queues.
///
/// A thread in `block_current_thread(Keyboard/Input/Pipe)` has set
/// `pending_block` and is about to `sti; int 0x81` but has NOT yet been parked
/// into the wait queue by `timer_tick`. If the wake here only drains the wait
/// queue, that still-`current` thread is missed by this wake, and — worse — if
/// it had already been pushed into the wait queue and then the enqueue below
/// re-adds it while it is still `current`, it is double-owned and the park
/// path's `check_no_double_owner` panics (INV3[park]).
///
/// So, mirroring `wake_futex_waiters`/`wake_syncoff_waiters`, clear
/// `pending_block` on any mid-park `current` thread (no enqueue — the park
/// branch's register-then-recheck resumes it). `matches` selects the target
/// threads; it must not clear unrelated mid-park threads.
///
/// Returns the number of CPUS-slot threads cleared.
pub(crate) fn wake_midpark_cpus(matches: impl Fn(&PendingBlock) -> bool) -> usize {
    let mut cleared = 0;
    for cpu_id in 0..crate::smp::MAX_CPUS {
        let mut cpu = crate::smp::CPUS[cpu_id].lock();
        if let Some(cpu_data) = cpu.as_mut() {
            if let Some(t) = cpu_data.current.as_mut() {
                let mut g = t.lock();
                let hit = match g.pending_block.as_ref() {
                    Some(p) => matches(p),
                    None => false,
                };
                if hit {
                    g.pending_block = None;
                    cleared += 1;
                }
            }
        }
    }
    cleared
}

pub(crate) fn wake_pipe_waiters() {
    let mut sched = SCHEDULER.lock();
    // Woken handles are placed on the waker's local RQ after the drain
    // (SCHEDULER still serializes the seq bump + park re-check window).
    // Advance the sequence *before* draining the queue. A waiter that has
    // checked its buffer but has not yet parked will see the change in the
    // park branch and re-check instead of sleeping through this wake. Wakers
    // and the park branch both hold SCHEDULER, so this compare is exact.
    let seq = PIPE_WAKE_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
    FD_ACTIVITY_GEN.fetch_add(1, Ordering::Relaxed);
    // Clear a still-`current` mid-park pipe waiter (skip enqueue; its park
    // re-check sees seq changed and resumes). Avoids INV3[park] double-owner.
    wake_midpark_cpus(|p| matches!(p, PendingBlock::PipeWait | PendingBlock::EpollWait { .. } | PendingBlock::PipeWaitDeadline { .. }));
    let mut wq = PIPE_WAIT_QUEUE.lock();
    let mut woken: Vec<ThreadHandle> = Vec::new();
    while let Some(t) = wq.pop_front() {
        let claimed = {
            let mut g = t.lock();
            // Parked->runnable claim: only the waker that transitions
            // pending_block Some->None may enqueue. A thread already
            // claimed (woken, picked, running) still lingering in this
            // queue until self-removal must NOT be enqueued again --
            // that double-dispatches it (current on two CPUs at once,
            // corrupted saved frames). Mirrors expire_timers' claim.
            let claimed = g.pending_block.is_some();
            if claimed {
                g.pending_block = None;
                g.pipe_seq_baseline = seq;
            }
            claimed
        };
        if claimed {
            woken.push(t);
        }
    }
    drop(wq);
    drop(sched);
    for t in &woken {
        crate::sched::wake_to_local(t, 4);
    }
}

/// Wake kernel threads parked on `ring_id`'s IO_WAIT_QUEUE entries.
/// Same sequence discipline as `wake_pipe_waiters`: advance the seq
/// under SCHEDULER first, clear mid-park currents, then drain matching
/// waiters onto the run queue with the new baseline.
pub(crate) fn wake_io_waiters(ring_id: u64) {
    let mut sched = SCHEDULER.lock();
    let seq = IO_WAKE_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
    wake_midpark_cpus(|p| matches!(p, PendingBlock::IoWait { ring_id: r } if *r == ring_id));
    let mut wq = IO_WAIT_QUEUE.lock();
    let mut kept: VecDeque<ThreadHandle> = VecDeque::new();
    while let Some(t) = wq.pop_front() {
        if matches!(t.lock().pending_block, Some(PendingBlock::IoWait { ring_id: r }) if r == ring_id) {
            t.lock().pending_block = None;
            t.lock().pipe_seq_baseline = seq;
            sched.enqueue_with_boost(t, 4);
        } else {
            kept.push_back(t);
        }
    }
    *wq = kept;
}

pub(crate) fn wake_input_waiters() {
    FD_ACTIVITY_GEN.fetch_add(1, Ordering::Relaxed);
    let mut sched = SCHEDULER.lock();
    // Mid-park Input waiter on a CPUS slot: clear pending_block (its park
    // re-check sees the pushed event and resumes). No enqueue -> no double-owner.
    wake_midpark_cpus(|p| matches!(p, PendingBlock::Input { .. }));
    let mut wq = INPUT_WAIT_QUEUE.lock();
    let mut woken: Vec<ThreadHandle> = Vec::new();
    while let Some(t) = wq.pop_front() {
        let claimed = {
            let mut g = t.lock();
            // Parked->runnable claim: only the waker that transitions
            // pending_block Some->None may enqueue. A thread already
            // claimed (woken, picked, running) still lingering in this
            // queue until self-removal must NOT be enqueued again --
            // that double-dispatches it (current on two CPUs at once,
            // corrupted saved frames). Mirrors expire_timers' claim.
            let claimed = g.pending_block.is_some();
            if claimed {
                g.pending_block = None;
            }
            claimed
        };
        if claimed {
            woken.push(t);
        }
    }
    drop(wq);
    drop(sched);
    for t in &woken {
        crate::sched::wake_to_local(t, 4);
    }
}

pub(crate) fn wake_keyboard_waiters() {
    FD_ACTIVITY_GEN.fetch_add(1, Ordering::Relaxed);
    let mut sched = SCHEDULER.lock();
    // Mid-park Keyboard waiter on a CPUS slot: clear pending_block (its park
    // re-check sees the keystroke and resumes). No enqueue -> no double-owner.
    wake_midpark_cpus(|p| matches!(p, PendingBlock::Keyboard));
    let mut wq = KEYBOARD_WAIT_QUEUE.lock();
    let mut woken: Vec<ThreadHandle> = Vec::new();
    while let Some(t) = wq.pop_front() {
        let claimed = {
            let mut g = t.lock();
            // Parked->runnable claim: only the waker that transitions
            // pending_block Some->None may enqueue. A thread already
            // claimed (woken, picked, running) still lingering in this
            // queue until self-removal must NOT be enqueued again --
            // that double-dispatches it (current on two CPUs at once,
            // corrupted saved frames). Mirrors expire_timers' claim.
            let claimed = g.pending_block.is_some();
            if claimed {
                g.pending_block = None;
            }
            claimed
        };
        if claimed {
            woken.push(t);
        }
    }
    drop(wq);
    drop(sched);
    for t in &woken {
        crate::sched::wake_to_local(t, 4);
    }
}

pub(crate) fn wake_futex_waiters(uaddr: u64, max_wake: usize, caller_pid: u64, private: bool) -> usize {
    // Every non-BITSET wake (plain WAKE, WAKE_OP, robust/ctid walks)
    // is MATCH_ANY in Linux (do_futex forces val3=FUTEX_BITSET_MATCH_ANY).
    wake_futex_waiters_bitset(uaddr, max_wake, caller_pid, private, u32::MAX)
}

pub(crate) fn wake_futex_waiters_bitset(uaddr: u64, max_wake: usize, caller_pid: u64, private: bool, wake_bitset: u32) -> usize {
    let mut sched = SCHEDULER.lock();
    let mut woken = 0;

    // For a private futex (FUTEX_PRIVATE), only threads of the same process
    // share the word, so match on pid. For a shared futex (MAP_SHARED), any
    // process may wake any waiter on the same uaddr — the pid check must be
    // skipped, otherwise a cross-process wake is dropped and the waiter sleeps
    // forever. This is the fix for the shared-futex deadlock.
    let pid_matches = |pid: u64| !private || pid == caller_pid || caller_pid == 0;

    // Check CPUS slots first: if a thread on another CPU is currently in
    // block_current_thread(PendingBlock::Futex) executing `sti; int 0x81`
    // before timer_tick parks it, clearing pending_block prevents it from
    // being parked into FUTEX_WAIT_QUEUE and missing this wakeup.
    for cpu_id in 0..crate::smp::MAX_CPUS {
        if woken >= max_wake {
            break;
        }
        let mut cpu = crate::smp::CPUS[cpu_id].lock();
        if let Some(cpu_data) = cpu.as_mut() {
            if let Some(t) = cpu_data.current.as_mut() {
                let pb = t.lock().pending_block;
                if let Some(PendingBlock::Futex { uaddr: a, pid, bitset, .. }) = pb {
                    if a == uaddr && pid_matches(pid) && bitset & wake_bitset != 0 {
                        t.lock().pending_block = None;
                        woken += 1;
                    }
                }
            }
        }
    }

    let mut wq = FUTEX_WAIT_QUEUE.lock();
    let mut kept = VecDeque::with_capacity(wq.len());
    while let Some(t) = wq.pop_front() {
        if woken < max_wake
            && matches!(t.lock().pending_block, Some(PendingBlock::Futex { uaddr: a, pid, bitset, .. }) if a == uaddr && pid_matches(pid) && bitset & wake_bitset != 0)
        {
            let mut t = t;
            t.lock().pending_block = None;
            sched.enqueue_with_boost(t, 4);
            woken += 1;
        } else {
            kept.push_back(t);
        }
    }
    *wq = kept;
    woken
}

/// Wake all threads blocked on a specific syncobj handle.
/// Lock order: SCHEDULER -> SYNCOBJ_WAIT_QUEUE (matches the park path).
pub(crate) fn wake_syncoff_waiters(handle: u32, pid: u64) -> usize {
    let mut sched = SCHEDULER.lock();
    let mut woken = 0;

    // Check CPUS slots first: threads currently in block_current_thread(Syncobj)
    // before timer_tick parks them. The thread is still running on that CPU,
    // so clearing pending_block is enough (no enqueue — it was never parked).
    for cpu_id in 0..crate::smp::MAX_CPUS {
        let mut cpu = crate::smp::CPUS[cpu_id].lock();
        if let Some(cpu_data) = cpu.as_mut() {
            if let Some(t) = cpu_data.current.as_mut() {
                let pb = t.lock().pending_block;
                if let Some(PendingBlock::Syncobj { handle: h, pid: p, .. }) = pb {
                    if h == handle && (p == pid || pid == 0) {
                        t.lock().pending_block = None;
                        woken += 1;
                    }
                }
            }
        }
    }

    let mut wq = SYNCOBJ_WAIT_QUEUE.lock();
    let mut kept = VecDeque::with_capacity(wq.len());
    while let Some(t) = wq.pop_front() {
        let hit = {
            let pb = t.lock().pending_block;
            matches!(pb, Some(PendingBlock::Syncobj { handle: h, pid: p, .. }) if h == handle && (p == pid || pid == 0))
        };
        if hit {
            t.lock().pending_block = None;
            sched.enqueue_with_boost(t, 4);
            woken += 1;
        } else {
            kept.push_back(t);
        }
    }
    *wq = kept;
    woken
}

/// Wake virtio-gpu execbuffer waiters whose fence id is <= `max_id`.
/// Same queue/lock discipline as `wake_syncoff_waiters`: SCHEDULER ->
/// SYNCOBJ_WAIT_QUEUE, mid-park currents cleared without enqueue.
pub(crate) fn wake_virtgpu_fence_waiters_up_to(max_id: u64) -> usize {
    let mut sched = SCHEDULER.lock();
    let mut woken = 0;
    for cpu_id in 0..crate::smp::MAX_CPUS {
        let mut cpu = crate::smp::CPUS[cpu_id].lock();
        if let Some(cpu_data) = cpu.as_mut() {
            if let Some(t) = cpu_data.current.as_mut() {
                let pb = t.lock().pending_block;
                if let Some(PendingBlock::VirtgpuFence { fence_id, .. }) = pb {
                    if fence_id <= max_id {
                        t.lock().pending_block = None;
                        woken += 1;
                    }
                }
            }
        }
    }
    let mut wq = SYNCOBJ_WAIT_QUEUE.lock();
    let mut kept = VecDeque::with_capacity(wq.len());
    while let Some(t) = wq.pop_front() {
        let hit = matches!(t.lock().pending_block, Some(PendingBlock::VirtgpuFence { fence_id, .. }) if fence_id <= max_id);
        if hit {
            t.lock().pending_block = None;
            sched.enqueue_with_boost(t, 4);
            woken += 1;
            continue;
        }
        kept.push_back(t);
    }
    *wq = kept;
    woken
}

/// Wake virtio-gpu execbuffer waiters for exactly `fence_id` (failure and
/// unconfirmed resolutions do not cascade to earlier fences).
pub(crate) fn wake_virtgpu_fence_waiters_exact(fence_id: u64) -> usize {
    let mut sched = SCHEDULER.lock();
    let mut woken = 0;
    for cpu_id in 0..crate::smp::MAX_CPUS {
        let mut cpu = crate::smp::CPUS[cpu_id].lock();
        if let Some(cpu_data) = cpu.as_mut() {
            if let Some(t) = cpu_data.current.as_mut() {
                let pb = t.lock().pending_block;
                if let Some(PendingBlock::VirtgpuFence { fence_id: f, .. }) = pb {
                    if f == fence_id {
                        t.lock().pending_block = None;
                        woken += 1;
                    }
                }
            }
        }
    }
    let mut wq = SYNCOBJ_WAIT_QUEUE.lock();
    let mut kept = VecDeque::with_capacity(wq.len());
    while let Some(t) = wq.pop_front() {
        let hit = matches!(t.lock().pending_block, Some(PendingBlock::VirtgpuFence { fence_id: f, .. }) if f == fence_id);
        if hit {
            t.lock().pending_block = None;
            sched.enqueue_with_boost(t, 4);
            woken += 1;
            continue;
        }
        kept.push_back(t);
    }
    *wq = kept;
    woken
}

pub(crate) fn requeue_futex_waiters(
    uaddr1: u64,
    max_wake: usize,
    uaddr2: u64,
    max_requeue: usize,
    caller_pid: u64,
    private: bool,
) -> (usize, usize) {
    let mut sched = SCHEDULER.lock();
    let mut woken = 0;
    let mut requeued = 0;

    // Same private/shared semantics as wake_futex_waiters (see there).
    let pid_matches = |pid: u64| !private || pid == caller_pid || caller_pid == 0;

    // Check CPUS slots first: threads currently in block_current_thread
    for cpu_id in 0..crate::smp::MAX_CPUS {
        if woken >= max_wake && requeued >= max_requeue {
            break;
        }
        let mut cpu = crate::smp::CPUS[cpu_id].lock();
        if let Some(cpu_data) = cpu.as_mut() {
            if let Some(t) = cpu_data.current.as_mut() {
                let pb = t.lock().pending_block;
                if let Some(PendingBlock::Futex { uaddr: a, pid, .. }) = pb {
                    if a == uaddr1 && pid_matches(pid) {
                        if woken < max_wake {
                            t.lock().pending_block = None;
                            woken += 1;
                        } else if requeued < max_requeue {
                            // Clear pending_block so it returns to userspace and locks uaddr2 directly
                            t.lock().pending_block = None;
                            requeued += 1;
                        }
                    }
                }
            }
        }
    }

    let mut wq = FUTEX_WAIT_QUEUE.lock();
    let mut kept = VecDeque::with_capacity(wq.len());
    while let Some(t) = wq.pop_front() {
        let is_match = match t.lock().pending_block {
            Some(PendingBlock::Futex { uaddr, pid, .. }) => uaddr == uaddr1 && pid_matches(pid),
            _ => false,
        };
        if is_match {
            if woken < max_wake {
                t.lock().pending_block = None;
                sched.enqueue_with_boost(t, 4);
                woken += 1;
            } else if requeued < max_requeue {
                if let Some(PendingBlock::Futex { ref mut uaddr, .. }) = t.lock().pending_block {
                    *uaddr = uaddr2;
                }
                requeued += 1;
                kept.push_back(t);
            } else {
                kept.push_back(t);
            }
        } else {
            kept.push_back(t);
        }
    }
    *wq = kept;
    (woken, requeued)
}

/// Wake any threads sleeping (PendingBlock::Sleep) that belong to `pid`.
/// Called by sys_kill so that nanosleep is signal-interruptible: the thread
/// wakes, sys_nanosleep re-checks pending signals, and returns EINTR.
/// Lock order: SCHEDULER -> FUTEX_WAIT_QUEUE (same as wake_futex_waiters).
pub(crate) fn wake_sleep_waiters_for_pid(pid: u64) {
    let mut sched = SCHEDULER.lock();
    let mut wq = FUTEX_WAIT_QUEUE.lock();
    let mut kept = VecDeque::with_capacity(wq.len());
    while let Some(t) = wq.pop_front() {
        let is_sleep = matches!(t.lock().pending_block, Some(PendingBlock::Sleep { .. }));
        if is_sleep {
            let t_pid = t.lock().process.try_lock().map(|p| p.pid).unwrap_or(0);
            match t_pid {
                t_pid if t_pid == pid => {
                    t.lock().pending_block = None;
                    sched.enqueue_with_boost(t, 4);
                }
                 _ => {
                    kept.push_back(t);
                }
                _ => {
                    // process.lock() contended — keep in queue for later
                    kept.push_back(t);
                }
            }
        } else {
            kept.push_back(t);
        }
    }
    *wq = kept;
}

/// Wake timed waiters whose deadline passed: futex waits (ETIMEDOUT) and
/// epoll waits (re-scan on resume) parked with a tick deadline.
/// Scans FUTEX_WAIT_QUEUE (Futex) and PIPE_WAIT_QUEUE (EpollWait only —
/// plain PipeWait has no deadline and is skipped).
/// Same lock order as the wake helpers: SCHEDULER -> wait-queue.
/// Called once per timer tick (CPU0) with no locks held.
/// Established: time.rs timer_rust_handler (lock-free tick context).
// NOTE (2026-12-10): blocking locks are correct HERE — this runs
// from idle service (smp.rs cpu_idle_loop_inner), no locks held,
// IF=0 but other-CPU holders always progress. It must NEVER be
// called from the timer tick (pre-EOI): the SCHEDULER -> queue ->
// thread.lock chain formed cross-CPU cycles vs park arms and wedged
// CPU0's tick, freezing TICKS and all timed wakeups globally.
pub(crate) fn wake_expired_waiters(now: u64) -> usize {
    // ponytail: fast path — most ticks nothing expires. Peek under the
    // wait-queue lock alone; take SCHEDULER + rebuild only when something
    // actually expired. Same expiries, same tick (rescan is full).
    fn futex_expired(t: &ThreadHandle, now: u64) -> bool {
        matches!(t.lock().pending_block,
            Some(PendingBlock::Futex { deadline, .. }) if deadline <= now)
            || matches!(t.lock().pending_block,
            Some(PendingBlock::Sleep { deadline }) if deadline <= now)
    }
    fn epoll_expired(t: &ThreadHandle, now: u64) -> bool {
        matches!(t.lock().pending_block,
            Some(PendingBlock::EpollWait { deadline }) if deadline <= now)
            || matches!(t.lock().pending_block,
                Some(PendingBlock::PipeWaitDeadline { deadline }) if deadline <= now)
    }
    fn syncobj_expired(t: &ThreadHandle, now: u64) -> bool {
        matches!(t.lock().pending_block, Some(PendingBlock::Syncobj { deadline, .. }) if deadline <= now)
            || matches!(t.lock().pending_block, Some(PendingBlock::VirtgpuFence { deadline, .. }) if deadline <= now)
    }
    let mut woken = 0;
    // Futex + Sleep deadlines (both live on FUTEX_WAIT_QUEUE).
    let need_futex = FUTEX_WAIT_QUEUE.try_lock().map(|g| g.iter().any(|t| futex_expired(t, now))).unwrap_or(false);
    if need_futex {
        // try_lock: never block the tick handler on SCHEDULER (a wedged
        // holder would stall timer delivery pre-EOI); retry next tick.
        if let Some(mut sched) = SCHEDULER.try_lock() {
        let mut wq = FUTEX_WAIT_QUEUE.lock();
        let mut kept = VecDeque::with_capacity(wq.len());
        while let Some(t) = wq.pop_front() {
            if futex_expired(&t, now) {
                t.lock().pending_block = None;
                sched.enqueue_with_boost(t, 4);
                woken += 1;
            } else {
                kept.push_back(t);
            }
        }
        *wq = kept;
        }
    }
    // Syncobj deadlines.
    let need_syncobj = SYNCOBJ_WAIT_QUEUE.try_lock().map(|g| g.iter().any(|t| syncobj_expired(t, now))).unwrap_or(false);
    if need_syncobj {
        if let Some(mut sched) = SCHEDULER.try_lock() {
        let mut wq = SYNCOBJ_WAIT_QUEUE.lock();
        let mut kept = VecDeque::with_capacity(wq.len());
        while let Some(t) = wq.pop_front() {
            if syncobj_expired(&t, now) {
                t.lock().pending_block = None;
                sched.enqueue_with_boost(t, 4);
                woken += 1;
            } else {
                kept.push_back(t);
            }
        }
        *wq = kept;
        }
    }
    // Epoll deadlines (same queue as pipes for broad fd-activity wakes).
    let need_epoll = PIPE_WAIT_QUEUE.try_lock().map(|g| g.iter().any(|t| epoll_expired(t, now))).unwrap_or(false);
    if need_epoll {
        if let Some(mut sched) = SCHEDULER.try_lock() {
        let mut wq = PIPE_WAIT_QUEUE.lock();
        let mut kept = VecDeque::with_capacity(wq.len());
        while let Some(t) = wq.pop_front() {
            if epoll_expired(&t, now) {
                t.lock().pending_block = None;
                sched.enqueue_with_boost(t, 4);
                woken += 1;
            } else {
                kept.push_back(t);
            }
        }
        *wq = kept;
        }
    }
    // Per-socket poll deadlines (own queues in net.rs registry).
    {
        let entries = crate::arch::x86_64::syscalls::net::socket_wq_snapshot();
        for (sid, entry) in entries {
            let expired = {
                let q = entry.q.lock();
                q.iter().any(|t| {
                    let pb = t.lock().pending_block;
                    matches!(pb, Some(PendingBlock::SocketWait { deadline, .. }) if deadline <= now)
                })
            };
            if expired {
                crate::arch::x86_64::syscalls::net::wake_socket_id(sid);
                woken += 1;
            }
        }
    }
    woken
}

/// Park until the process is no longer stopped, or `pred` says it may proceed.
///
/// This closes the stop/resume race that a plain park loses. The sequence for
/// terminal job control is: the process marks itself stopped, then parks. A
/// `SIGCONT` arriving in between runs its wait-queue sweep *before* this
/// thread is in any queue, finds nothing, and the thread then parks forever --
/// stopped, asleep, and never woken. That is a hang, not a stop.
///
/// Here the thread parks and, on every wake, re-tests the stop flag rather
/// than assuming the wake was the resume. If it wakes and is still stopped it
/// simply parks again, so a SIGCONT that raced the park is caught on the next
/// dispatch. The pending-stop invariant (`Process::stopped`) is therefore the
/// synchronisation point, not queue membership.
///
/// `pred` is called with the process locked *not* held — it may take other
/// locks.
pub(crate) fn park_until_stopped_cleared<F: FnMut() -> bool>(mut pred: F) {
    // Publish the park reason on this thread *before* the first condition
    // test.
    //
    // `pred` is what marks the process stopped, and the stop is what a
    // `SIGCONT`/`tcsetpgrp` acts on. If the reason were set inside
    // `block_current_thread` (after `pred` ran), a resume landing in that
    // window would sweep the wait queues, find this thread in none of them,
    // and return — leaving it to park afterwards with nobody left to wake it.
    // Setting it first makes the thread findable by every wake that follows.
    set_current_pending_block(Some(PendingBlock::JobControl));
    loop {
        if pred() {
            set_current_pending_block(None);
            return;
        }
        block_current_thread(PendingBlock::JobControl);
        // Wake and immediately re-test: `block_current_thread` returns for any
        // reason (a broad wake, a spurious tick), not only for our resume.
        if pred() {
            set_current_pending_block(None);
            return;
        }
    }
}

/// CLONE_VFORK parent park (vfork audit B): suspend the calling
/// thread until the child signals `done` (successful exec or
/// last-thread exit, via [`release_vfork`]). Modeled on
/// `park_until_stopped_cleared`: publish the probe (`vfork_wait`)
/// BEFORE the first test so a release landing in the park window is
/// findable by the wake sweep, then re-test the sticky flag on every
/// wake. The loop condition is the captured `done` Arc itself, so a
/// spurious wake (broad sweep, unrelated SIGCHLD — see
/// `block_current_thread`'s VforkWait exemption) simply re-parks. A
/// zombie process exits here instead of re-parking; `block_current_thread`
/// enforces the same guard.
pub(crate) fn park_vfork_done(done: &Arc<core::sync::atomic::AtomicU32>) {
    set_current_vfork_wait(Some(Arc::clone(done)));
    loop {
        if done.load(Ordering::Acquire) != 0 {
            break;
        }
        if current_thread()
            .map(|t| {
                let proc = t.lock().process.clone();
                proc.lock().status == ProcessStatus::Zombie
            })
            .unwrap_or(false)
        {
            set_current_vfork_wait(None);
            exit_current_thread(0);
        }
        block_current_thread(PendingBlock::VforkWait);
    }
    set_current_vfork_wait(None);
}

/// Write `vfork_wait` on this CPU's current thread (CPUS-slot path,
/// like [`set_current_pending_block`]; never via a `current_thread()`
/// clone, invariant 5).
fn set_current_vfork_wait(v: Option<Arc<core::sync::atomic::AtomicU32>>) {
    let cpu_id = crate::smp::current_cpu_id();
    if let Some(t) = CPUS[cpu_id as usize].lock().as_mut().unwrap().current.as_mut() {
        t.lock().vfork_wait = v;
    }
}

/// Release a CLONE_VFORK parent parked on `proc`'s child (audit C):
/// idempotently take the child's sticky done-flag, latch it, then
/// wake the matching waiter. Lock order (AGENTS §1):
/// `process.lock()` is taken and DROPPED before SCHEDULER is taken;
/// then SCHEDULER -> CPUS[k] (midpark clear) -> VFORK_WAIT_QUEUE.
/// Waiters match by Arc identity, so releasing one child never wakes
/// a parent parked on another. A mid-park parent (still `current`,
/// not yet queued) is cleared by `wake_midpark_cpus` and resumes in
/// place via the park arm's register-then-recheck — the sticky flag
/// makes that race safe either way.
pub(crate) fn release_vfork(proc: &Arc<SpinLock<Process>>) {
    let Some(done) = proc.lock().vfork_done.take() else { return; };
    done.store(1, Ordering::Release);
    let sched = SCHEDULER.lock();
    wake_midpark_cpus(|p| matches!(p, PendingBlock::VforkWait));
    let mut wq = VFORK_WAIT_QUEUE.lock();
    let mut kept: VecDeque<ThreadHandle> = VecDeque::new();
    let mut woken: Vec<ThreadHandle> = Vec::new();
    while let Some(t) = wq.pop_front() {
        // Claim-gated (see wake_pipe_waiters): only the waiter still
        // parked on THIS child's done flag may be woken/enqueued.
        let claimed = {
            let mut g = t.lock();
            let mine = g
                .vfork_wait
                .as_ref()
                .map_or(false, |w| Arc::ptr_eq(w, &done));
            let c = mine && g.pending_block.is_some();
            if c {
                g.pending_block = None;
            }
            c
        };
        if claimed {
            woken.push(t);
        } else {
            kept.push_back(t);
        }
    }
    *wq = kept;
    drop(wq);
    drop(sched);
    for t in &woken {
        crate::sched::wake_to_local(t, 4);
    }
}

/// Write `pending_block` on the thread this CPU is running, bypassing
/// `current_thread()` (which would re-lock `CPUS[k]`, invariant 5).
pub(crate) fn set_current_pending_block(pb: Option<PendingBlock>) {
    let cpu_id = crate::smp::current_cpu_id();
    if let Some(t) = CPUS[cpu_id as usize].lock().as_mut().unwrap().current.as_mut() {
        t.lock().pending_block = pb;
    }
}

/// Wake every blocked thread belonging to `pid`, from every wait queue.
///
/// Used by `sys_kill`: a signal cannot be delivered to a thread that is
/// asleep in a blocking syscall, because delivery happens on the next return
/// to user mode (invariant 8) and a parked read never gets there. Without this
/// a fatal signal to a process blocked in `read(2)` never takes effect and the
/// parent waits in `waitpid` indefinitely.
///
/// The thread is re-parked by its own syscall loop if it turns out to have
/// been woken spuriously, so this is safe for non-fatal signals too.
///
/// Lock order: SCHEDULER -> wait-queue, the established order (invariant 1).
pub(crate) fn wake_blocked_for_pid(pid: u64) {
    let mut sched = SCHEDULER.lock();

    let mut sweep = |wq: &'static SpinLock<VecDeque<ThreadHandle>>| {
        let mut q = wq.lock();
        let mut kept = VecDeque::with_capacity(q.len());
        while let Some(t) = q.pop_front() {
            let t_pid = t.lock().process.try_lock().map(|p| p.pid).unwrap_or(0);
            match t_pid {
                t_pid if t_pid == pid => {
                    // Claim-gated (see wake_pipe_waiters): only enqueue
                    // if still parked; a running thread lingering in
                    // the queue until self-removal must not re-enqueue.
                    let claimed = {
                        let mut g = t.lock();
                        let c = g.pending_block.is_some();
                        if c {
                            g.pending_block = None;
                        }
                        c
                    };
                    if claimed {
                        sched.enqueue_with_boost(t, 4);
                    }
                }
                 _ => {
                    kept.push_back(t);
                }
                _ => {
                    // process.lock() contended — keep in queue for later
                    kept.push_back(t);
                }
            }
        }
        *q = kept;
    };

    sweep(&CHILD_WAIT_QUEUE);
    sweep(&PIPE_WAIT_QUEUE);
    sweep(&FUTEX_WAIT_QUEUE);
    sweep(&INPUT_WAIT_QUEUE);
    sweep(&KEYBOARD_WAIT_QUEUE);
    sweep(&SYNCOBJ_WAIT_QUEUE);
    sweep(&VFORK_WAIT_QUEUE);
}

/// Wake every thread parked in [`PendingBlock::JobControl`].
///
/// These are threads that stopped themselves on terminal job control and are
/// asleep waiting to be foregrounded. Either half of the handshake can make
/// that happen — `SIGCONT` (which clears the stop flag) or `tcsetpgrp` (which
/// moves the group into the foreground) — so both call this.
///
/// Takes SCHEDULER then PIPE_WAIT_QUEUE, the established order (invariant 1).
/// The parked thread re-tests its condition on wake, so a spurious wake is
/// harmless.
pub(crate) fn wake_jobcontrol_waiters() {
    {
        let mut sched = SCHEDULER.lock();
        let mut q = PIPE_WAIT_QUEUE.lock();
        let mut kept = VecDeque::with_capacity(q.len());
        while let Some(t) = q.pop_front() {
            if t.lock().pending_block == Some(PendingBlock::JobControl) {
                t.lock().pending_block = None;
                sched.enqueue_with_boost(t, 4);
            } else {
                kept.push_back(t);
            }
        }
        *q = kept;
    }

    }

/// Self-remove from the wait queue for `target` after a park/wake
/// cycle (Ferrite finish_wait pattern). Broad wakes pop the queue
/// themselves; the timer wheel wakes lock-free and never touches
/// queues, so without this a wheel-woken thread leaks one queue
/// entry per park cycle (observed: 642-entry FUTEX_WAIT_QUEUE with
/// the same tid repeated). Idempotent: retain over ptr_eq.
pub(crate) fn remove_self_from_wait_queue(target: &PendingBlock) {
    let Some(cur) = current_thread() else { return };
    remove_thread_from_wait_queue(&cur, target);
}

/// Retain-out `cur` from the wait queue for `target` (park-branch
/// raced-wake path in smp.rs uses this for a specific handle).
pub(crate) fn remove_thread_from_wait_queue(cur: &ThreadHandle, target: &PendingBlock) {
    let same = |t: &ThreadHandle| alloc::sync::Arc::ptr_eq(t, cur);
    match target {
        PendingBlock::Futex { .. } | PendingBlock::Sleep { .. } => {
            FUTEX_WAIT_QUEUE.lock().retain(|t| !same(t));
        }
        PendingBlock::EpollWait { .. }
        | PendingBlock::PipeWaitDeadline { .. }
        | PendingBlock::PipeWait
        | PendingBlock::JobControl => {
            PIPE_WAIT_QUEUE.lock().retain(|t| !same(t));
        }
        PendingBlock::Syncobj { .. } | PendingBlock::VirtgpuFence { .. } => {
            SYNCOBJ_WAIT_QUEUE.lock().retain(|t| !same(t));
        }
        PendingBlock::Keyboard => {
            KEYBOARD_WAIT_QUEUE.lock().retain(|t| !same(t));
        }
        PendingBlock::ChildWait => {
            CHILD_WAIT_QUEUE.lock().retain(|t| !same(t));
        }
        PendingBlock::VforkWait => {
            VFORK_WAIT_QUEUE.lock().retain(|t| !same(t));
        }
        PendingBlock::SocketWait { id, .. } => {
            crate::arch::x86_64::syscalls::net::socket_wq_remove(*id, cur);
        }
        // Input: per-reader queues under INPUT_DEV own cleanup.
        _ => {}
    }
}

pub(crate) fn block_current_thread(target: PendingBlock) {
    let is_zombie = current_thread().map(|t| { let proc = t.lock().process.clone(); proc.lock().status == ProcessStatus::Zombie }).unwrap_or(false);
    if is_zombie {
        exit_current_thread(0);
    }
    // Check for pending signals before parking. A child may have exited
    // between sys_wait4's pending check and this call, setting SIGCHLD on
    // the parent. If we park now, the wake from exit_current_thread is lost
    // (it already swept CHILD_WAIT_QUEUE when it was empty) and the parent
    // sleeps forever. Checking here catches the race: if a signal is pending,
    // don't block—let it be delivered on return to user mode.
    {
        let t = current_thread().expect("block_current_thread: no current thread");
        let proc = t.lock().process.clone();
        let p = proc.lock();
        // VforkWait excepted: an unrelated child's SIGCHLD must not
        // release a suspended vfork parent early (Ferrite's
        // wait_uninterruptible ignores non-fatal signals; audit B2).
        // park_vfork_done's loop re-tests the sticky flag regardless.
        if !matches!(target, PendingBlock::VforkWait) && p.pending & (1u64 << 16) != 0 {
            return;
        }
    }
    // Store the blocking reason on the thread itself, not in a global, so
    // that only the CPU currently running this thread can ever see it.
    let cpu_id = crate::smp::current_cpu_id();
    let self_handle = current_thread();
    if let Some(t) = CPUS[cpu_id as usize].lock().as_mut().unwrap().current.as_mut() {
        t.lock().pending_block = Some(target);
    }
    // Ferrite wheel (time.rs): register the deadline so CPU0's tick
    // expires this wait by popping the wheel — no wait-queue scans
    // in tick context. Stale entries are harmless (expiry rechecks
    // pending_block). CPUS lock was released above (statement temp).
    if let (Some(h), Some(d)) = (self_handle, target.deadline()) {
        if d != u64::MAX {
            crate::time::register_wait_deadline(&h, d);
        }
    }
    // Park-reason histogram: span covers the int 0x81 yield below;
    // on wake the same call stack resumes here and the guard drops
    // at fn exit, so span time == blocked time per PendingBlock kind.
    let _park_span = crate::prof::span(match &target {
        PendingBlock::Keyboard => crate::prof::P::ParkKeyboard,
        PendingBlock::ChildWait => crate::prof::P::ParkChild,
        PendingBlock::PipeWait => crate::prof::P::ParkPipe,
        PendingBlock::PipeWaitDeadline { .. } => crate::prof::P::ParkPipeDeadline,
        PendingBlock::Futex { .. } => crate::prof::P::ParkFutex,
        PendingBlock::EpollWait { .. } => crate::prof::P::ParkEpoll,
        PendingBlock::SocketWait { .. } => crate::prof::P::ParkSocket,
        PendingBlock::Input { .. } => crate::prof::P::ParkInput,
        PendingBlock::JobControl => crate::prof::P::ParkJobControl,
        PendingBlock::Sleep { .. } => crate::prof::P::ParkSleep,
        PendingBlock::Syncobj { .. } => crate::prof::P::ParkSyncobj,
        PendingBlock::VirtgpuFence { .. } => crate::prof::P::ParkVirtgpuFence,
        PendingBlock::IoWait { .. } => crate::prof::P::ParkIoWait,
        PendingBlock::VforkWait => crate::prof::P::ParkVforkWait,
    });
    unsafe {
        // sti is CRITICAL: syscall entry masks IF via IA32_FMASK (0x200).
        // Without sti, keyboard interrupts can never fire and STDIN stays empty forever.
        // sti takes effect after the next instruction, so int 0x81 runs with IF=1 in saved RFLAGS.
        // After iretq, IF=1 and keyboard interrupts can fire between timer ticks.
        core::arch::asm!("sti", "int 0x81");
    }
    // When we resume here, we've been woken up and rescheduled.
    let cpu_id = crate::smp::current_cpu_id();
    if let Some(t) = CPUS[cpu_id as usize].lock().as_mut().unwrap().current.as_mut() {
        t.lock().pending_block = None;
    }
    remove_self_from_wait_queue(&target);
    let is_zombie = current_thread().map(|t| { let proc = t.lock().process.clone(); proc.lock().status == ProcessStatus::Zombie }).unwrap_or(false);
    if is_zombie {
        exit_current_thread(0);
    }
}
