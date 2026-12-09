//! Kernel-side definitions for `include/linux/workqueue.h`:
//! `system_wq`, `queue_work` and `flush_work`.
//!
//! # Engine decision (new queue, not a bridge)
//!
//! The pre-existing in-tree KPI-flavoured queue
//! (`crates/kernel/src/drivers/linuxkpi/workqueue.rs`, `DRM_WORKQUEUE`)
//! was read first and deliberately **not** bridged to: its items are
//! Rust `Box<dyn FnOnce() + Send>` closures (not C `work_struct` +
//! `work_func_t` pairs), its only execution entry is a synchronous
//! `flush()` drain in the caller's context, and nothing in the tree
//! calls that drain — queued items would never run. `crate::worker`
//! (`schedule`/`run_worker_tasks`) has the opposite shape (closures
//! drained from the CPU idle loop in `smp.rs`); that is asynchronous,
//! but it cannot express `pending`-word state, requeue-while-running,
//! or per-item `flush_work` completion, and it runs work on an idle
//! CPU rather than a dedicated thread.
//!
//! So this module implements a small dedicated queue and runs it on a
//! real kernel thread spawned with `crate::tasks::kthread_spawn`
//! (the same primitive the io_uring workers use in
//! `arch/x86_64/syscalls/io_uring.rs`): the worker pops items, runs
//! each handler lock-free in kernel-thread (process) context, and
//! parks on `PendingBlock::IoWait` keyed by this queue's own ring id
//! when empty; `queue_work` wakes it with `wake_io_waiters` after
//! releasing the queue lock (the AGENTS.md §1 data-queue producer
//! pattern: push under the leaf lock, release, then take `SCHEDULER`
//! via the wake helper). The ring id is the address of the static
//! queue (a canonical kernel address, which a physical io_uring ring
//! base can never equal), so KPI wakeups never wake io_uring workers
//! and vice versa — although the shared global `IO_WAKE_SEQ` may
//! still cause one harmless spurious resume in the park branch,
//! exactly as multiple io_uring rings already do today.
//!
//! # `pending` word state machine (kernel-owned, per the header)
//!
//! Drivers must not touch `pending`; `INIT_WORK` zeroes it. The
//! values are private to this file:
//!
//! - `0` idle — `queue_work` CASes to `1` and enqueues (returns true).
//! - `1` queued — `queue_work` returns false (already pending).
//! - `2` running — the worker cleared the queued state before calling
//!   the handler; `queue_work` CASes to `3` and enqueues a second run
//!   (returns true), matching Linux's ability to requeue running work.
//! - `3` running and queued again — after the handler returns the
//!   worker CASes back to `1` (the extra entry is already in the
//!   queue) instead of `0`.
//!
//! `flush_work` waits while the state is non-zero, in 1-tick
//! `PendingBlock::Sleep` slices (woken by the tick sweep in
//! `wake_expired_waiters`), re-testing after every wake. It panics
//! loudly on the two shapes that could never complete: being called
//! from the worker thread for the item that thread is currently
//! running (self-flush), and being called with interrupts masked
//! (atomic context cannot park — the header forbids it there).
//!
//! # Limits and contracts (documented, not hidden)
//!
//! - Only `system_wq` exists at this milestone (the header declares
//!   no queue allocator). `queue_work` on any other queue pointer
//!   panics: there is no honest way to run work on a queue this
//!   skeleton cannot represent yet.
//! - The queue is a fixed-capacity ring (no allocation, so
//!   `queue_work` stays usable from IRQ/timer callbacks after the
//!   worker exists). Overflow panics before any state changes;
//!   raise `MAX_QUEUED_WORK` if a driver set needs more.
//! - The first `queue_work` lazily spawns the worker, which takes
//!   `FRAME_ALLOCATOR` (kernel stacks) and `SCHEDULER` (enqueue) —
//!   so the first call must follow kernel init (driver probe context
//!   qualifies) and must not hold `FRAME_ALLOCATOR`, `mm_lock` or
//!   `process.lock()` (AGENTS.md §1 corollary). Later calls from IRQ
//!   context only take the leaf queue lock plus the §1 wake path.
//!   `ensure_started()` is exposed so the parent may pre-spawn the
//!   worker during init from a sleepable context (optional).
//! - Handlers run on the worker thread's dummy kernel process
//!   (kernel CR3): they may touch driver kernel objects and sleep
//!   (process context), but must not dereference the queueing
//!   thread's user memory — there is no owner-mm concept in the
//!   header yet (io_uring workers swap one in; a KPI owner model is
//!   future work if a driver needs it).
//! - There is no `cancel_work`/`queue_delayed_work` in the header,
//!   so none is defined here.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use crate::arch::sync::spinlock::SpinLock;
use crate::interrupts::interrupts_enabled;

/// Mirror of `work_func_t` in `include/linux/workqueue.h`.
pub type WorkFunc = extern "C" fn(*mut WorkStruct);

/// Mirror of `struct workqueue_struct` (kernel-owned `flags` word;
/// drivers must not touch it).
#[repr(C)]
pub struct WorkqueueStruct {
    pub flags: u32,
}

/// Mirror of `struct work_struct`. `pending` is the kernel-owned
/// state word described in the module docs.
#[repr(C)]
pub struct WorkStruct {
    pub func: Option<WorkFunc>,
    pub pending: u32,
}

const _: () = {
    assert!(core::mem::size_of::<WorkqueueStruct>() == 4);
    assert!(core::mem::align_of::<WorkqueueStruct>() == 4);
    assert!(core::mem::offset_of!(WorkqueueStruct, flags) == 0);
    assert!(core::mem::size_of::<WorkStruct>() == 16);
    assert!(core::mem::align_of::<WorkStruct>() == 8);
    assert!(core::mem::offset_of!(WorkStruct, func) == 0);
    assert!(core::mem::offset_of!(WorkStruct, pending) == 8);
};

/// `pending` values (private state machine, see module docs).
const PENDING_IDLE: u32 = 0;
const PENDING_QUEUED: u32 = 1;
const PENDING_RUNNING: u32 = 2;
const PENDING_RUNNING_AGAIN: u32 = 3;

/// Capacity of the fixed work ring (see module docs).
const MAX_QUEUED_WORK: usize = 64;

/// Storage behind the `system_wq` pointer the header declares.
static mut SYSTEM_WQ_STORAGE: WorkqueueStruct = WorkqueueStruct { flags: 0 };

/// `extern struct workqueue_struct *system_wq` (workqueue.h). The
/// pointer value is fixed at link time; drivers only ever read it.
#[unsafe(no_mangle)]
pub static mut system_wq: *mut WorkqueueStruct = &raw mut SYSTEM_WQ_STORAGE;

struct WorkQueueState {
    slots: [*mut WorkStruct; MAX_QUEUED_WORK],
    head: usize,
    tail: usize,
    len: usize,
}

// SAFETY: every access to the raw pointers inside is serialized by the
// SpinLock<WorkQueueState> static that owns this registry.
unsafe impl Send for WorkQueueState {}

impl WorkQueueState {
    const fn new() -> Self {
        Self {
            slots: [core::ptr::null_mut(); MAX_QUEUED_WORK],
            head: 0,
            tail: 0,
            len: 0,
        }
    }

    /// Caller (under the queue lock) has checked capacity.
    fn push(&mut self, work: *mut WorkStruct) {
        debug_assert!(self.len < MAX_QUEUED_WORK);
        self.slots[self.tail] = work;
        self.tail = (self.tail + 1) % MAX_QUEUED_WORK;
        self.len += 1;
    }

    fn pop(&mut self) -> Option<*mut WorkStruct> {
        if self.len == 0 {
            return None;
        }
        let work = self.slots[self.head];
        self.slots[self.head] = core::ptr::null_mut();
        self.head = (self.head + 1) % MAX_QUEUED_WORK;
        self.len -= 1;
        Some(work)
    }
}

static QUEUE: SpinLock<WorkQueueState> = SpinLock::named("KPI_SYSTEM_WQ", WorkQueueState::new());

static WORKER_STARTED: AtomicBool = AtomicBool::new(false);
static WORKER_TID: AtomicU64 = AtomicU64::new(0);
/// Work item the worker is currently inside the handler for (0 = none),
/// for the self-flush panic in `flush_work`.
static CURRENT_WORK: AtomicUsize = AtomicUsize::new(0);

/// Atomic view of a work item's kernel-owned `pending` word. SAFETY
/// (helper contract): `work` addresses a live `WorkStruct` whose
/// first-word-after-`func` is the `u32` pending word (header layout,
/// const-asserted above); `AtomicU32` matches `u32` size/alignment,
/// so viewing it atomically is sound. Only this module writes it.
fn pending_atomic(work: *mut WorkStruct) -> &'static AtomicU32 {
    // SAFETY: per the helper contract above; `addr_of_mut!` derives
    // the field pointer without creating an intermediate reference.
    unsafe { &*core::ptr::addr_of_mut!((*work).pending).cast::<AtomicU32>() }
}

/// Read a work item's handler. SAFETY (helper contract): same
/// liveness/layout contract as `pending_atomic`; the handler field
/// is written by `INIT_WORK` before queueing and is read-only while
/// queued/running.
fn work_func(work: *mut WorkStruct) -> Option<WorkFunc> {
    // SAFETY: per the helper contract above.
    unsafe { core::ptr::addr_of!((*work).func).read() }
}

fn require_work(work: *mut WorkStruct, who: &str) {
    if work.is_null() {
        panic!("linuxkpi: NULL work_struct passed to {who}");
    }
}

/// IoWait ring key for this queue: the static's own kernel address,
/// which no physical io_uring ring base can equal (see module docs).
fn wq_ring_id() -> u64 {
    core::ptr::addr_of!(QUEUE) as usize as u64
}

/// Spawn the dedicated worker thread if it does not exist yet.
/// Idempotent; safe to call repeatedly. The first call allocates
/// kernel stacks and enqueues on `SCHEDULER`, so it must run after
/// kernel init and without `FRAME_ALLOCATOR`/`mm_lock`/`process.lock()`
/// held (AGENTS.md §1 corollary) — see module docs.
pub fn ensure_started() {
    if WORKER_STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    let tid = crate::tasks::kthread_spawn(worker_main, 0);
    WORKER_TID.store(tid, Ordering::Release);
}

fn worker_main(_arg: u64) -> ! {
    if let Some(t) = crate::tasks::current_thread() {
        WORKER_TID.store(t.lock().id, Ordering::Release);
    }
    loop {
        let work = QUEUE.lock().pop();
        match work {
            Some(work) => run_one(work),
            None => {
                crate::tasks::block_current_thread(crate::tasks::PendingBlock::IoWait {
                    ring_id: wq_ring_id(),
                });
            }
        }
    }
}

fn run_one(work: *mut WorkStruct) {
    let pending = pending_atomic(work);
    // Transition queued -> running before invoking the handler (the
    // state machine in the module docs). Only the worker performs
    // this transition, and only for an entry it just popped, whose
    // state is therefore QUEUED (or RUNNING_AGAIN was folded back to
    // QUEUED by the previous run's exit transition).
    loop {
        match pending.load(Ordering::Acquire) {
            PENDING_QUEUED => {
                if pending
                    .compare_exchange(
                        PENDING_QUEUED,
                        PENDING_RUNNING,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_ok()
                {
                    break;
                }
            }
            other => panic!(
                "linuxkpi: workqueue worker popped work at {work:p} with \
                 pending={other:#x} (expected queued); corrupt work_struct?"
            ),
        }
    }
    let func = match work_func(work) {
        Some(f) => f,
        None => panic!("linuxkpi: workqueue worker dequeued work at {work:p} with NULL handler"),
    };
    CURRENT_WORK.store(work as usize, Ordering::Release);
    // `func` was re-read from the live work item above; the handler
    // contract (INIT_WORK before queueing, item lives until flush/
    // completion per the header) makes this call sound. The queue
    // lock is not held here, so the handler may sleep, queue more
    // work (including this item), and take driver locks.
    func(work);
    CURRENT_WORK.store(0, Ordering::Release);
    // Exit transition: if the handler (or anyone) requeued the item
    // while it ran, an entry is already queued — fold back to QUEUED
    // so the next pop re-runs it; otherwise the item is idle.
    loop {
        match pending.load(Ordering::Acquire) {
            PENDING_RUNNING => {
                if pending
                    .compare_exchange(
                        PENDING_RUNNING,
                        PENDING_IDLE,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_ok()
                {
                    break;
                }
            }
            PENDING_RUNNING_AGAIN => {
                if pending
                    .compare_exchange(
                        PENDING_RUNNING_AGAIN,
                        PENDING_QUEUED,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_ok()
                {
                    break;
                }
            }
            other => panic!(
                "linuxkpi: workqueue worker finished work at {work:p} with \
                 pending={other:#x}; corrupt work_struct?"
            ),
        }
    }
}

/// `bool queue_work(struct workqueue_struct *wq, struct work_struct *work)`
/// (workqueue.h) — enqueue `work` on `system_wq` to run later on the
/// dedicated worker thread. Returns true if newly queued, false if
/// already pending. See the module docs for the state machine,
/// capacity, the system-queue-only restriction, and the
/// first-call-spawn context contract.
///
/// # Safety (caller contract, per the header)
/// `wq` must be `system_wq`, `work` must address a live
/// `work_struct` initialised with `INIT_WORK`/`DECLARE_WORK` whose
/// handler and storage outlive completion (or a `flush_work`), and
/// `pending` must not be touched by the driver.
#[unsafe(no_mangle)]
pub extern "C" fn queue_work(wq: *mut WorkqueueStruct, work: *mut WorkStruct) -> bool {
    if wq.is_null() {
        panic!("linuxkpi: queue_work with NULL workqueue");
    }
    require_work(work, "queue_work");
    // Only the one queue this skeleton represents is supported; see
    // module docs. Comparing against the storage address (rather
    // than reading the exported variable) keeps this sound even if
    // a driver were to scribble on `system_wq` itself.
    let storage = core::ptr::addr_of_mut!(SYSTEM_WQ_STORAGE);
    if wq != storage {
        panic!(
            "linuxkpi: queue_work on non-system workqueue at {wq:p}; \
             only system_wq is supported at this milestone (see linuxkpi README)"
        );
    }
    if work_func(work).is_none() {
        panic!(
            "linuxkpi: queue_work on work at {work:p} with NULL handler (INIT_WORK not called?)"
        );
    }
    let pending = pending_atomic(work);
    let mut newly_queued = false;
    let mut wake_worker = false;
    {
        let mut queue = QUEUE.lock();
        // The CAS loop and the push run under the queue lock so the
        // capacity check and the enqueue are one atomic step; the
        // lock is a leaf (innermost, AGENTS.md §1) and is released
        // before the spawn/wake below.
        loop {
            match pending.load(Ordering::Acquire) {
                PENDING_IDLE => {
                    if queue.len >= MAX_QUEUED_WORK {
                        panic!(
                            "linuxkpi: system_wq full ({} queued); \
                             raise MAX_QUEUED_WORK in linuxkpi/workqueue.rs",
                            MAX_QUEUED_WORK
                        );
                    }
                    match pending.compare_exchange(
                        PENDING_IDLE,
                        PENDING_QUEUED,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => {
                            queue.push(work);
                            newly_queued = true;
                            wake_worker = true;
                            break;
                        }
                        Err(_) => continue,
                    }
                }
                PENDING_QUEUED | PENDING_RUNNING_AGAIN => break,
                PENDING_RUNNING => {
                    if queue.len >= MAX_QUEUED_WORK {
                        panic!(
                            "linuxkpi: system_wq full ({} queued); \
                             raise MAX_QUEUED_WORK in linuxkpi/workqueue.rs",
                            MAX_QUEUED_WORK
                        );
                    }
                    match pending.compare_exchange(
                        PENDING_RUNNING,
                        PENDING_RUNNING_AGAIN,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => {
                            queue.push(work);
                            newly_queued = true;
                            // The worker is by definition awake (it is
                            // running this item), so no wake is needed.
                            break;
                        }
                        Err(_) => continue,
                    }
                }
                other => panic!(
                    "linuxkpi: queue_work on work at {work:p} with corrupt \
                     pending={other:#x} (driver must not touch it)"
                ),
            }
        }
    }
    if wake_worker {
        // Released the queue lock first (AGENTS.md §1 data-queue
        // producer pattern): spawn takes FRAME_ALLOCATOR/SCHEDULER,
        // the wake takes SCHEDULER -> IO_WAIT_QUEUE.
        ensure_started();
        crate::tasks::wake_io_waiters(wq_ring_id());
    }
    newly_queued
}

/// `void flush_work(struct work_struct *work)` (workqueue.h) — wait
/// until `work` has finished running. Sleeping operation: parks in
/// 1-tick slices and re-tests the state word (see module docs for
/// the loud-failure guards). Returns immediately if idle.
///
/// # Safety (caller contract, per the header)
/// `work` must address a live work item; the caller must be in
/// process (sleepable) context, never holding a spinlock,
/// `FRAME_ALLOCATOR` or `process.lock()`, and never in IRQ context.
#[unsafe(no_mangle)]
pub extern "C" fn flush_work(work: *mut WorkStruct) {
    require_work(work, "flush_work");
    if !interrupts_enabled() {
        panic!(
            "linuxkpi: flush_work at {work:p} called with interrupts masked \
             (sleeping operation in atomic context; see workqueue.h)"
        );
    }
    let pending = pending_atomic(work);
    // Fast path + spin-guard against a state that can never drain.
    loop {
        match pending.load(Ordering::Acquire) {
            PENDING_IDLE => return,
            PENDING_QUEUED | PENDING_RUNNING | PENDING_RUNNING_AGAIN => {}
            other => panic!(
                "linuxkpi: flush_work on work at {work:p} with corrupt \
                 pending={other:#x} (driver must not touch it)"
            ),
        }
        // Flushing the very item this (worker) thread is running
        // would wait on ourselves forever; fail loudly instead.
        let cur_tid = crate::tasks::current_thread().map(|t| t.lock().id).unwrap_or(0);
        if cur_tid != 0
            && cur_tid == WORKER_TID.load(Ordering::Acquire)
            && CURRENT_WORK.load(Ordering::Acquire) == work as usize
        {
            panic!(
                "linuxkpi: flush_work at {work:p} called from its own handler \
                 on the system_wq worker thread (self-deadlock)"
            );
        }
        // Park one tick, then re-test: spurious/signal wakes just
        // re-enter the loop. Requires a parkable current thread
        // (kernel thread or syscall context) — `block_current_thread`
        // panics if there is none, which is the loud failure we want
        // for a context that cannot sleep.
        let deadline = (crate::time::TICKS.load(Ordering::Relaxed) as u64).saturating_add(1);
        crate::tasks::block_current_thread(crate::tasks::PendingBlock::Sleep { deadline });
    }
}
