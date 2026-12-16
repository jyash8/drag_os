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
//! - Two queues exist: `system_wq` (driver work) and a kernel-private NAPI
//!   poll queue (`NAPI_QUEUE`, used by `linuxkpi/napi.rs`). The NAPI queue
//!   is separate because a driver work item may wait for `napi_disable()`
//!   while a poll is queued; on one single-threaded worker that wait would
//!   deadlock (the poll could never run). Two workers make the wait
//!   equivalent to Linux's softirq-vs-process-context relationship. The
//!   header declares no queue allocator, so `queue_work` on any other
//!   queue pointer panics: there is no honest way to run work on a queue
//!   this skeleton cannot represent yet.
//! - Each queue is a fixed-capacity ring (no allocation, so
//!   `queue_work` stays usable from IRQ/timer callbacks after the
//!   worker exists). Overflow panics before any state changes;
//!   raise `MAX_QUEUED_WORK` if a driver set needs more.
//! - The first `queue_work` lazily spawns that queue's worker, which takes
//!   `FRAME_ALLOCATOR` (kernel stacks) and `SCHEDULER` (enqueue) —
//!   so the first call must follow kernel init (driver probe context
//!   qualifies) and must not hold `FRAME_ALLOCATOR`, `mm_lock` or
//!   `process.lock()` (AGENTS.md §1 corollary). Later calls from IRQ
//!   context only take the leaf queue lock plus the §1 wake path.
//!   `ensure_started()` (and `ensure_napi_started()` for the poll queue)
//!   is exposed so the parent may pre-spawn the worker during init from
//!   a sleepable context (optional).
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

/// NAPI poll queue: kernel-private second worker so a driver work item
/// (e.g. the e1000 reset task) can wait for `napi_disable()` while a poll
/// is queued without deadlocking against a single-threaded worker.
/// Filled only by `linuxkpi/napi.rs` through [`queue_napi_work`].
static NAPI_QUEUE: SpinLock<WorkQueueState> =
    SpinLock::named("KPI_NAPI_WQ", WorkQueueState::new());

static WORKER_STARTED: AtomicBool = AtomicBool::new(false);
static NAPI_WORKER_STARTED: AtomicBool = AtomicBool::new(false);
static WORKER_TID: AtomicU64 = AtomicU64::new(0);
static NAPI_WORKER_TID: AtomicU64 = AtomicU64::new(0);
/// Work item the worker is currently inside the handler for (0 = none),
/// for the self-flush panic in `flush_work`.
static CURRENT_WORK: AtomicUsize = AtomicUsize::new(0);
static NAPI_CURRENT_WORK: AtomicUsize = AtomicUsize::new(0);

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

/// IoWait ring key for the NAPI poll queue (same rule).
fn napi_ring_id() -> u64 {
    core::ptr::addr_of!(NAPI_QUEUE) as usize as u64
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

/// Pre-spawn the NAPI poll worker. Same context contract as
/// [`ensure_started`]; called from `netif_napi_add` in probe context so a
/// later `napi_schedule` from hardirq context never spawns a thread there.
pub fn ensure_napi_started() {
    if NAPI_WORKER_STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    let tid = crate::tasks::kthread_spawn(napi_worker_main, 0);
    NAPI_WORKER_TID.store(tid, Ordering::Release);
}

/// True when the current thread is the NAPI poll worker. `napi_disable`
/// must never wait there (the poll it waits for runs on this same
/// thread); it fails loudly instead of parking forever.
pub fn on_napi_worker() -> bool {
    let tid = crate::tasks::current_thread().map(|t| t.lock().id).unwrap_or(0);
    tid != 0 && tid == NAPI_WORKER_TID.load(Ordering::Acquire)
}

fn worker_main(_arg: u64) -> ! {
    worker_loop(&QUEUE, wq_ring_id(), &WORKER_TID, &CURRENT_WORK)
}

fn napi_worker_main(_arg: u64) -> ! {
    worker_loop(
        &NAPI_QUEUE,
        napi_ring_id(),
        &NAPI_WORKER_TID,
        &NAPI_CURRENT_WORK,
    )
}

/// One worker thread: pop-and-run from `queue`, park on `ring_id` when
/// empty. `tid_slot`/`current` are this worker's own bookkeeping words
/// (self-flush detection in `flush_work`).
fn worker_loop(
    queue: &'static SpinLock<WorkQueueState>,
    ring_id: u64,
    tid_slot: &'static AtomicU64,
    current: &'static AtomicUsize,
) -> ! {
    if let Some(t) = crate::tasks::current_thread() {
        tid_slot.store(t.lock().id, Ordering::Release);
    }
    loop {
        let work = queue.lock().pop();
        match work {
            Some(work) => run_one(work, current),
            None => {
                crate::tasks::block_current_thread(crate::tasks::PendingBlock::IoWait {
                    ring_id,
                });
            }
        }
    }
}

fn run_one(work: *mut WorkStruct, current: &AtomicUsize) {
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
    current.store(work as usize, Ordering::Release);
    // `func` was re-read from the live work item above; the handler
    // contract (INIT_WORK before queueing, item lives until flush/
    // completion per the header) makes this call sound. The queue
    // lock is not held here, so the handler may sleep, queue more
    // work (including this item), and take driver locks.
    func(work);
    current.store(0, Ordering::Release);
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
    queue_on(&QUEUE, wq_ring_id(), work, ensure_started)
}

/// Enqueue a NAPI poll work item on the kernel-private poll queue (see
/// module docs). Same state machine and IRQ-safety as `queue_work`; used
/// by `linuxkpi/napi.rs` only, whose caller pre-spawns the worker through
/// [`ensure_napi_started`] in `netif_napi_add` (probe context).
pub fn queue_napi_work(work: *mut WorkStruct) {
    require_work(work, "queue_napi_work");
    if work_func(work).is_none() {
        panic!(
            "linuxkpi: queue_napi_work on work at {work:p} with NULL handler (INIT_WORK not called?)"
        );
    }
    queue_on(&NAPI_QUEUE, napi_ring_id(), work, ensure_napi_started);
}

/// Shared enqueue state machine for one queue (`pending` transitions in
/// the module docs): CAS under the leaf queue lock, then - after releasing
/// it - pre-spawn the worker and wake it on its ring id (AGENTS.md §1
/// data-queue producer pattern).
fn queue_on(
    queue_lock: &'static SpinLock<WorkQueueState>,
    ring_id: u64,
    work: *mut WorkStruct,
    start: fn(),
) -> bool {
    let pending = pending_atomic(work);
    let mut newly_queued = false;
    let mut wake_worker = false;
    {
        let mut queue = queue_lock.lock();
        // The CAS loop and the push run under the queue lock so the
        // capacity check and the enqueue are one atomic step; the
        // lock is a leaf (innermost, AGENTS.md §1) and is released
        // before the spawn/wake below.
        loop {
            match pending.load(Ordering::Acquire) {
                PENDING_IDLE => {
                    if queue.len >= MAX_QUEUED_WORK {
                        panic!(
                            "linuxkpi: work queue full ({} queued); \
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
                            "linuxkpi: work queue full ({} queued); \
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
        start();
        crate::tasks::wake_io_waiters(ring_id);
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
            && ((cur_tid == WORKER_TID.load(Ordering::Acquire)
                && CURRENT_WORK.load(Ordering::Acquire) == work as usize)
                || (cur_tid == NAPI_WORKER_TID.load(Ordering::Acquire)
                    && NAPI_CURRENT_WORK.load(Ordering::Acquire) == work as usize))
        {
            panic!(
                "linuxkpi: flush_work at {work:p} called from its own handler \
                 on a KPI workqueue worker thread (self-deadlock)"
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

// ---------------------------------------------------------------------------
// Delayed work and cancellation (the driver-facing names the C e1000 links:
// schedule_delayed_work / cancel_delayed_work_sync / cancel_work_sync).
//
// `struct delayed_work` is defined in the e1000 adapter header as
// `{ struct work_struct work; struct timer_list timer; struct workqueue_struct
// *wq; int cpu; }`. The embedded timer carries the driver's deferral: the KPI
// timer registry (timer.rs) fires it from the tick, and its callback queues the
// embedded work on this queue. The mirror below pins that layout.
// ---------------------------------------------------------------------------

use super::timer::{TimerList, del_timer, mod_timer, timer_setup};

/// Mirror of the adapter's `struct delayed_work` (e1000_kpi_ext.h),
/// field-for-field. Only `work` and `timer` are touched here (`wq`/`cpu` are
/// the driver's, and `system_wq` is the only queue this KPI runs).
#[repr(C)]
pub struct DelayedWork {
    pub work: WorkStruct,
    pub timer: TimerList,
    pub wq: *mut WorkqueueStruct,
    pub cpu: core::ffi::c_int,
}

const _: () = {
    assert!(core::mem::size_of::<DelayedWork>() == 64);
    assert!(core::mem::align_of::<DelayedWork>() == 8);
    assert!(core::mem::offset_of!(DelayedWork, work) == 0);
    assert!(core::mem::offset_of!(DelayedWork, timer) == 16);
    assert!(core::mem::offset_of!(DelayedWork, wq) == 48);
    assert!(core::mem::offset_of!(DelayedWork, cpu) == 56);
};

/// Current `jiffies` value (the tick counter timer.rs owns).
fn jiffies_now() -> u64 {
    // SAFETY: `jiffies` is a single u64 static; addr_of! avoids a static-mut
    // reference under edition 2024, and a plain read is atomic on x86_64.
    unsafe { core::ptr::addr_of!(super::timer::jiffies).read() }
}

/// Timer callback for the embedded timer: `dwork` was stored in
/// `timer->data` when the timer was armed; queue its work item.
extern "C" fn delayed_work_timer_fn(timer: *mut TimerList) {
    if timer.is_null() {
        return;
    }
    // SAFETY: the tick hands us an armed timer owned by a live delayed_work
    // (armed only by schedule_delayed_work, which stores the owner pointer);
    // scalar field read.
    let dwork = unsafe { core::ptr::addr_of!((*timer).data).read() } as *mut DelayedWork;
    if dwork.is_null() {
        return;
    }
    // SAFETY: `dwork` is the live delayed_work whose timer fired.
    let work = unsafe { core::ptr::addr_of_mut!((*dwork).work) };
    // IRQ context: the worker was pre-spawned by schedule_delayed_work (or
    // the driver's napi add) before the timer could fire (see module docs
    // of queue_work for the IRQ-safe contract).
    queue_work(core::ptr::addr_of_mut!(SYSTEM_WQ_STORAGE), work);
}

/// `bool schedule_delayed_work(struct delayed_work *dwork, unsigned long
/// delay)` (workqueue.h) - run `dwork->work` after `delay` jiffies. Returns
/// false when the work was already pending (the timer is armed or the work
/// queued), true when newly scheduled. `delay == 0` queues immediately, as
/// Linux does.
///
/// # Safety (caller contract, per the header)
/// `dwork` must be a live delayed_work initialised with INIT_DELAYED_WORK
/// (which zeroes the embedded timer) and must outlive the armed delay;
/// call from process context (the first arm may spawn the worker thread).
#[unsafe(no_mangle)]
pub extern "C" fn schedule_delayed_work(dwork: *mut DelayedWork, delay: u64) -> bool {
    if dwork.is_null() {
        panic!("linuxkpi: schedule_delayed_work(NULL)");
    }
    // SAFETY: live delayed_work per the contract; scalar field addresses.
    let (work, timer) = unsafe {
        (
            core::ptr::addr_of_mut!((*dwork).work),
            core::ptr::addr_of_mut!((*dwork).timer),
        )
    };
    if delay == 0 {
        return queue_work(core::ptr::addr_of_mut!(SYSTEM_WQ_STORAGE), work);
    }
    // Already pending: Linux returns false and leaves the timer alone.
    if del_timer(timer) != 0 {
        return false;
    }
    // Pre-spawn: the timer may fire in IRQ context, where lazily spawning
    // the worker would take FRAME_ALLOCATOR/SCHEDULER illegally.
    ensure_started();
    timer_setup(timer, Some(delayed_work_timer_fn), 0);
    // SAFETY: live timer owned above; armed only after this write, and the
    // tick reads `data` only for armed timers (timer.rs contract).
    unsafe { core::ptr::addr_of_mut!((*timer).data).write(dwork as u64) };
    mod_timer(timer, jiffies_now().saturating_add(delay));
    true
}

/// `bool cancel_delayed_work_sync(struct delayed_work *dwork)`
/// (workqueue.h) - cancel the pending delay and wait for the work to
/// finish. Returns true when it was pending. Sleeping operation (same
/// context rules as `flush_work`).
///
/// # Safety (caller contract, per the header)
/// `dwork` must be a live delayed_work not concurrently rescheduled;
/// process context, no spinlocks held.
#[unsafe(no_mangle)]
pub extern "C" fn cancel_delayed_work_sync(dwork: *mut DelayedWork) -> bool {
    if dwork.is_null() {
        panic!("linuxkpi: cancel_delayed_work_sync(NULL)");
    }
    // SAFETY: live delayed_work per the contract; scalar field addresses.
    let (work, timer) = unsafe {
        (
            core::ptr::addr_of_mut!((*dwork).work),
            core::ptr::addr_of_mut!((*dwork).timer),
        )
    };
    let timer_pending = del_timer(timer) != 0;
    let work_pending = pending_atomic(work).load(Ordering::Acquire) != PENDING_IDLE;
    flush_work(work);
    timer_pending || work_pending
}

/// `bool cancel_work_sync(struct work_struct *work)` (workqueue.h) -
/// wait for `work` to finish; returns true when it was pending. Same
/// sleeping contract as `flush_work`.
///
/// # Safety (caller contract, per the header)
/// `work` must be a live work item; process context, no spinlocks held.
#[unsafe(no_mangle)]
pub extern "C" fn cancel_work_sync(work: *mut WorkStruct) -> bool {
    require_work(work, "cancel_work_sync");
    let was_pending = pending_atomic(work).load(Ordering::Acquire) != PENDING_IDLE;
    flush_work(work);
    was_pending
}
