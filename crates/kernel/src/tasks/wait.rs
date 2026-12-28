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
/// Waiters of the sleeping LinuxKPI mutex (`kpi_mutex_lock`), keyed by
/// the mutex address carried in `PendingBlock::KpiMutex { addr }`.
/// `wake_kpi_mutex_waiters` drains it on unlock. Taken only from the
/// smp park arm (under `SCHEDULER -> CPUS[k]`, the wait-queue position
/// of AGENTS.md §1) and from the wake helper (`SCHEDULER -> queue`).
pub static MUTEX_WAIT_QUEUE: SpinLock<VecDeque<ThreadHandle>> = SpinLock::named("MUTEX_WAIT_QUEUE", VecDeque::new());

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

/// Monotonic count of job-control wakeups (`SIGCONT`/ptrace resume/
/// `tcsetpgrp`).
///
/// A `JobControl` waiter snapshots this *before* testing its park predicate
/// and stores it on the thread (`Thread::job_seq_baseline`); the park branch
/// compares it again after enqueueing on `PIPE_WAIT_QUEUE`. If it advanced, a
/// resume ran in the predicate->park window -- `wake_parked_for_pid` only
/// walks threads already on a queue, and `JobControl` has no deadline, so
/// without this the wake would be lost forever. Bumped under `SCHEDULER`,
/// before the queue sweep, in `wake_parked_for_pid` and
/// `wake_jobcontrol_waiters`.
pub static JOB_CONTROL_SEQ: AtomicU64 = AtomicU64::new(0);

/// Ferrite-style activity generation for epoll_wait: bumped on every
/// fd-activity wake (pipe/socket/input/keyboard/timer-wheel expiry).
/// epoll_wait skips its readiness rescan when unchanged since the
/// last scan (timerfd-bearing sets excluded: their readiness is
/// clock-derived). Bumped under SCHEDULER in the wake helpers (and
/// lock-free in wake_socket_id/expire_timers).
pub static FD_ACTIVITY_GEN: AtomicU64 = AtomicU64::new(0);

/// Allocate a unique process ID from the unified task ID space (`NEXT_TID`).
/// Matches Linux where a thread-group leader has `tgid == pid == tid`.
pub fn next_pid() -> u64 {
    super::next_tid()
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
    SocketWait { id: u64, deadline: u64, events: u32 },
    // ponytail: per-open evdev stream key (OpenFile Arc ptr) + device so the
    // park re-checks the same reader the blocked read() drains — Linux-like.
    Input { reader: usize, dev: usize },
    // Terminal job control (SIGTTIN/SIGTTOU) or a ptrace stop: the thread
    // stopped itself and must sleep until `Process::stopped` is cleared.
    // Parked on PIPE_WAIT_QUEUE, which `wake_parked_for_pid` sweeps on
    // resume. `park_until_stopped_cleared` snapshots `JOB_CONTROL_SEQ`
    // before testing its predicate; the park branch compares it after
    // enqueueing, so a resume that raced the park is not lost.
    JobControl,
    // Timer-backed nanosleep: parks on FUTEX_WAIT_QUEUE; the per-tick sweep
    // in wake_expired_waiters wakes the thread when now >= deadline.
    // Unlike Futex, no futex-word re-check — always wake on expiry.
    // Interruptible by signal: sys_nanosleep checks pending on resume.
    Sleep { deadline: u64 },
    // ponytail: DRM syncobj wait. Parked on SYNCOBJ_WAIT_QUEUE; wake on
    // signal. `file_id` is the owning DRM open file
    // (`VNode::DrmDevice::file_id`, the SYNCOBJ_FILES key), populated by
    // the park site (drivers/drm/mod.rs syncobj_wait_loop), so the park
    // re-check can resolve the caller's own per-file table
    // (`syncobj::lookup_file_try`) instead of scanning every open file.
    // Handle values come from one global counter, so they never collide
    // across files and the wake path can still match by handle alone.
    // Copy: two integers plus the handle -- no Arc/String.
    Syncobj { file_id: u64, handle: u32, deadline: u64, pid: u64 },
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
    // Sleeping LinuxKPI mutex (`kpi_mutex_lock`). `addr` is the C
    // `struct mutex *` identity. Parks on MUTEX_WAIT_QUEUE with the
    // park arm's register-then-recheck on the owner word; the unlock
    // path wakes every waiter of that address. Uninterruptible (Linux
    // `mutex_lock` is), so no signal probe: the hook loops on the CAS.
    KpiMutex { addr: u64 },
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
/// Read-only, lock-free 4-level page-table walk for a user futex word.
/// Returns `Some((word, pfn))` when `uaddr` is a 4-byte-aligned user address
/// mapped present in `cr3_phys` without crossing a page boundary. Never
/// allocates and never acquires a lock; safe from the blocked-thread dump.
fn futex_word_and_pfn(cr3_phys: u64, uaddr: u64) -> Option<(u32, u64)> {
    use shared::boot::boot_info::HHDM_BASE;
    use shared::memory::flags::PageTableFlags;
    use shared::memory::page::PageTable;

    if cr3_phys == 0 || (cr3_phys & 0xfff) != 0 {
        return None;
    }
    if uaddr == 0 || uaddr >= 0x0000_8000_0000_0000 || (uaddr & 3) != 0 || (uaddr & 0xfff) > 0xffc {
        return None;
    }
    let hhdm = HHDM_BASE.0;
    let pml4i = ((uaddr >> 39) & 0x1ff) as usize;
    let pdpti = ((uaddr >> 30) & 0x1ff) as usize;
    let pdi = ((uaddr >> 21) & 0x1ff) as usize;
    let pti = ((uaddr >> 12) & 0x1ff) as usize;

    // SAFETY: `cr3_phys` is a non-zero, 4 KiB-aligned PML4 physical address
    // snapshotted from a live `Process` via `try_lock`, mapped read-only
    // through HHDM for the lifetime of the kernel. Each intermediate entry
    // is checked `is_present()` and 4 KiB-aligned before dereferencing.
    let phys = unsafe {
        let pml4 = &*((cr3_phys + hhdm) as *const PageTable);
        let pml4e = *pml4.entry(pml4i);
        if !pml4e.is_present() {
            return None;
        }
        let pdpt_pa = pml4e.address().as_u64();
        if pdpt_pa == 0 || (pdpt_pa & 0xfff) != 0 {
            return None;
        }
        let pdpt = &*((pdpt_pa + hhdm) as *const PageTable);
        let pdpte = *pdpt.entry(pdpti);
        if !pdpte.is_present() {
            return None;
        }
        if pdpte.flags().contains(PageTableFlags::HUGE_PAGE) {
            (pdpte.address().as_u64() & !0x3fff_ffff) + (uaddr & 0x3fff_ffff)
        } else {
            let pd_pa = pdpte.address().as_u64();
            if pd_pa == 0 || (pd_pa & 0xfff) != 0 {
                return None;
            }
            let pd = &*((pd_pa + hhdm) as *const PageTable);
            let pde = *pd.entry(pdi);
            if !pde.is_present() {
                return None;
            }
            if pde.flags().contains(PageTableFlags::HUGE_PAGE) {
                (pde.address().as_u64() & !0x1f_ffff) + (uaddr & 0x1f_ffff)
            } else {
                let pt_pa = pde.address().as_u64();
                if pt_pa == 0 || (pt_pa & 0xfff) != 0 {
                    return None;
                }
                let pt = &*((pt_pa + hhdm) as *const PageTable);
                let pte = *pt.entry(pti);
                if !pte.is_present() {
                    return None;
                }
                pte.address().as_u64() + (uaddr & 0xfff)
            }
        }
    };
    let pfn = phys >> 12;
    // SAFETY: `phys` was resolved from a present leaf PTE in the waiter's
    // address space; `uaddr` is 4-byte aligned and does not cross a page
    // boundary, so `(phys + hhdm) as *const u32` is aligned and readable.
    let word = unsafe { ((phys + hhdm) as *const u32).read_volatile() };
    Some((word, pfn))
}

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
            Some(crate::tasks::PendingBlock::ChildWait) => {
                // TEMP-DIAG (GOAL-2): name the children this wait4 is
                // actually waiting on (pid + status), so a ChildWait
                // hang chains to the child's own dump line in this
                // same snapshot. try_lock only (tick/idle contexts);
                // child locks taken alone, never nested (AGENTS §1).
                let kids = g
                    .process
                    .try_lock()
                    .map(|p| {
                        let mut s = alloc::string::String::from("ChildWait{kids=[");
                        for c in &p.children {
                            match c.try_lock() {
                                Some(cg) => {
                                    s.push_str(&alloc::format!("{}:{:?},", cg.pid, cg.status));
                                }
                                None => s.push_str("?,"),
                            }
                        }
                        s.push(']');
                        s.push_str(&alloc::format!(" pending={:#x}", p.pending));
                        s
                    })
                    .unwrap_or_else(|| "ChildWait".to_string());
                kids
            }
            Some(crate::tasks::PendingBlock::VforkWait) => "VforkWait".to_string(),
            Some(crate::tasks::PendingBlock::Sleep { deadline }) => {
                alloc::format!("Sleep{{deadline={deadline}}}")
            }
            // TEMP-DIAG (GOAL-2): full futex key + live word/PFN via
            // try_lock + read-only page-table walk (no blocking, no alloc).
            Some(crate::tasks::PendingBlock::Futex { uaddr, expected, deadline, pid, private, bitset }) => {
                let cr3_phys = g.process.try_lock().map(|p| p.cr3.0).unwrap_or(0);
                match futex_word_and_pfn(cr3_phys, *uaddr) {
                    Some((word, pfn)) => alloc::format!(
                        "Futex{{uaddr={uaddr:#x},exp={expected},dl={deadline},pid={pid},priv={private},bs={bitset:#x},word={word:#x},pfn={pfn:#x}}}"
                    ),
                    None => alloc::format!(
                        "Futex{{uaddr={uaddr:#x},exp={expected},dl={deadline},pid={pid},priv={private},bs={bitset:#x},word=?,pfn=?}}"
                    ),
                }
            }
            Some(crate::tasks::PendingBlock::EpollWait { deadline }) => {
                alloc::format!("EpollWait{{dl={deadline}}}")
            }
            Some(crate::tasks::PendingBlock::PipeWaitDeadline { deadline }) => {
                alloc::format!("PipeWaitDeadline{{dl={deadline}}}")
            }
            Some(crate::tasks::PendingBlock::SocketWait { id, deadline, events }) => {
                alloc::format!("SocketWait{{id={id:#x},ev={events:#x},dl={deadline}}}")
            }
            Some(crate::tasks::PendingBlock::Syncobj { handle, .. }) => {
                alloc::format!("Syncobj{{handle={handle}}}")
            }
            Some(crate::tasks::PendingBlock::VirtgpuFence { fence_id, .. }) => {
                alloc::format!("VirtgpuFence{{id={fence_id}}}")
            }
            Some(crate::tasks::PendingBlock::IoWait { ring_id }) => {
                alloc::format!("IoWait{{ring={ring_id}}}")
            }
            Some(crate::tasks::PendingBlock::KpiMutex { addr }) => {
                alloc::format!("KpiMutex{{addr={addr:#x}}}")
            }
            // No catch-all `Some(_)`: every variant is listed, so a new
            // `PendingBlock` becomes a *compile error* here rather than
            // silently printing "other". That is the point of this dump —
            // it exists because states were undiagnosable, and a block
            // reason that silently degrades to "other" is the failure mode
            // it was written to prevent.
        };
        // Copy the remaining fields out, drop the Thread guard, and
        // only then print: holding the Thread lock across the serial
        // dprintln inverts against the tick pick path (RQS -> Thread
        // lock in sched_rq pick) -- SPIN DEADLOCK (v170 chromium).
        let tid = g.id;
        let last_syscall = g.last_syscall_nr;
        let state = g.sched_state.load(core::sync::atomic::Ordering::Relaxed);
        #[cfg(feature = "diag")]
        let user_rip: Option<u64> =
            if crate::tasks::saved_frame_ptr_ok(g.stack_ptr, g.kernel_stack_top) {
                // SAFETY: `saved_frame_ptr_ok` verifies `g.stack_ptr` is
                // non-zero, 16-byte aligned, and covers a full `CpuContext`
                // inside this thread's live kernel stack while `g` is held.
                Some(unsafe { crate::tasks::context_from_stack(g.stack_ptr).rip })
            } else {
                None
            };
        drop(g);
        #[cfg(feature = "diag")]
        let (sm_addr, sm_holder) = crate::sync::spinlock::sleep_wait_of(tid);
        #[cfg(feature = "diag")]
        let (fx_addr, fx_exp) = crate::tasks::futex_park_of(tid).unwrap_or((0, 0));
        #[cfg(feature = "diag")]
        let sl_line = crate::tasks::wait::sleep_park_of(tid).unwrap_or(0);
        #[cfg(feature = "diag")]
        match user_rip {
            Some(rip) => crate::dprintln!(
                "  [{:<8}] {:<14} tid={} pid={} exe={} last_syscall={} block={} state={:#x} user_rip={:#x} sm={:#x}/{} fx={:#x} exp={} sl={}",
                class, queue, tid, pid, exe, last_syscall, blk, state, rip, sm_addr, sm_holder, fx_addr, fx_exp, sl_line
            ),
            None => crate::dprintln!(
                "  [{:<8}] {:<14} tid={} pid={} exe={} last_syscall={} block={} state={:#x} user_rip=??",
                class, queue, tid, pid, exe, last_syscall, blk, state
            ),
        }
        #[cfg(not(feature = "diag"))]
        crate::dprintln!(
            "  [{:<8}] {:<14} tid={} pid={} exe={} last_syscall={} block={} state={:#x}",
            class,
            queue,
            tid,
            pid,
            exe,
            last_syscall,
            blk,
            state
        );
    }

    crate::dprintln!("[threads] dump: {}", reason);

    // TEMP-DIAG: per-CPU RQ contents + GS fault counters.
    // Scoped snapshot (AGENTS.md 16.12): the print loop must NOT run
    // under the RQS scrutinee guard -- dprintln takes the serial lock
    // and snapshot_handles allocates, inverting against the tick
    // path's SCHEDULER -> RQS acquire (SPIN DEADLOCK, v162 chromium).
    {
        for cpu in 0..crate::smp::MAX_CPUS {
            let snap: Option<(alloc::vec::Vec<ThreadHandle>, u64)> =
                match crate::sched::RQS[cpu].try_lock() {
                    Some(rq) => Some((rq.snapshot_handles(), rq.min_vruntime)),
                    None => None,
                };
            match snap {
                Some((handles, min_vruntime)) => {
                    crate::dprintln!("[threads] RQ{} len={} min_vruntime={}", cpu, handles.len(), min_vruntime);
                    for t in &handles {
                        line(t, "RUNNABLE", &alloc::format!("rq{cpu}"));
                    }
                }
                None => {
                    crate::dprintln!("[threads] RQ{}: <busy>", cpu);
                }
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
    dump_q!(MUTEX_WAIT_QUEUE, "MUTEX_WAIT_QUEUE");
    // Per-socket wait queues (SocketWait): not part of the global wait
    // queues above, so parked pollers would otherwise be invisible in a
    // hang dump (e.g. a process parked in poll/epoll on a socket).
    for (id, e) in crate::syscalls::net::socket_wq_snapshot() {
        let v: Vec<ThreadHandle> = match e.q.try_lock() {
            Some(g) => g.iter().cloned().collect(),
            None => alloc::vec::Vec::new(),
        };
        if !v.is_empty() {
            let ready = crate::syscalls::net::sock_entry_events(&e);
            crate::dprintln!("[threads] blocked in SOCK_WQS id={:#x} ready={:#x}: {}", id, ready, v.len());
            for t in &v {
                line(t, "BLOCKED", "SOCK_WQS");
            }
        }
    }
    // TEMP-DIAG: fd tables for Chromium-related pids (hang attribution:
    // which pipe/socket each blocked process holds and what its peer
    // ring state is). try_lock only, all locks released before print.
    {
        use alloc::format;
        let procs: Vec<_> = match crate::tasks::PROCESS_TABLE.try_lock() {
            Some(t) => t
                .values()
                .filter(|p| {
                    let g = p.try_lock();
                    let np = crate::syscalls::TRACE_NET_PID.load(core::sync::atomic::Ordering::Relaxed);
                    matches!(g.as_ref().map(|g| g.pid), Some(4) | Some(7) | Some(8) | Some(11) | Some(12) | Some(13) | Some(15) | Some(17) | Some(19) | Some(22))
                        || (np != 0 && g.as_ref().map_or(false, |g| g.pid == np))
                })
                .cloned()
                .collect(),
            None => alloc::vec::Vec::new(),
        };
        for p in procs {
            let Some(g) = p.try_lock() else { continue };
            let pid = g.pid;
            let mut out: Vec<String> = Vec::new();
            for (i, slot) in g.files.lock().fd_table.iter().enumerate() {
                let Some(of) = slot else { continue };
                let d = match of.try_lock() {
                    None => "<busy>".to_string(),
                    Some(ofg) => match &ofg.vnode {
                        crate::fs::vfs::VNode::UnixSocket(sock) => match sock.try_lock() {
                            None => "unix <busy>".to_string(),
                            Some(s) => match &s.kind {
                                crate::syscalls::net::SockKind::Connected(st, end) => {
                                    let r = st.bufs[*end].try_lock().map(|b| (b.count, b.msgs.len())).unwrap_or((999, 999));
                                    let w = st.bufs[*end ^ 1].try_lock().map(|b| (b.count, b.msgs.len())).unwrap_or((999, 999));
                                    format!(
                                        "unix-conn st={:#x} end={} r(cnt,msgs)={:?} w={:?} peer_open={} shut={}/{}",
                                        alloc::sync::Arc::as_ptr(st) as usize,
                                        end,
                                        r,
                                        w,
                                        st.opened[*end ^ 1].load(core::sync::atomic::Ordering::Relaxed),
                                        st.shutdown[0].load(core::sync::atomic::Ordering::Relaxed),
                                        st.shutdown[1].load(core::sync::atomic::Ordering::Relaxed),
                                    )
                                }
                                crate::syscalls::net::SockKind::Listening { backlog, pending, .. } => {
                                    format!("unix-listen backlog={} pending={}", backlog, pending.len())
                                }
                                crate::syscalls::net::SockKind::Unbound => "unix-unbound".to_string(),
                            },
                        },
                        crate::fs::vfs::VNode::Pipe { shared, end, .. } => match shared.try_lock() {
                            None => "pipe <busy>".to_string(),
                            Some(b) => format!(
                                "pipe end={:?} buf={}/{} rtok={} wtok={}",
                                end,
                                b.buffer.len(),
                                b.capacity,
                                alloc::sync::Arc::strong_count(&b.read_token),
                                alloc::sync::Arc::strong_count(&b.write_token),
                            ),
                        },
                        crate::fs::vfs::VNode::EventFd(e) => match e.try_lock() {
                            Some(s) => format!("eventfd counter={}", s.counter),
                            None => "eventfd <busy>".to_string(),
                        },
                        crate::fs::vfs::VNode::Epoll(ep) => match ep.try_lock() {
                            Some(e) => alloc::format!("epoll({:?})", e.interest.keys().collect::<alloc::vec::Vec<_>>()),
                            None => "epoll <busy>".to_string(),
                        },
                        crate::fs::vfs::VNode::TtyDevice { .. } => "tty".to_string(),
                        crate::fs::vfs::VNode::PtySlave(_) => "pty-slave".to_string(),
                        crate::fs::vfs::VNode::PtyMaster(_) => "pty-master".to_string(),
                        _ => "other".to_string(),
                    },
                };
                out.push(alloc::format!("fd{}={}", i, d));
            }
            drop(g);
            if !out.is_empty() {
                crate::dprintln!("[fds] pid={} {}", pid, out.join(" | "));
            }
        }
    }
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
///   proc.rs:775,989 park after the run-queue push temp drops),
///   Futex (syscalls/misc.rs:301 `sys_futex` holds no guard into the
///   park; seccomp USER_NOTIF `drop(p)` syscalls/mod.rs:693 before
///   :701), Syncobj (drivers/drm/mod.rs:4433-4440 readiness closure,
///   :4469 per-file lookup — the object guards live only inside those
///   scoped blocks),
///   VirtgpuFence (drivers/drm/virtgpu.rs:1802 "Park (without the GPU
///   lock)", park at :1843), SocketWait (fsio/poll.rs:417 — its only
///   park site; the signal-check guard is scoped out at :384-392),
///   KpiMutex (linuxkpi/hooks.rs `kpi_mutex_lock` parks after releasing
///   every guard; the owner word is the only state it holds).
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
            | PendingBlock::SocketWait { .. }
            | PendingBlock::KpiMutex { .. },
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
/// the run queue but not the wait queues (see the call in `exit_current_thread`).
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
///   full retain-removal (wait queues + own socket queue; RQ erase in
///   phase 3), `mark_dead`, `purge_killed` (straggler hardening), and
///   `purge_done` when not current. Already-ST_DEAD handles confirm
///   the same way (idempotent).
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
        // (P3: the SCHEDULER-heap retain is deleted -- the heap was
        // always empty. RQ erase for confirmed-Dead handles is phase 3
        // below (RQS[cpu].lock().remove(h)); ids without handles keep
        // the old behavior, which was also a no-op on the heap.)
        PIPE_WAIT_QUEUE.lock().retain(|t| !retain_ids.contains(&t.lock().id));
        INPUT_WAIT_QUEUE.lock().retain(|t| !retain_ids.contains(&t.lock().id));
        KEYBOARD_WAIT_QUEUE.lock().retain(|t| !retain_ids.contains(&t.lock().id));
        CHILD_WAIT_QUEUE.lock().retain(|t| !retain_ids.contains(&t.lock().id));
        VFORK_WAIT_QUEUE.lock().retain(|t| !retain_ids.contains(&t.lock().id));
        FUTEX_WAIT_QUEUE.lock().retain(|t| !retain_ids.contains(&t.lock().id));
        SYNCOBJ_WAIT_QUEUE.lock().retain(|t| !retain_ids.contains(&t.lock().id));
        MUTEX_WAIT_QUEUE.lock().retain(|t| !retain_ids.contains(&t.lock().id));
        // Registry entries of Dead-erased threads never reach their resume
        // path; drop them together with their queue entries.
        for id in &retain_ids {
            pi_requeue_unregister(*id);
            waitv_unregister(*id);
        }
        // SocketWait parks on its own per-socket queue, which the
        // retains above never covered (a Dead-erased waiter lingered
        // there until a drain discarded it — harmless only because
        // pending_block stayed Some and the enqueue CAS refused DEAD).
        for (h, pb) in &dead_candidates {
            if let Some(PendingBlock::SocketWait { id: sid, .. }) = pb {
                crate::syscalls::net::socket_wq_remove(*sid, h);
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
            // F2: a Dead-erased thread never runs the exit funnel, so
            // any mm READ in its reader-table entry (total count) must
            // be released here or every later writer on that mm
            // wedges. The thread lock is dropped before the mm lock
            // is taken (mm_lock is the outermost mm lock; brief
            // state-lock-only hold inside release_reads).
            let mm_arc = h.lock().mm_lock.clone();
            mm_arc.release_read_hold_of_handle(h);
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
/// re-adds it while it is still `current`, it is double-owned (the hazard the
/// deleted INV3[park] checker used to catch).
///
/// So, mirroring `wake_futex_waiters`/`wake_syncoff_waiters`, clear
/// `pending_block` on any mid-park `current` thread (no enqueue — the park
/// branch's register-then-recheck resumes it). `matches` gets the thread id
/// and pending variant and selects the target threads; it must not clear
/// unrelated mid-park threads.
///
/// Returns the number of CPUS-slot threads cleared.
pub(crate) fn wake_midpark_cpus(matches: impl Fn(u64, &PendingBlock) -> bool) -> usize {
    let mut cleared = 0;
    for cpu_id in 0..crate::smp::MAX_CPUS {
        let mut cpu = crate::smp::CPUS[cpu_id].lock();
        if let Some(cpu_data) = cpu.as_mut() {
            if let Some(t) = cpu_data.current.as_mut() {
                // try_lock ONLY: the current thread may be the CALLER
                // itself (an IRQ-driven wake interrupting a thread that
                // holds its own Thread lock across a park, or a syscall
                // path that already locked it), and a blocking lock there
                // is a same-CPU reentry panic (AGENTS §1: wake/park
                // probes use try_lock, never a blocking lock). A miss is
                // safe: clearing pending_block is an optimization -- the
                // park branch's register-then-recheck resumes the thread
                // on the changed wake sequence anyway.
                if let Some(mut g) = t.try_lock() {
                    let hit = match g.pending_block.as_ref() {
                        Some(p) => matches(g.id, p),
                        None => false,
                    };
                    if hit {
                        g.pending_block = None;
                        cleared += 1;
                    }
                }
            }
        }
    }
    cleared
}

/// Pid-filtered [`wake_midpark_cpus`]: clear `pending_block` on a thread of
/// process `pid` that is still installed as a CPU's `current` -- it has set
/// its park reason but the yield handler has not pushed it onto a wait queue
/// yet, so the queue sweeps in `wake_parked_for_pid` cannot find it. Without
/// this the wake is lost for a thread in that push window.
///
/// Only the park variants this path must rescue are matched: `ChildWait` (a
/// tracer's wait4 on a stopped child) and `JobControl` (a stopped tracee).
/// Lock order: CPUS[k] -> Thread (try) -> process (try), every probe
/// non-blocking (the caller may itself be the probed thread; AGENTS §1). A
/// miss is safe: the park branch's register-then-recheck resumes the thread
/// on the changed wake sequence.
pub(crate) fn wake_midpark_cpus_for_pid(pid: u64) -> usize {
    let mut cleared = 0;
    for cpu_id in 0..crate::smp::MAX_CPUS {
        let mut cpu = crate::smp::CPUS[cpu_id].lock();
        if let Some(cpu_data) = cpu.as_mut() {
            if let Some(t) = cpu_data.current.as_mut() {
                if let Some(mut g) = t.try_lock() {
                    let hit = matches!(
                        g.pending_block,
                        Some(PendingBlock::ChildWait | PendingBlock::JobControl)
                    ) && g
                        .process
                        .try_lock()
                        .map(|p| p.pid == pid)
                        .unwrap_or(false);
                    if hit {
                        g.pending_block = None;
                        cleared += 1;
                    }
                }
            }
        }
    }
    cleared
}

pub(crate) fn wake_pipe_waiters() {
    let _sched = SCHEDULER.lock();
    // Woken handles are placed on the waker's local RQ after the drain
    // (SCHEDULER still serializes the seq bump + park re-check window).
    // Advance the sequence *before* draining the queue. A waiter that has
    // checked its buffer but has not yet parked will see the change in the
    // park branch and re-check instead of sleeping through this wake. Wakers
    // and the park branch both hold SCHEDULER, so this compare is exact.
    let seq = PIPE_WAKE_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
    FD_ACTIVITY_GEN.fetch_add(1, Ordering::Relaxed);
    // Clear a still-`current` mid-park pipe waiter (skip enqueue; its park
    // re-check sees seq changed and resumes). Avoids double-ownership.
    wake_midpark_cpus(|_, p| matches!(p, PendingBlock::PipeWait | PendingBlock::EpollWait { .. } | PendingBlock::PipeWaitDeadline { .. }));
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
        } else {
            // Stale entry for a thread that already resumed. Dropping it
            // inline would free the EXECUTING kernel stack if that thread
            // is us (the guarded-stack arena panicked on exactly this:
            // notify_child_exit -> wake_pipe_waiters -> Thread::drop).
            // Defer the drop to the post-switch drain, off the victim stack.
            crate::smp::stash_dead(t);
        }
    }
    drop(wq);
    drop(_sched);
    for t in &woken {
        crate::sched::wake_to_local(t, 4);
    }
}

/// Wake kernel threads parked on `ring_id`'s IO_WAIT_QUEUE entries.
/// Same sequence discipline as `wake_pipe_waiters`: advance the seq
/// under SCHEDULER first, clear mid-park currents, then drain matching
/// waiters onto the run queue with the new baseline.
pub(crate) fn wake_io_waiters(ring_id: u64) {
    let _sched = SCHEDULER.lock();
    let seq = IO_WAKE_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
    wake_midpark_cpus(|_, p| matches!(p, PendingBlock::IoWait { ring_id: r } if *r == ring_id));
    let mut wq = IO_WAIT_QUEUE.lock();
    let mut kept: VecDeque<ThreadHandle> = VecDeque::new();
    while let Some(t) = wq.pop_front() {
        if matches!(t.lock().pending_block, Some(PendingBlock::IoWait { ring_id: r }) if r == ring_id) {
            t.lock().pending_block = None;
            t.lock().pipe_seq_baseline = seq;
            crate::sched::wake_to_local(&t, 4);
        } else {
            kept.push_back(t);
        }
    }
    *wq = kept;
}

/// RAII publication of a device-completion waiter's tid for the INTx
/// handler's targeted wake (`wake_parked_sleep`).
///
/// A driver that parks on a bounded `Sleep` slice while holding its
/// device lock publishes its tid here so the device's INTx handler can
/// turn a 2-tick slice latency into an immediate wake. This is the
/// bounded counterpart of `PendingBlock::IoWait`: IoWait has no deadline
/// arm (`PendingBlock::deadline` is None), so a lost INTx wake strands
/// its waiter forever; a Sleep park always expires on the timer wheel.
/// The handler's wake is therefore a latency optimization only --
/// liveness stays with the deadline.
///
/// Tids are monotonic (`tasks::next_tid`), never reused, so a stale
/// published tid can only fail to match, never match another thread.
pub struct WaiterSlotGuard {
    slot: &'static core::sync::atomic::AtomicU64,
}

impl WaiterSlotGuard {
    /// Publish the current thread's tid in `slot` for the guard's
    /// lifetime (cleared on drop, including early returns).
    pub fn publish(slot: &'static core::sync::atomic::AtomicU64) -> Self {
        let tid = current_thread().map(|t| t.lock().id).unwrap_or(0);
        slot.store(tid, Ordering::Relaxed);
        Self { slot }
    }
}

impl Drop for WaiterSlotGuard {
    fn drop(&mut self) {
        self.slot.store(0, Ordering::Relaxed);
    }
}

/// Deferred device-completion wake slots: INTx handlers must not take
/// `SCHEDULER` (AGENTS.md §1 COM1 deferred-wake discipline), so a
/// handler only deposits the parked waiter's tid here, lock-free, and
/// the idle service (`wake_expired_waiters`, process context, no locks
/// held) performs the real targeted wake.
///
/// Written only by IRQ context via `request_deferred_wake`, drained
/// only by the idle service. A full slot set drops the request: the
/// waiter's `Sleep` slice deadline still bounds its wait, so a dropped
/// request costs latency, never liveness.
static DRIVER_WAKE_PENDING: [AtomicU64; 4] = [
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];

/// Request an IRQ-side deferred wake of the thread parked in a bounded
/// `Sleep` slice (see `WaiterSlotGuard`). Lock-free and IRQ-safe: claims
/// the first empty slot, or drops the request when all are full. Serviced
/// by `wake_expired_waiters` in the idle loop.
pub fn request_deferred_wake(tid: u64) {
    if tid == 0 {
        return;
    }
    for slot in &DRIVER_WAKE_PENDING {
        if slot
            .compare_exchange(0, tid, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            return;
        }
    }
}

/// Drain the deferred device wakes into real targeted wakes. Called from
/// the idle service only (process context, no locks held).
fn service_deferred_wakes() -> usize {
    let mut woken = 0;
    for slot in &DRIVER_WAKE_PENDING {
        let tid = slot.swap(0, Ordering::AcqRel);
        if tid != 0 {
            woken += wake_parked_sleep(tid);
        }
    }
    woken
}

/// Wake thread `tid` if it is parked on a bounded `Sleep` slice: still
/// mid-park in its CPU's current slot, or queued on `FUTEX_WAIT_QUEUE`.
///
/// Called from the idle service (`service_deferred_wakes`) with the tid
/// published by `WaiterSlotGuard` and deferred out of the INTx handler.
/// Races with the park are benign in both
/// directions: if the waiter has not parked yet, the wake finds nothing
/// and the waiter's own pre-park condition re-check (or the slice
/// deadline) covers the window; if it is already running, the
/// pending-`Some->None` claim in the queue drain skips it. A spurious
/// wake just re-checks and re-parks.
///
/// Lock order: SCHEDULER -> CPUS[k] -> FUTEX_WAIT_QUEUE -> Thread, the
/// established order (invariant 1); same shape as `wake_io_waiters` but
/// run from the idle service with no locks held, never from IRQ context.
pub(crate) fn wake_parked_sleep(tid: u64) -> usize {
    if tid == 0 {
        return 0;
    }
    let _sched = SCHEDULER.lock();
    wake_midpark_cpus(|t, p| t == tid && matches!(p, PendingBlock::Sleep { .. }));
    let mut woken: Vec<ThreadHandle> = Vec::new();
    {
        let mut wq = FUTEX_WAIT_QUEUE.lock();
        let mut kept = VecDeque::with_capacity(wq.len());
        while let Some(t) = wq.pop_front() {
            let claimed = {
                let mut g = t.lock();
                // Claim-gated (see wake_pipe_waiters): only the waker
                // that transitions pending_block Some->None enqueues.
                let hit = g.id == tid
                    && matches!(g.pending_block, Some(PendingBlock::Sleep { .. }));
                if hit {
                    g.pending_block = None;
                }
                hit
            };
            if claimed {
                woken.push(t);
            } else {
                kept.push_back(t);
            }
        }
        *wq = kept;
    }
    drop(_sched);
    for t in &woken {
        crate::sched::wake_to_local(t, 4);
    }
    woken.len()
}

/// Wake every thread parked on the sleeping LinuxKPI mutex at `addr`.
/// Called by `kpi_mutex_unlock` after it releases the owner word.
///
/// Same shape as the other targeted wakes: take `SCHEDULER`, clear
/// still-`current` mid-park threads on the CPUS slots (their park arm's
/// register-then-recheck observes the released owner and resumes), then
/// drain MUTEX_WAIT_QUEUE entries whose pending variant names `addr`.
/// Only the waker that transitions `pending_block` Some->None enqueues
/// (claim-gated), so a waiter already woken never double-dispatches.
/// Lock order: SCHEDULER -> CPUS[k] -> MUTEX_WAIT_QUEUE (AGENTS.md §1).
pub(crate) fn wake_kpi_mutex_waiters(addr: u64) {
    let _sched = SCHEDULER.lock();
    wake_midpark_cpus(|_, p| matches!(p, PendingBlock::KpiMutex { addr: a } if *a == addr));
    let mut wq = MUTEX_WAIT_QUEUE.lock();
    let mut kept = VecDeque::with_capacity(wq.len());
    let mut woken: Vec<ThreadHandle> = Vec::new();
    while let Some(t) = wq.pop_front() {
        let claimed = {
            let mut g = t.lock();
            let mine = matches!(g.pending_block, Some(PendingBlock::KpiMutex { addr: a }) if a == addr);
            if mine {
                g.pending_block = None;
            }
            mine
        };
        if claimed {
            woken.push(t);
        } else {
            kept.push_back(t);
        }
    }
    *wq = kept;
    drop(wq);
    drop(_sched);
    for t in &woken {
        crate::sched::wake_to_local(t, 4);
    }
}

pub(crate) fn wake_input_waiters() {
    FD_ACTIVITY_GEN.fetch_add(1, Ordering::Relaxed);
    let _sched = SCHEDULER.lock();
    // Mid-park Input waiter on a CPUS slot: clear pending_block (its park
    // re-check sees the pushed event and resumes). No enqueue -> no double-owner.
    wake_midpark_cpus(|_, p| matches!(p, PendingBlock::Input { .. }));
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
    drop(_sched);
    for t in &woken {
        crate::sched::wake_to_local(t, 4);
    }
}

pub(crate) fn wake_keyboard_waiters() {
    FD_ACTIVITY_GEN.fetch_add(1, Ordering::Relaxed);
    let _sched = SCHEDULER.lock();
    // Mid-park Keyboard waiter on a CPUS slot: clear pending_block (its park
    // re-check sees the keystroke and resumes). No enqueue -> no double-owner.
    wake_midpark_cpus(|_, p| matches!(p, PendingBlock::Keyboard));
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
    drop(_sched);
    for t in &woken {
        crate::sched::wake_to_local(t, 4);
    }
}

/// Does a futex wake on `uaddr` with `wake_bitset` match the parked waiter
/// `pb`?
///
/// Ordinary waiters match the same word with an intersecting bitset. An
/// internal-marker waiter (`bitset == 0`; no user waiter can produce that:
/// `WAIT_BITSET` rejects a zero bitset and every other op forces
/// `MATCH_ANY`) is one of:
/// - a `futex_waitv` waiter, registered in `WAITV_SETS`: it matches when
///   `uaddr` is any of its words (recording which one woke it, so the
///   syscall can return that index like Linux `futex_unqueue_multiple`);
/// - a PI-requeued `WAIT_REQUEUE_PI` waiter, parked on the PI futex's waiter
///   chain: only `wake_pi_requeue_waiter`'s handoff may wake it, never a
///   plain wake (Linux keeps rtmutex waiters off the hash-bucket list).
fn futex_wake_match(
    tid: u64,
    pb: Option<&PendingBlock>,
    uaddr: u64,
    wake_bitset: u32,
    pid_matches: &impl Fn(u64) -> bool,
) -> bool {
    match pb {
        Some(PendingBlock::Futex { uaddr: a, pid, bitset, .. }) => {
            if *a == uaddr && pid_matches(*pid) && *bitset & wake_bitset != 0 {
                return true;
            }
            if *bitset == 0 {
                return waitv_wake_match(tid, uaddr, pid_matches);
            }
            false
        }
        _ => false,
    }
}

pub(crate) fn wake_futex_waiters(uaddr: u64, max_wake: usize, caller_pid: u64, private: bool) -> usize {
    // Every non-BITSET wake (plain WAKE, WAKE_OP, robust/ctid walks)
    // is MATCH_ANY in Linux (do_futex forces val3=FUTEX_BITSET_MATCH_ANY).
    wake_futex_waiters_bitset(uaddr, max_wake, caller_pid, private, u32::MAX)
}

pub(crate) fn wake_futex_waiters_bitset(uaddr: u64, max_wake: usize, caller_pid: u64, private: bool, wake_bitset: u32) -> usize {
    let _sched = SCHEDULER.lock();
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
                let mut g = t.lock();
                let hit = futex_wake_match(g.id, g.pending_block.as_ref(), uaddr, wake_bitset, &pid_matches);
                if hit {
                    g.pending_block = None;
                    woken += 1;
                }
            }
        }
    }

    let mut wq = FUTEX_WAIT_QUEUE.lock();
    let mut kept = VecDeque::with_capacity(wq.len());
    while let Some(t) = wq.pop_front() {
        let hit = if woken < max_wake {
            let g = t.lock();
            futex_wake_match(g.id, g.pending_block.as_ref(), uaddr, wake_bitset, &pid_matches)
        } else {
            false
        };
        if hit {
            t.lock().pending_block = None;
            crate::sched::wake_to_local(&t, 4);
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
    let _sched = SCHEDULER.lock();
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
            crate::sched::wake_to_local(&t, 4);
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
#[allow(dead_code)]
pub(crate) fn wake_virtgpu_fence_waiters_up_to(max_id: u64) -> usize {
    let _sched = SCHEDULER.lock();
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
            crate::sched::wake_to_local(&t, 4);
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
    let _sched = SCHEDULER.lock();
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
            crate::sched::wake_to_local(&t, 4);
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
    let _sched = SCHEDULER.lock();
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
                let mut g = t.lock();
                if let Some(PendingBlock::Futex { uaddr: a, pid, bitset, .. }) = g.pending_block {
                    if a == uaddr1 && pid_matches(pid) {
                        if bitset == 0 {
                            // Internal-marker waiter (futex_waitv or PI
                            // requeued): never move its word -- a multi-wait
                            // still waits on its other words, and a requeued
                            // PI waiter sits on uaddr2's chain. Wake it in
                            // place; both loops re-check and re-park.
                            waitv_mark_woken(g.id, uaddr1);
                            g.pending_block = None;
                            woken += 1;
                        } else if woken < max_wake {
                            g.pending_block = None;
                            woken += 1;
                        } else if requeued < max_requeue {
                            // Clear pending_block so it returns to userspace and locks uaddr2 directly
                            g.pending_block = None;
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
        let (is_match, special) = match t.lock().pending_block {
            Some(PendingBlock::Futex { uaddr, pid, bitset, .. }) => {
                (uaddr == uaddr1 && pid_matches(pid), bitset == 0)
            }
            _ => (false, false),
        };
        if is_match {
            if special {
                waitv_mark_woken(t.lock().id, uaddr1);
                t.lock().pending_block = None;
                crate::sched::wake_to_local(&t, 4);
                woken += 1;
            } else if woken < max_wake {
                t.lock().pending_block = None;
                crate::sched::wake_to_local(&t, 4);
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

// ---------------------------------------------------------------------------
// Multi-word waits (futex_waitv) and PI requeue (WAIT_REQUEUE_PI /
// CMP_REQUEUE_PI) bookkeeping.
// ---------------------------------------------------------------------------
//
// Both features park as ordinary `PendingBlock::Futex` entries: the enum is
// matched exhaustively outside this file (smp.rs park arms, seccomp USER_NOTIF
// park), so no new variant may be added here. The extra state lives in two
// tid-keyed leaf registries instead, and either waiter parks with
// `bitset = 0` -- a marker no user waiter can produce (Linux rejects a zero
// bitset for WAIT_BITSET and forces MATCH_ANY for every other op) -- so
// ordinary wakes skip it and only the matching code above/below interprets it.
//
// Lock order: WAITV_SETS and PI_REQUEUE are LEAF locks. The wake/requeue
// paths take them under `SCHEDULER -> FUTEX_WAIT_QUEUE` (and a Thread lock),
// the waiting thread takes them holding nothing, and nothing else is ever
// acquired while one is held.

/// Longest single park while waiting on a PI chain, in ticks (~1 ms each).
/// The waiter re-evaluates the PI word and its owner after each chunk, so an
/// owner that died without a robust-list cleanup cannot park it forever.
/// Shared with the PI futex code in syscalls/misc.rs.
pub(crate) const PI_WAIT_CHUNK_TICKS: u64 = 1_000;

/// One `futex_waitv` waiter: every word it waits on, and which word a wake
/// matched. `woken` is the only durable record of the wake -- pending_block is
/// cleared by every wake before the waiter runs again -- and Linux returns
/// exactly that index (`futex_unqueue_multiple`).
struct WaitvSet {
    tid: u64,
    pid: u64,
    uaddrs: Vec<u64>,
    woken: u64,
}

static WAITV_SETS: SpinLock<Vec<WaitvSet>> = SpinLock::named("WAITV_SETS", Vec::new());

/// Register (or replace) the calling thread's multi-wait set.
pub(crate) fn waitv_register(tid: u64, pid: u64, uaddrs: Vec<u64>) {
    let mut sets = WAITV_SETS.lock();
    sets.retain(|s| s.tid != tid);
    sets.push(WaitvSet { tid, pid, uaddrs, woken: 0 });
}

/// Remove the set, returning the word a wake matched (0 if none).
pub(crate) fn waitv_unregister(tid: u64) -> u64 {
    let mut sets = WAITV_SETS.lock();
    match sets.iter().position(|s| s.tid == tid) {
        Some(i) => sets.remove(i).woken,
        None => 0,
    }
}

/// Record a wake on `uaddr` for `tid`'s multi-wait set. Returns whether the
/// set contains the word. Called by the wake path (already holding the
/// waiter's Thread lock) before clearing its pending block.
fn waitv_mark_woken(tid: u64, uaddr: u64) -> bool {
    let mut sets = WAITV_SETS.lock();
    match sets.iter_mut().find(|s| s.tid == tid) {
        Some(s) if s.uaddrs.contains(&uaddr) => {
            s.woken = uaddr;
            true
        }
        _ => false,
    }
}

/// Wake-path predicate for a multi-wait marker: match (and record) `uaddr`
/// against `tid`'s set, applying the same private/shared pid rule as ordinary
/// futex waiters.
fn waitv_wake_match(tid: u64, uaddr: u64, pid_matches: &impl Fn(u64) -> bool) -> bool {
    let mut sets = WAITV_SETS.lock();
    match sets.iter_mut().find(|s| s.tid == tid) {
        Some(s) if pid_matches(s.pid) && s.uaddrs.contains(&uaddr) => {
            s.woken = uaddr;
            true
        }
        _ => false,
    }
}

/// One `FUTEX_WAIT_REQUEUE_PI` waiter. `requeued` flips once when a
/// `FUTEX_CMP_REQUEUE_PI` moves the waiter onto `uaddr2`'s PI chain; the
/// waiter reads it after every wake because its pending block no longer says
/// which word it is waiting on.
struct PiRequeueEntry {
    tid: u64,
    uaddr2: u64,
    requeued: bool,
}

static PI_REQUEUE: SpinLock<Vec<PiRequeueEntry>> = SpinLock::named("PI_REQUEUE", Vec::new());

/// Register the calling thread as a WAIT_REQUEUE_PI waiter targeting
/// `uaddr2` (before its first park).
pub(crate) fn pi_requeue_register(tid: u64, uaddr2: u64) {
    let mut r = PI_REQUEUE.lock();
    r.retain(|e| e.tid != tid);
    r.push(PiRequeueEntry { tid, uaddr2, requeued: false });
}

/// Drop the waiter's entry (every return path and purge cleanup).
pub(crate) fn pi_requeue_unregister(tid: u64) {
    PI_REQUEUE.lock().retain(|e| e.tid != tid);
}

/// `(uaddr2, requeued)` for a registered PI-requeue waiter.
pub(crate) fn pi_requeue_state(tid: u64) -> Option<(u64, bool)> {
    PI_REQUEUE.lock().iter().find(|e| e.tid == tid).map(|e| (e.uaddr2, e.requeued))
}

/// Mark `tid`'s waiter requeued onto `uaddr2`. False if it never registered
/// or targets a different word (Linux rejects requeueing anything that is not
/// a WAIT_REQUEUE_PI waiter for this PI futex).
fn pi_requeue_mark(tid: u64, uaddr2: u64) -> bool {
    let mut r = PI_REQUEUE.lock();
    match r.iter_mut().find(|e| e.tid == tid) {
        Some(e) if e.uaddr2 == uaddr2 => {
            e.requeued = true;
            true
        }
        _ => false,
    }
}

/// Wake ONE waiter parked on `uaddr`'s PI chain: a bitset-0 marker whose tid
/// is registered as requeued. Called by FUTEX_UNLOCK_PI right after the word
/// has been released to FUTEX_WAITERS, before any plain wake: the requeued
/// waiter re-checks the word and either takes the lock or re-parks on the
/// chain, so it can never return to userspace without the mutex.
///
/// Lock order: SCHEDULER -> CPUS[k] -> FUTEX_WAIT_QUEUE -> Thread -> PI_REQUEUE.
pub(crate) fn wake_pi_requeue_waiter(uaddr: u64, caller_pid: u64, private: bool) -> usize {
    let _sched = SCHEDULER.lock();
    let pid_matches = |pid: u64| !private || pid == caller_pid || caller_pid == 0;
    let matches_waiter = |tid: u64, pb: Option<&PendingBlock>| -> bool {
        match pb {
            Some(PendingBlock::Futex { uaddr: a, pid, bitset, .. })
                if *a == uaddr && *bitset == 0 && pid_matches(*pid) =>
            {
                matches!(pi_requeue_state(tid), Some((u2, true)) if u2 == uaddr)
            }
            _ => false,
        }
    };
    let mut woken = 0;
    // CPUS slots first (same lost-wakeup closure as wake_futex_waiters).
    for cpu_id in 0..crate::smp::MAX_CPUS {
        if woken >= 1 {
            break;
        }
        let mut cpu = crate::smp::CPUS[cpu_id].lock();
        if let Some(cpu_data) = cpu.as_mut() {
            if let Some(t) = cpu_data.current.as_mut() {
                let mut g = t.lock();
                if matches_waiter(g.id, g.pending_block.as_ref()) {
                    g.pending_block = None;
                    woken += 1;
                }
            }
        }
    }
    if woken == 0 {
        let mut wq = FUTEX_WAIT_QUEUE.lock();
        let mut kept = VecDeque::with_capacity(wq.len());
        while let Some(t) = wq.pop_front() {
            let hit = if woken < 1 {
                let g = t.lock();
                matches_waiter(g.id, g.pending_block.as_ref())
            } else {
                false
            };
            if hit {
                t.lock().pending_block = None;
                crate::sched::wake_to_local(&t, 4);
                woken += 1;
            } else {
                kept.push_back(t);
            }
        }
        *wq = kept;
    }
    woken
}

/// Move `FUTEX_WAIT_REQUEUE_PI` waiters from `uaddr1` onto `uaddr2`'s PI
/// chain (Linux `futex_requeue(requeue_pi = 1)`).
///
/// Returns `(woken, requeued)`: `woken` counts the top waiter handed the
/// lock directly (Linux `futex_proxy_trylock_atomic`), or the errno Linux
/// reports -- EINVAL when a waiter on `uaddr1` is not a WAIT_REQUEUE_PI
/// waiter for this very `uaddr2`, EDEADLK when a waiter already owns
/// `uaddr2` (rtmutex deadlock detection).
///
/// The PI futex word is the whole lock state (see the PI section in
/// syscalls/misc.rs): a requeued waiter is simply a parked thread whose
/// pending block names `uaddr2` and whose registry entry says "requeued".
/// When the word is free the first waiter is handed the lock immediately;
/// otherwise FUTEX_WAITERS is published so the owner's unlock enters the
/// kernel and wakes it via `wake_pi_requeue_waiter`.
///
/// Lock order: SCHEDULER -> CPUS[k] -> FUTEX_WAIT_QUEUE -> Thread -> PI_REQUEUE.
pub(crate) fn requeue_pi_futex_waiters(
    uaddr1: u64,
    uaddr2: u64,
    max_requeue: usize,
    caller_pid: u64,
    private: bool,
) -> Result<(usize, usize), u64> {
    const FUTEX_WAITERS: u32 = 0x8000_0000;
    const FUTEX_OWNER_DIED: u32 = 0x4000_0000;
    const FUTEX_TID_MASK: u32 = 0x3fff_ffff;
    const EINVAL: u64 = (-22i64) as u64;
    const EFAULT: u64 = (-14i64) as u64;
    const EDEADLK: u64 = (-35i64) as u64;

    let _sched = SCHEDULER.lock();
    let pid_matches = |pid: u64| !private || pid == caller_pid || caller_pid == 0;
    let mut woken = 0usize;
    let mut requeued = 0usize;
    let mut handed = false;
    let mut w2 = match crate::memory::uaccess::read::<u32>(uaddr2) {
        Ok(v) => v,
        Err(_) => return Err(EFAULT),
    };
    // Publish FUTEX_WAITERS while uaddr2 is owned so the owner's unlock takes
    // the slow path and wakes the requeued waiter. CAS loop: the owner (or a
    // fresh locker) may change the word concurrently.
    if w2 & FUTEX_TID_MASK != 0 && w2 & FUTEX_WAITERS == 0 {
        loop {
            match crate::memory::uaccess::cmpxchg32(uaddr2, w2, w2 | FUTEX_WAITERS) {
                Ok(prev) if prev == w2 => {
                    w2 |= FUTEX_WAITERS;
                    break;
                }
                Ok(prev) => {
                    w2 = prev;
                    if w2 & FUTEX_TID_MASK == 0 || w2 & FUTEX_WAITERS != 0 {
                        break;
                    }
                }
                Err(_) => return Err(EFAULT),
            }
        }
    }
    let mut process = |t: &ThreadHandle, enqueue: bool| -> Result<bool, u64> {
        let mut g = t.lock();
        let Some(PendingBlock::Futex { uaddr: a, expected: _, deadline, pid, private: p, bitset: _ }) =
            g.pending_block
        else {
            return Ok(false);
        };
        if a != uaddr1 || !pid_matches(pid) {
            return Ok(false);
        }
        let tid = g.id;
        match pi_requeue_state(tid) {
            Some((u2, false)) if u2 == uaddr2 => {}
            Some((u2, true)) if u2 == uaddr2 => return Ok(false),
            _ => return Err(EINVAL),
        }
        // Linux task_count bound: nr_wake (1) + nr_requeue moves in total.
        if (woken + requeued) as i64 - 1 >= max_requeue as i64 {
            return Ok(false);
        }
        if w2 & FUTEX_TID_MASK == (tid as u32) & FUTEX_TID_MASK {
            // rtmutex deadlock detection: this waiter would block on a lock
            // it already owns.
            return Err(EDEADLK);
        }
        if !handed {
            handed = true;
            let cur = match crate::memory::uaccess::read::<u32>(uaddr2) {
                Ok(v) => v,
                Err(_) => return Err(EFAULT),
            };
            w2 = cur;
            if cur & FUTEX_TID_MASK == 0 {
                let new = (cur & (FUTEX_OWNER_DIED | FUTEX_WAITERS))
                    | ((tid as u32) & FUTEX_TID_MASK);
                match crate::memory::uaccess::cmpxchg32(uaddr2, cur, new) {
                    Ok(prev) if prev == cur => {
                        w2 = new;
                        pi_requeue_mark(tid, uaddr2);
                        g.pending_block = None;
                        woken += 1;
                        drop(g);
                        if enqueue {
                            crate::sched::wake_to_local(t, 4);
                        }
                        return Ok(true);
                    }
                    Ok(prev) => w2 = prev,
                    Err(_) => return Err(EFAULT),
                }
            }
        }
        // Queue the waiter on uaddr2's PI chain: same park variant, marker
        // bitset, expected = the word value it must see change.
        //
        // If the word is owned, FUTEX_WAITERS must be visible to the owner's
        // unlock -- otherwise it takes the fast path (CAS to 0) and never
        // wakes this waiter. A handoff above may have just installed a new
        // owner without the bit, so publish it here as well.
        if w2 & FUTEX_TID_MASK != 0 && w2 & FUTEX_WAITERS == 0 {
            loop {
                match crate::memory::uaccess::cmpxchg32(uaddr2, w2, w2 | FUTEX_WAITERS) {
                    Ok(prev) if prev == w2 => {
                        w2 |= FUTEX_WAITERS;
                        break;
                    }
                    Ok(prev) => {
                        w2 = prev;
                        if w2 & FUTEX_TID_MASK == 0 || w2 & FUTEX_WAITERS != 0 {
                            break;
                        }
                    }
                    Err(_) => return Err(EFAULT),
                }
            }
        }
        pi_requeue_mark(tid, uaddr2);
        let now = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64;
        g.pending_block = Some(PendingBlock::Futex {
            uaddr: uaddr2,
            expected: w2,
            deadline: deadline.min(now.saturating_add(PI_WAIT_CHUNK_TICKS)),
            pid,
            private: p,
            bitset: 0,
        });
        requeued += 1;
        Ok(false)
    };

    // CPUS slots first: a mid-park waiter is not in FUTEX_WAIT_QUEUE yet.
    for cpu_id in 0..crate::smp::MAX_CPUS {
        let mut cpu = crate::smp::CPUS[cpu_id].lock();
        if let Some(cpu_data) = cpu.as_mut() {
            if let Some(t) = cpu_data.current.as_mut() {
                if let Err(e) = process(t, false) {
                    return Err(e);
                }
            }
        }
    }

    let mut wq = FUTEX_WAIT_QUEUE.lock();
    let mut kept = VecDeque::with_capacity(wq.len());
    let mut err: Option<u64> = None;
    while let Some(t) = wq.pop_front() {
        if err.is_some() {
            kept.push_back(t);
            continue;
        }
        match process(&t, true) {
            Ok(true) => {}
            Ok(false) => kept.push_back(t),
            Err(e) => {
                err = Some(e);
                kept.push_back(t);
            }
        }
    }
    *wq = kept;
    drop(wq);
    drop(process);
    match err {
        Some(e) => Err(e),
        None => Ok((woken, requeued)),
    }
}

/// Wake any threads sleeping (PendingBlock::Sleep) that belong to `pid`.
/// Called by sys_kill so that nanosleep is signal-interruptible: the thread
/// wakes, sys_nanosleep re-checks pending signals, and returns EINTR.
/// Lock order: SCHEDULER -> FUTEX_WAIT_QUEUE (same as wake_futex_waiters).
pub(crate) fn wake_sleep_waiters_for_pid(pid: u64) {
    let _sched = SCHEDULER.lock();
    let mut wq = FUTEX_WAIT_QUEUE.lock();
    let mut kept = VecDeque::with_capacity(wq.len());
    while let Some(t) = wq.pop_front() {
        let is_sleep = matches!(t.lock().pending_block, Some(PendingBlock::Sleep { .. }));
        if is_sleep {
            let t_pid = t.lock().process.lock().pid;
            match t_pid {
                t_pid if t_pid == pid => {
                    t.lock().pending_block = None;
                    crate::sched::wake_to_local(&t, 4);
                }
                 _ => {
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
        if let Some(_sched) = SCHEDULER.try_lock() {
        let mut wq = FUTEX_WAIT_QUEUE.lock();
        let mut kept = VecDeque::with_capacity(wq.len());
        while let Some(t) = wq.pop_front() {
            if futex_expired(&t, now) {
                t.lock().pending_block = None;
                crate::sched::wake_to_local(&t, 4);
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
        if let Some(_sched) = SCHEDULER.try_lock() {
        let mut wq = SYNCOBJ_WAIT_QUEUE.lock();
        let mut kept = VecDeque::with_capacity(wq.len());
        while let Some(t) = wq.pop_front() {
            if syncobj_expired(&t, now) {
                t.lock().pending_block = None;
                crate::sched::wake_to_local(&t, 4);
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
        if let Some(_sched) = SCHEDULER.try_lock() {
        let mut wq = PIPE_WAIT_QUEUE.lock();
        let mut kept = VecDeque::with_capacity(wq.len());
        while let Some(t) = wq.pop_front() {
            if epoll_expired(&t, now) {
                t.lock().pending_block = None;
                crate::sched::wake_to_local(&t, 4);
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
        let entries = crate::syscalls::net::socket_wq_snapshot();
        for (sid, entry) in entries {
            let expired = {
                let q = entry.q.lock();
                q.iter().any(|t| {
                    let pb = t.lock().pending_block;
                    matches!(pb, Some(PendingBlock::SocketWait { deadline, .. }) if deadline <= now)
                })
            };
            if expired {
                crate::syscalls::net::wake_socket_id(sid);
                woken += 1;
            }
        }
    }
    // Deferred device-completion wakes requested by INTx handlers
    // (lock-free slots; see request_deferred_wake). Runs last and
    // takes no locks of its own beyond the wake helper's -- the
    // handler side never touches SCHEDULER.
    woken += service_deferred_wakes();
    // TEMP-DIAG (lost-wake hunt): any Sleeping entry whose deadline is
    // >10s past due in tick-time is a lost wake — the wheel and this
    // sweep both failed to pop/wake it (probe_run29 shape: sleeps with
    // deadline=82088 parked forever at a frozen TICKS, and the
    // chromium --timeout never firing). Names each victim once, then
    // falls quiet; pair with [tick-watch0] to tell a frozen clock from
    // a dropped wake. Delete after the hunt.
    #[cfg(feature = "diag")]
    {
        use core::sync::atomic::Ordering::Relaxed;
        static LAST_LOST: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
        if now >= LAST_LOST.load(Relaxed).wrapping_add(4096) {
            LAST_LOST.store(now, Relaxed);
            let scan = |qname: &str,
                        q: &SpinLock<alloc::collections::VecDeque<ThreadHandle>>| {
                let mut victims = [(0u64, 0u64); 8];
                let mut nv = 0usize;
                if let Some(g) = q.try_lock() {
                    for t in g.iter() {
                        if nv >= victims.len() {
                            break;
                        }
                        // SAFETY: diag raw read (diag_scan_lost_threads
                        // precedent); lock-free Sleeping/pending check.
                        let th = unsafe { &*t.data_ptr() };
                        let st = th.sched_state.load(Relaxed) & 0xff;
                        if st != crate::sched_rq::ST_SLEEPING {
                            continue;
                        }
                        if let Some(pb) = &th.pending_block {
                            if let Some(d) = pb.deadline() {
                                if d != u64::MAX && now >= d.wrapping_add(10_000) {
                                    victims[nv] = (th.id, d);
                                    nv += 1;
                                }
                            }
                        }
                    }
                }
                for i in 0..nv {
                    crate::dprintln!(
                        "[lost-wake] {} tid={} deadline={} now={} overdue {}ms",
                        qname,
                        victims[i].0,
                        victims[i].1,
                        now,
                        now.wrapping_sub(victims[i].1)
                    );
                }
            };
            scan("FUTEX_WAIT_QUEUE", &FUTEX_WAIT_QUEUE);
            scan("PIPE_WAIT_QUEUE", &PIPE_WAIT_QUEUE);
            scan("SYNCOBJ_WAIT_QUEUE", &SYNCOBJ_WAIT_QUEUE);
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
    loop {
        // Snapshot the job-control wake sequence BEFORE publishing the park
        // reason and testing the predicate: a resume that runs after this read
        // either makes `pred` return true (we return below) or advances the
        // sequence, which the park branch observes after enqueueing and turns
        // into an in-place resume. Reading it after `pred` would miss a resume
        // that ran between the test and the park -- the exact lost wake this
        // loop exists to survive (`wake_parked_for_pid` walks queued threads
        // only, and `JobControl` has no deadline).
        let baseline = JOB_CONTROL_SEQ.load(Ordering::Relaxed);
        set_current_job_baseline(baseline);
        // Publish the park reason on this thread before the condition test.
        //
        // `pred` is what marks the process stopped, and the stop is what a
        // `SIGCONT`/`tcsetpgrp` acts on. If the reason were set inside
        // `block_current_thread` (after `pred` ran), a resume landing in that
        // window would sweep the wait queues, find this thread in none of
        // them, and return -- leaving it to park afterwards with nobody left
        // to wake it. Setting it first makes the thread findable by every
        // wake that follows, and setting the baseline first keeps a tick that
        // preempts us in between from parking with a stale baseline.
        set_current_pending_block(Some(PendingBlock::JobControl));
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
        {
            static NV: core::sync::atomic::AtomicU32 =
                core::sync::atomic::AtomicU32::new(0);
            if NV.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 16 {
                crate::dprintln!(
                    "[vfork-park] tid={} done={:#x} val={}",
                    crate::tasks::fault_tid(),
                    alloc::sync::Arc::as_ptr(done) as u64,
                    done.load(Ordering::Relaxed)
                );
            }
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
    {
        static NR: core::sync::atomic::AtomicU32 =
            core::sync::atomic::AtomicU32::new(0);
        if NR.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 16 {
            crate::dprintln!(
                "[vfork-release] done={:#x} by_tid={}",
                alloc::sync::Arc::as_ptr(&done) as u64,
                crate::tasks::fault_tid()
            );
        }
    }
    let _sched = SCHEDULER.lock();
    wake_midpark_cpus(|_, p| matches!(p, PendingBlock::VforkWait));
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
    drop(_sched);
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

/// Write the job-control wake-sequence baseline on the thread this CPU is
/// running (CPUS-slot path, like [`set_current_pending_block`]; a
/// `current_thread()` clone's field write would be lost, invariant 5).
fn set_current_job_baseline(baseline: u64) {
    let cpu_id = crate::smp::current_cpu_id();
    if let Some(t) = CPUS[cpu_id as usize].lock().as_mut().unwrap().current.as_mut() {
        t.lock().job_seq_baseline = baseline;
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
    let _sched = SCHEDULER.lock();

    let sweep = |wq: &'static SpinLock<VecDeque<ThreadHandle>>| {
        let mut q = wq.lock();
        let mut kept = VecDeque::with_capacity(q.len());
        while let Some(t) = q.pop_front() {
            let t_pid = t.lock().process.lock().pid;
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
                        crate::sched::wake_to_local(&t, 4);
                    }
                }
                 _ => {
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
        let _sched = SCHEDULER.lock();
        // Advance the wake sequence before the sweep: a waiter that tested
        // its predicate but has not enqueued yet sees the change in the
        // park branch's register-then-recheck instead of sleeping through
        // this wake.
        JOB_CONTROL_SEQ.fetch_add(1, Ordering::Relaxed);
        // Clear a still-`current` mid-park waiter (park reason set, push not
        // yet done): the queue sweep below cannot see it, and its resume
        // would otherwise be lost.
        wake_midpark_cpus(|_, p| matches!(p, PendingBlock::JobControl));
        let mut q = PIPE_WAIT_QUEUE.lock();
        let mut kept = VecDeque::with_capacity(q.len());
        while let Some(t) = q.pop_front() {
            if t.lock().pending_block == Some(PendingBlock::JobControl) {
                t.lock().pending_block = None;
                crate::sched::wake_to_local(&t, 4);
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
        PendingBlock::Futex { bitset, .. } => {
            FUTEX_WAIT_QUEUE.lock().retain(|t| !same(t));
            // Registry entries live exactly as long as the wait: drop them
            // here, the one cleanup shared by resume and purge. Only marker
            // waiters (bitset 0 = futex_waitv / PI-requeued) have entries, so
            // ordinary futex wakes stay lock-free here. A WAIT_REQUEUE_PI
            // waiter's first park is not a marker but it unregisters on
            // return itself; a killed one is covered by the purge cleanup.
            if *bitset == 0 {
                let tid = cur.lock().id;
                pi_requeue_unregister(tid);
                waitv_unregister(tid);
            }
        }
        PendingBlock::Sleep { .. } => {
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
        PendingBlock::KpiMutex { .. } => {
            MUTEX_WAIT_QUEUE.lock().retain(|t| !same(t));
        }
        PendingBlock::SocketWait { id, .. } => {
            crate::syscalls::net::socket_wq_remove(*id, cur);
        }
        // Input: per-reader queues under INPUT_DEV own cleanup.
        _ => {}
    }
}

// Diag: producer of the last Sleep slice per tid (caller of the park).
static SLEEP_D_TID: [core::sync::atomic::AtomicU64; 64] =
    [const { core::sync::atomic::AtomicU64::new(u64::MAX) }; 64];
static SLEEP_D_LINE: [core::sync::atomic::AtomicU32; 64] =
    [const { core::sync::atomic::AtomicU32::new(0) }; 64];

/// Diag: (tid, caller line) of the last Sleep park by `tid`.
pub fn sleep_park_of(tid: u64) -> Option<u32> {
    use core::sync::atomic::Ordering::Relaxed;
    let slot = (tid as usize) & 63;
    if SLEEP_D_TID[slot].load(Relaxed) == tid {
        Some(SLEEP_D_LINE[slot].load(Relaxed))
    } else {
        None
    }
}

#[track_caller]
pub(crate) fn block_current_thread(target: PendingBlock) {
    if matches!(target, PendingBlock::Sleep { .. }) {
        use core::sync::atomic::Ordering::Relaxed;
        let tid = crate::tasks::fault_tid();
        let slot = (tid as usize) & 63;
        SLEEP_D_LINE[slot].store(core::panic::Location::caller().line(), Relaxed);
        SLEEP_D_TID[slot].store(tid, Relaxed);
    }
    let is_zombie = current_thread().map(|t| { let proc = t.lock().process.clone(); proc.lock().status == ProcessStatus::Zombie }).unwrap_or(false);
    if is_zombie {
        exit_current_thread(0);
    }
    // Interrupt check before parking. A signal that arrived between the
    // caller's readiness check and this park must not be slept through:
    // return without parking and let the caller / syscall-exit path act
    // (EINTR + delivery at the user boundary). Masked signals NEVER
    // interrupt: the old SIGCHLD-bit-only check ignored `sigmask`, so a
    // process with blocked SIGCHLD (a stale bit from an unreaped child)
    // instant-returned from every park forever — futex waiters spun at
    // 100% CPU returning fake-success. Lost-wakeup closure for the
    // underlying conditions (futex value, PIPE_WAKE_SEQ, zombie probe,
    // vfork flag, socket readiness) lives in the smp park arms'
    // register-then-recheck, not here.
    //
    // Per-variant policy:
    // - VforkWait: never. Uninterruptible by design (Ferrite
    //   wait_uninterruptible; audit B2) — `park_vfork_done` re-tests the
    //   sticky done flag. Unchanged.
    // - ChildWait: raw SIGCHLD bit, mask-independent. wait4/waitid reap by
    //   scanning children, not by signal delivery; parking while the bit
    //   is set loses the exit wake that already swept the queue. (The
    //   proc.rs pre-park check already loops on the bit;
    //   this is belt, and the park arm reprobes for a zombie.)
    // - Sleep/IoWait/Syncobj/VirtgpuFence/JobControl: never early-return.
    //   Internal cond waits (blk completion, SleepMutex slices, DRM fence
    //   polls, io_uring workers, job-control stop) loop on their condition
    //   in-kernel and never reach a user boundary to clear the bit, so an
    //   early return turns a stale pending bit into a permanent spin.
    //   Signal wakes still arrive via wake_blocked_for_pid /
    //   wake_parked_for_pid sweeps; nanosleep/poll check `ready` themselves
    //   before/after.
    // - PipeWait/PipeWaitDeadline/Input/Keyboard: never early-return
    //   (GOAL-2, DESIGN §5.6). These are byte-stream reader loops
    //   (pty master/slave, pipe, tty, evdev) whose loops re-check
    //   readiness and re-park; they have no EINTR return of their own,
    //   so an early return only spins in-kernel (observed: pid1
    //   ptyrun, unmasked stale SIGCHLD bit, 31+ earlyrets, never
    //   reaching a user boundary to clear the bit) without delivering
    //   anything. Parking for real defers delivery to the syscall
    //   return -- which is also Linux's shape for an ignored SIGCHLD
    //   (read(2) is not interrupted by it). Signal wakes still arrive
    //   via the queue sweeps in wake_blocked_for_pid (all reader
    //   queues are swept) and wake_parked_for_pid mid-park clears;
    //   loops that DO own a ready check (pause/sigsuspend pre-park,
    //   poll pre-park) EINTR on their next iteration regardless.
    //   Lost-wakeup closure is the park arms' PIPE_WAKE_SEQ /
    //   input-pending reprobe, unchanged.
    // - Everything else (Futex/EpollWait/SocketWait): return iff any
    //   unmasked signal is pending (thread or process). Callers EINTR
    //   (futex Patch 2, epoll post-park check, poll ready checks).
    {
        let interrupt = match target {
            PendingBlock::VforkWait
            | PendingBlock::Sleep { .. }
            | PendingBlock::IoWait { .. }
            | PendingBlock::Syncobj { .. }
            | PendingBlock::VirtgpuFence { .. }
            | PendingBlock::PipeWait
            | PendingBlock::PipeWaitDeadline { .. }
            | PendingBlock::Input { .. }
            | PendingBlock::Keyboard
            | PendingBlock::JobControl
            | PendingBlock::KpiMutex { .. } => false,
            PendingBlock::ChildWait => {
                let t = current_thread().expect("block_current_thread: no current thread");
                let proc = {
                    let g = t.lock();
                    g.process.clone()
                };
                proc.lock().pending & (1u64 << 16) != 0
            }
            _ => crate::tasks::signal_ready() != 0,
        };
        if interrupt {
            // TEMP-DIAG (GOAL): count early returns; delete after the
            // FF/Chromium verification runs.
            static EARLY: core::sync::atomic::AtomicU32 =
                core::sync::atomic::AtomicU32::new(0);
            if EARLY.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 32 {
                let t = current_thread().expect("block_current_thread: no current thread");
                let (tid, pid, mask, tpend, ppending) = {
                    let proc = {
                        let g = t.lock();
                        (g.id, g.sigmask, g.pending, g.process.clone())
                    };
                    let (tid, mask, tpend, proc) = proc;
                    let p = proc.lock();
                    (tid, p.pid, mask, tpend, p.pending)
                };
                crate::dprintln!(
                    "[earlyret] pid={} tid={} block={:?} ppending={:#x} tpending={:#x} sigmask={:#x}",
                    pid, tid, target, ppending, tpend, mask
                );
            }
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
        // The sleeping-mutex park shares the Sleep span: the prof park
        // enum lives outside this change's surface and the wait shape
        // (blocked in block_current_thread until a wake) is identical.
        PendingBlock::KpiMutex { .. } => crate::prof::P::ParkSleep,
    });
    // sti is CRITICAL: syscall entry masks IF via IA32_FMASK (0x200).
    // Without sti, keyboard interrupts can never fire and STDIN stays empty forever.
    // sti takes effect after the next instruction, so int 0x81 runs with IF=1 in saved RFLAGS.
    // After iretq, IF=1 and keyboard interrupts can fire between timer ticks.
    // SAFETY: `enable_irqs_and_yield` issues exactly `sti; int 0x81`; this is
    // the park path (no locks held across the yield, AGENTS.md §1).
    unsafe {
        crate::arch::x86_64::cpu::enable_irqs_and_yield();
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
