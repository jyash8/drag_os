//! LinuxKPI DRM GPU command-submission scheduler (`include/drm/gpu_scheduler.h`).
//!
//! Provides a minimal, real command-submission scheduler foundation for 3D DRM
//! drivers (`vmwgfx`, `i915`/`xe`, `nouveau`):
//! - `DrmSchedFence` with atomic `seqno`, `scheduled`, `signaled`, and `error`.
//! - `DrmSchedEntity` FIFO job queues protected by a leaf `SpinLock`.
//! - `DrmGpuScheduler` draining queued jobs in submission order and invoking
//!   `ops->run_job` and `ops->free_job` outside all locks.
//!
//! # Lock ordering (`AGENTS.md §1`)
//! All entity and scheduler queue locks are leaf `SpinLock`s. They are never
//! held across `run_job`, `timedout_job`, or `free_job` driver callbacks.

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::ffi::{c_char, c_int, c_long, c_void};
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};

use crate::linuxkpi::drm::{EINVAL, ENOMEM};
use crate::linuxkpi::kref::{Kref, kref_get, kref_init, kref_put};
use crate::sync::spinlock::SpinLock;

// Linux `enum drm_sched_priority`.
pub const DRM_SCHED_PRIORITY_KERNEL: u32 = 0;
pub const DRM_SCHED_PRIORITY_HIGH: u32 = 1;
pub const DRM_SCHED_PRIORITY_NORMAL: u32 = 2;
pub const DRM_SCHED_PRIORITY_LOW: u32 = 3;
pub const DRM_SCHED_PRIORITY_COUNT: u32 = 4;

// Linux `enum drm_gpu_sched_stat`.
pub const DRM_GPU_SCHED_STAT_NONE: u32 = 0;
pub const DRM_GPU_SCHED_STAT_NOMINAL: u32 = 1;
pub const DRM_GPU_SCHED_STAT_ENODEV: u32 = 2;

static NEXT_FENCE_CONTEXT: AtomicU64 = AtomicU64::new(1);
static NEXT_JOB_ID: AtomicU64 = AtomicU64::new(1);

/// Mirror of `struct drm_sched_fence` (`include/drm/gpu_scheduler.h`).
#[repr(C)]
pub struct DrmSchedFence {
    pub refcount: Kref,
    pub _pad0: u32,
    pub seqno: u64,
    pub context: u64,
    pub scheduled: AtomicBool,
    pub signaled: AtomicBool,
    pub _pad1: [u8; 2],
    pub error: AtomicI32,
}

// SAFETY: `DrmSchedFence` uses atomic refcount and atomic state fields.
unsafe impl Send for DrmSchedFence {}
unsafe impl Sync for DrmSchedFence {}

/// Mirror of `struct drm_sched_job` (`include/drm/gpu_scheduler.h`).
#[repr(C)]
pub struct DrmSchedJob {
    pub sched: *mut DrmGpuScheduler,
    pub entity: *mut DrmSchedEntity,
    pub s_fence: *mut DrmSchedFence,
    pub id: u64,
    pub credits: u32,
    pub enqueued: AtomicBool,
    pub _pad: [u8; 3],
}

// SAFETY: jobs transfer ownership through leaf-locked FIFO queues.
unsafe impl Send for DrmSchedJob {}
unsafe impl Sync for DrmSchedJob {}

/// Mirror of `struct drm_sched_backend_ops` (`include/drm/gpu_scheduler.h`).
#[repr(C)]
pub struct DrmSchedBackendOps {
    pub run_job: Option<extern "C" fn(*mut DrmSchedJob) -> *mut DrmSchedFence>,
    pub timedout_job: Option<extern "C" fn(*mut DrmSchedJob) -> u32>,
    pub free_job: Option<extern "C" fn(*mut DrmSchedJob)>,
}

/// Opaque FIFO queue owned by a `DrmSchedEntity`.
pub struct EntityQueue {
    jobs: SpinLock<VecDeque<*mut DrmSchedJob>>,
}

// SAFETY: raw job pointers are moved across threads under the leaf SpinLock.
unsafe impl Send for EntityQueue {}
unsafe impl Sync for EntityQueue {}

/// Mirror of `struct drm_sched_entity` (`include/drm/gpu_scheduler.h`).
#[repr(C)]
pub struct DrmSchedEntity {
    pub priority: u32,
    pub stopped: AtomicBool,
    pub _pad: [u8; 3],
    pub last_user: *mut c_void,
    pub rq_sched: *mut DrmGpuScheduler,
    pub queue: *mut EntityQueue,
}

// SAFETY: `queue` uses a leaf SpinLock; `stopped` is atomic.
unsafe impl Send for DrmSchedEntity {}
unsafe impl Sync for DrmSchedEntity {}

/// Opaque scheduler run-queue state owned by a `DrmGpuScheduler`.
pub struct SchedulerState {
    pending: SpinLock<[VecDeque<*mut DrmSchedJob>; DRM_SCHED_PRIORITY_COUNT as usize]>,
    credits_in_flight: AtomicU32,
    completed: AtomicU64,
    active_job: SpinLock<*mut DrmSchedJob>,
}

// SAFETY: raw job pointers are moved under the leaf SpinLocks.
unsafe impl Send for SchedulerState {}
unsafe impl Sync for SchedulerState {}

fn pop_highest_priority(
    queues: &mut [VecDeque<*mut DrmSchedJob>; DRM_SCHED_PRIORITY_COUNT as usize],
) -> Option<*mut DrmSchedJob> {
    for q in queues.iter_mut() {
        if let Some(job) = q.pop_front() {
            return Some(job);
        }
    }
    None
}

/// Mirror of `struct drm_gpu_scheduler` (`include/drm/gpu_scheduler.h`).
#[repr(C)]
pub struct DrmGpuScheduler {
    pub ops: *const DrmSchedBackendOps,
    pub credit_limit: u32,
    pub ready: AtomicBool,
    pub _pad: [u8; 3],
    pub next_seqno: AtomicU64,
    pub context_id: u64,
    pub timeout: c_long,
    pub name: *const c_char,
    pub dev: *mut c_void,
    pub state: *mut SchedulerState,
}

// SAFETY: `state` wraps a leaf SpinLock; `ready` and `next_seqno` are atomic.
unsafe impl Send for DrmGpuScheduler {}
unsafe impl Sync for DrmGpuScheduler {}

// Compile-time layout assertions mirrored by `_Static_assert` in C headers.
const _: () = {
    assert!(core::mem::size_of::<DrmSchedFence>() == 32);
    assert!(core::mem::size_of::<DrmSchedJob>() == 40);
    assert!(core::mem::size_of::<DrmSchedBackendOps>() == 24);
    assert!(core::mem::size_of::<DrmSchedEntity>() == 32);
    assert!(core::mem::size_of::<DrmGpuScheduler>() == 64);
};

#[inline]
fn is_err_ptr(ptr: *mut DrmSchedFence) -> Option<c_int> {
    let addr = ptr as usize;
    if addr >= usize::MAX - 4095 {
        Some(-(addr.wrapping_neg() as c_int))
    } else {
        None
    }
}

extern "C" fn sched_fence_release(kref: *mut Kref) {
    // SAFETY: `refcount` is at offset 0 of `DrmSchedFence`, allocated via `Box::into_raw`.
    unsafe { drop(Box::from_raw(kref as *mut DrmSchedFence)) };
}

fn alloc_sched_fence(context: u64) -> *mut DrmSchedFence {
    let fence = Box::into_raw(Box::new(DrmSchedFence {
        refcount: Kref {
            refcount: AtomicU32::new(0),
        },
        _pad0: 0,
        seqno: 0,
        context,
        scheduled: AtomicBool::new(false),
        signaled: AtomicBool::new(false),
        _pad1: [0; 2],
        error: AtomicI32::new(0),
    }));
    // SAFETY: freshly allocated `DrmSchedFence`.
    unsafe { kref_init(&mut (*fence).refcount) };
    fence
}

/// Increment reference count on a `DrmSchedFence`.
#[unsafe(no_mangle)]
pub extern "C" fn drm_sched_fence_get(fence: *mut DrmSchedFence) -> *mut DrmSchedFence {
    if fence.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: `fence` is live with refcount >= 1.
    unsafe { kref_get(&mut (*fence).refcount) };
    fence
}

/// Drop a reference on a `DrmSchedFence`.
#[unsafe(no_mangle)]
pub extern "C" fn drm_sched_fence_put(fence: *mut DrmSchedFence) {
    if fence.is_null() {
        return;
    }
    // SAFETY: caller owns a reference to `fence`.
    unsafe { kref_put(&mut (*fence).refcount, Some(sched_fence_release)) };
}

/// Query whether a `DrmSchedFence` has been signaled.
#[unsafe(no_mangle)]
pub extern "C" fn drm_sched_fence_is_signaled(fence: *const DrmSchedFence) -> bool {
    if fence.is_null() {
        return true;
    }
    // SAFETY: `fence` is live per caller contract.
    unsafe { (*fence).signaled.load(Ordering::Acquire) }
}

/// Signal a `DrmSchedFence` with an optional error code (0 on success).
#[unsafe(no_mangle)]
pub extern "C" fn drm_sched_fence_signal(fence: *mut DrmSchedFence, error: c_int) {
    if fence.is_null() {
        return;
    }
    // SAFETY: `fence` is live per caller contract.
    unsafe {
        (*fence).error.store(error, Ordering::Release);
        (*fence).signaled.store(true, Ordering::Release);
    }
}

/// Initialise a `DrmGpuScheduler`.
#[unsafe(no_mangle)]
pub extern "C" fn drm_sched_init(
    sched: *mut DrmGpuScheduler,
    ops: *const DrmSchedBackendOps,
    _num_rqs: u32,
    credit_limit: u32,
    _hang_limit: u32,
    timeout: c_long,
    _score: *mut c_void,
    name: *const c_char,
    dev: *mut c_void,
) -> c_int {
    if sched.is_null() || ops.is_null() {
        return -EINVAL;
    }
    let state = Box::into_raw(Box::new(SchedulerState {
        pending: SpinLock::named(
            "KPI_DRM_SCHED_PENDING",
            [
                VecDeque::new(),
                VecDeque::new(),
                VecDeque::new(),
                VecDeque::new(),
            ],
        ),
        credits_in_flight: AtomicU32::new(0),
        completed: AtomicU64::new(0),
        active_job: SpinLock::named("KPI_DRM_SCHED_ACTIVE", core::ptr::null_mut()),
    }));
    // SAFETY: caller provides writable `sched`.
    unsafe {
        core::ptr::write(
            sched,
            DrmGpuScheduler {
                ops,
                credit_limit: credit_limit.max(1),
                ready: AtomicBool::new(true),
                _pad: [0; 3],
                next_seqno: AtomicU64::new(1),
                context_id: NEXT_FENCE_CONTEXT.fetch_add(1, Ordering::Relaxed),
                timeout,
                name,
                dev,
                state,
            },
        );
    }
    0
}

/// Tear down a `DrmGpuScheduler` and drain any pending jobs.
#[unsafe(no_mangle)]
pub extern "C" fn drm_sched_fini(sched: *mut DrmGpuScheduler) {
    if sched.is_null() {
        return;
    }
    // SAFETY: caller ensures no new submissions race with fini.
    let (state, ops) = unsafe {
        (*sched).ready.store(false, Ordering::Release);
        let st = (*sched).state;
        (*sched).state = core::ptr::null_mut();
        (st, (*sched).ops)
    };
    if state.is_null() {
        return;
    }
    // SAFETY: `state` was allocated with `Box::into_raw` in `drm_sched_init`.
    let pending: Vec<*mut DrmSchedJob> = unsafe {
        let mut queues = (*state).pending.lock();
        let mut drained = Vec::new();
        for q in queues.iter_mut() {
            drained.extend(q.drain(..));
        }
        drained
    };
    let free_cb = if !ops.is_null() {
        unsafe { (*ops).free_job }
    } else {
        None
    };
    for job in pending {
        if !job.is_null() {
            let sf = unsafe { (*job).s_fence };
            drm_sched_fence_signal(sf, -125); // -ECANCELED
            if let Some(cb) = free_cb {
                cb(job);
            }
        }
    }
    unsafe { drop(Box::from_raw(state)) };
}

/// Initialise a `DrmSchedEntity` bound to the first scheduler in `sched_list`.
#[unsafe(no_mangle)]
pub extern "C" fn drm_sched_entity_init(
    entity: *mut DrmSchedEntity,
    priority: u32,
    sched_list: *const *mut DrmGpuScheduler,
    num_sched_list: u32,
    _guilty: *mut AtomicI32,
) -> c_int {
    if entity.is_null() || priority >= DRM_SCHED_PRIORITY_COUNT {
        return -EINVAL;
    }
    let chosen = if !sched_list.is_null() && num_sched_list > 0 {
        // SAFETY: caller guarantees `sched_list` has `num_sched_list` entries.
        unsafe { *sched_list }
    } else {
        core::ptr::null_mut()
    };
    let queue = Box::into_raw(Box::new(EntityQueue {
        jobs: SpinLock::named("KPI_DRM_SCHED_ENTITY", VecDeque::new()),
    }));
    // SAFETY: caller provides writable `entity`.
    unsafe {
        core::ptr::write(
            entity,
            DrmSchedEntity {
                priority,
                stopped: AtomicBool::new(false),
                _pad: [0; 3],
                last_user: core::ptr::null_mut(),
                rq_sched: chosen,
                queue,
            },
        );
    }
    0
}

/// Destroy a `DrmSchedEntity` and cancel any queued jobs.
#[unsafe(no_mangle)]
pub extern "C" fn drm_sched_entity_destroy(entity: *mut DrmSchedEntity) {
    if entity.is_null() {
        return;
    }
    // SAFETY: caller ensures entity is no longer used concurrently.
    let (queue, sched) = unsafe {
        (*entity).stopped.store(true, Ordering::Release);
        let q = (*entity).queue;
        (*entity).queue = core::ptr::null_mut();
        (q, (*entity).rq_sched)
    };
    if queue.is_null() {
        return;
    }
    let leftover: Vec<*mut DrmSchedJob> = unsafe { (*queue).jobs.lock().drain(..).collect() };
    let free_cb = if !sched.is_null() {
        unsafe {
            let ops = (*sched).ops;
            if !ops.is_null() { (*ops).free_job } else { None }
        }
    } else {
        None
    };
    for job in leftover {
        if !job.is_null() {
            let sf = unsafe { (*job).s_fence };
            drm_sched_fence_signal(sf, -125); // -ECANCELED
            if let Some(cb) = free_cb {
                cb(job);
            }
        }
    }
    // SAFETY: `queue` was allocated with `Box::into_raw`.
    unsafe { drop(Box::from_raw(queue)) };
}

/// Initialise a `DrmSchedJob` attached to `entity`.
#[unsafe(no_mangle)]
pub extern "C" fn drm_sched_job_init(
    job: *mut DrmSchedJob,
    entity: *mut DrmSchedEntity,
    credits: u32,
    _owner: *mut c_void,
) -> c_int {
    if job.is_null() || entity.is_null() {
        return -EINVAL;
    }
    // SAFETY: caller provides live `entity`.
    let sched = unsafe { (*entity).rq_sched };
    let ctx = if !sched.is_null() {
        unsafe { (*sched).context_id }
    } else {
        0
    };
    let fence = alloc_sched_fence(ctx);
    if fence.is_null() {
        return -ENOMEM;
    }
    // SAFETY: caller provides writable `job`.
    unsafe {
        core::ptr::write(
            job,
            DrmSchedJob {
                sched,
                entity,
                s_fence: fence,
                id: NEXT_JOB_ID.fetch_add(1, Ordering::Relaxed),
                credits: credits.max(1),
                enqueued: AtomicBool::new(false),
                _pad: [0; 3],
            },
        );
    }
    0
}

/// Arm a `DrmSchedJob`'s fence sequence number before submission.
#[unsafe(no_mangle)]
pub extern "C" fn drm_sched_job_arm(job: *mut DrmSchedJob) {
    if job.is_null() {
        return;
    }
    // SAFETY: caller provides live `job`.
    let (sched, sf) = unsafe { ((*job).sched, (*job).s_fence) };
    if sf.is_null() {
        return;
    }
    let seqno = if !sched.is_null() {
        unsafe { (*sched).next_seqno.fetch_add(1, Ordering::Relaxed) }
    } else {
        NEXT_JOB_ID.fetch_add(1, Ordering::Relaxed)
    };
    unsafe {
        (*sf).seqno = seqno;
        (*sf).scheduled.store(true, Ordering::Release);
    }
}

/// Release resources associated with an unsubmitted or failed `DrmSchedJob`.
#[unsafe(no_mangle)]
pub extern "C" fn drm_sched_job_cleanup(job: *mut DrmSchedJob) {
    if job.is_null() {
        return;
    }
    // SAFETY: caller owns `job` during cleanup.
    let sf = unsafe {
        let f = (*job).s_fence;
        (*job).s_fence = core::ptr::null_mut();
        f
    };
    if !sf.is_null() {
        drm_sched_fence_put(sf);
    }
}

/// Execute a single `job` on `sched` with no locks held across driver callbacks.
#[unsafe(no_mangle)]
pub extern "C" fn drm_sched_process_job(sched: *mut DrmGpuScheduler, job: *mut DrmSchedJob) {
    if sched.is_null() || job.is_null() {
        return;
    }
    // SAFETY: caller ensures `sched` and `job` remain valid for the duration of dispatch.
    let (ops, sf, credits) = unsafe { ((*sched).ops, (*job).s_fence, (*job).credits) };
    let (run_cb, free_cb) = if !ops.is_null() {
        unsafe { ((*ops).run_job, (*ops).free_job) }
    } else {
        (None, None)
    };

    if let Some(st) = unsafe { (*sched).state.as_ref() } {
        st.credits_in_flight.fetch_add(credits, Ordering::AcqRel);
        *st.active_job.lock() = job;
    }

    let mut err: c_int = 0;
    if let Some(run) = run_cb {
        let hw_fence = run(job);
        if let Some(e) = is_err_ptr(hw_fence) {
            err = e;
        } else if !hw_fence.is_null() && hw_fence != sf {
            drm_sched_fence_signal(hw_fence, 0);
            drm_sched_fence_put(hw_fence);
        }
    }
    drm_sched_fence_signal(sf, err);

    if let Some(st) = unsafe { (*sched).state.as_ref() } {
        {
            let mut active = st.active_job.lock();
            if *active == job {
                *active = core::ptr::null_mut();
            }
        }
        let _ = st
            .credits_in_flight
            .try_update(Ordering::AcqRel, Ordering::Acquire, |c| {
                Some(c.saturating_sub(credits))
            });
        st.completed.fetch_add(1, Ordering::Relaxed);
    }
    if let Some(free) = free_cb {
        free(job);
    }
}

/// Check if an active job on `sched` has timed out and invoke `ops->timedout_job`
/// outside all locks.
#[unsafe(no_mangle)]
pub extern "C" fn drm_sched_check_timeout(sched: *mut DrmGpuScheduler) -> u32 {
    if sched.is_null() {
        return DRM_GPU_SCHED_STAT_NONE;
    }
    let (state, ops) = unsafe { ((*sched).state, (*sched).ops) };
    if state.is_null() || ops.is_null() {
        return DRM_GPU_SCHED_STAT_NONE;
    }
    let active = unsafe { *(*state).active_job.lock() };
    if active.is_null() {
        return DRM_GPU_SCHED_STAT_NONE;
    }
    let timedout_cb = unsafe { (*ops).timedout_job };
    if let Some(cb) = timedout_cb {
        return cb(active);
    }
    DRM_GPU_SCHED_STAT_NOMINAL
}

/// Push an armed `DrmSchedJob` onto its entity queue and drain the scheduler.
#[unsafe(no_mangle)]
pub extern "C" fn drm_sched_entity_push_job(job: *mut DrmSchedJob) {
    if job.is_null() {
        return;
    }
    // SAFETY: caller provides a live, armed `job`.
    let (entity, sched, sf) = unsafe { ((*job).entity, (*job).sched, (*job).s_fence) };
    if entity.is_null() || sched.is_null() {
        drm_sched_fence_signal(sf, -EINVAL);
        return;
    }
    let stopped = unsafe { (*entity).stopped.load(Ordering::Acquire) };
    let ready = unsafe { (*sched).ready.load(Ordering::Acquire) };
    if stopped || !ready {
        drm_sched_fence_signal(sf, -125); // -ECANCELED
        return;
    }
    if !sf.is_null() && unsafe { !(*sf).scheduled.load(Ordering::Acquire) } {
        drm_sched_job_arm(job);
    }
    unsafe { (*job).enqueued.store(true, Ordering::Release) };

    // Enqueue under entity leaf lock, then transfer to scheduler pending queue.
    let entity_q = unsafe { (*entity).queue };
    if !entity_q.is_null() {
        unsafe { (*entity_q).jobs.lock().push_back(job) };
    }
    let prio = (unsafe { (*entity).priority } as usize).min(DRM_SCHED_PRIORITY_COUNT as usize - 1);
    let sched_state = unsafe { (*sched).state };
    if !sched_state.is_null() {
        if !entity_q.is_null() {
            let drained: Vec<*mut DrmSchedJob> =
                unsafe { (*entity_q).jobs.lock().drain(..).collect() };
            let mut pending = unsafe { (*sched_state).pending.lock() };
            for j in drained {
                pending[prio].push_back(j);
            }
        } else {
            unsafe { (*sched_state).pending.lock()[prio].push_back(job) };
        }
    }

    // Drain scheduler priority queues (KERNEL > HIGH > NORMAL > LOW) with no
    // lock held across `run_job` / `free_job`.
    loop {
        let next = if !sched_state.is_null() {
            let mut queues = unsafe { (*sched_state).pending.lock() };
            pop_highest_priority(&mut queues)
        } else {
            None
        };
        let Some(j) = next else {
            break;
        };
        drm_sched_process_job(sched, j);
    }
}
