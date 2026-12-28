//! LinuxKPI `dma_fence` and `dma_resv` primitives (`include/linux/dma-fence.h`,
//! `include/linux/dma-resv.h`).
//!
//! Provides real reference-counted GPU synchronization fences with callback
//! dispatch and reservation objects (`DmaResv`) tracking write/read/kernel
//! fences for TTM buffer objects and `drm_sched` jobs.
//!
//! # Lock ordering (`AGENTS.md §1`)
//! All fence callback lists and `DmaResv` fence lists are protected by leaf
//! `SpinLock`s. Callbacks and `release` hooks are always invoked after
//! dropping the lock.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::ffi::{c_char, c_int, c_long, c_void};
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};

use crate::linuxkpi::drm::{EINVAL, ENOMEM};
use crate::linuxkpi::kref::{Kref, kref_get, kref_init, kref_put};
use crate::sync::spinlock::SpinLock;

pub const ENOENT: c_int = 2;
pub const ETIMEDOUT: c_int = 110;

// `enum dma_fence_flag_bits`
pub const DMA_FENCE_FLAG_SIGNALED_BIT: u64 = 1 << 0;
pub const DMA_FENCE_FLAG_TIMESTAMP_BIT: u64 = 1 << 1;
pub const DMA_FENCE_FLAG_ENABLE_SIGNAL_BIT: u64 = 1 << 2;

// `enum dma_resv_usage`
pub const DMA_RESV_USAGE_KERNEL: u32 = 0;
pub const DMA_RESV_USAGE_WRITE: u32 = 1;
pub const DMA_RESV_USAGE_READ: u32 = 2;
pub const DMA_RESV_USAGE_BOOKKEEP: u32 = 3;

static NEXT_FENCE_CONTEXT: AtomicU64 = AtomicU64::new(1);

/// Callback signature invoked when a `DmaFence` signals.
pub type DmaFenceFuncT = extern "C" fn(*mut DmaFence, *mut DmaFenceCb);

/// Mirror of `struct dma_fence_cb` (`include/linux/dma-fence.h`).
#[repr(C)]
pub struct DmaFenceCb {
    pub func: Option<DmaFenceFuncT>,
    pub next: *mut DmaFenceCb,
    pub node: [*mut c_void; 2],
}

// SAFETY: callback nodes are owned by the caller or guarded by a fence leaf lock.
unsafe impl Send for DmaFenceCb {}
unsafe impl Sync for DmaFenceCb {}

/// Mirror of `struct dma_fence_ops` (`include/linux/dma-fence.h`).
#[repr(C)]
pub struct DmaFenceOps {
    pub get_driver_name: Option<extern "C" fn(*mut DmaFence) -> *const c_char>,
    pub get_timeline_name: Option<extern "C" fn(*mut DmaFence) -> *const c_char>,
    pub enable_signaling: Option<extern "C" fn(*mut DmaFence) -> bool>,
    pub signaled: Option<extern "C" fn(*mut DmaFence) -> bool>,
    pub wait: Option<extern "C" fn(*mut DmaFence, bool, c_long) -> c_long>,
    pub release: Option<extern "C" fn(*mut DmaFence)>,
}

/// Opaque callback list backing a `DmaFence`.
pub struct DmaFenceCbList {
    cbs: SpinLock<Vec<*mut DmaFenceCb>>,
}

// SAFETY: raw callback pointers are transferred under the leaf SpinLock.
unsafe impl Send for DmaFenceCbList {}
unsafe impl Sync for DmaFenceCbList {}

/// Mirror of `struct dma_fence` (`include/linux/dma-fence.h`).
#[repr(C)]
pub struct DmaFence {
    pub refcount: Kref,
    pub _pad0: u32,
    pub ops: *const DmaFenceOps,
    pub context: u64,
    pub seqno: u64,
    pub flags: AtomicU64,
    pub timestamp_ns: AtomicU64,
    pub error: AtomicI32,
    pub _pad1: u32,
    pub cb_list: *mut DmaFenceCbList,
    pub lock: *mut core::ffi::c_void,
}

// SAFETY: `DmaFence` uses atomic refcount/flags/error and a leaf-locked cb list.
unsafe impl Send for DmaFence {}
unsafe impl Sync for DmaFence {}

/// Opaque fence vector backing a `DmaResv`.
pub struct DmaResvState {
    entries: SpinLock<Vec<ResvEntry>>,
    /// Cooperative reservation lock held across C driver critical sections
    /// (atomic flag rather than `SpinLock` so interrupts remain enabled per
    /// `AGENTS.md §2`).
    locked: AtomicBool,
}

struct ResvEntry {
    fence: *mut DmaFence,
    usage: u32,
}

// SAFETY: each entry owns one `dma_fence_get` reference under the leaf SpinLock.
unsafe impl Send for ResvEntry {}
unsafe impl Sync for ResvEntry {}

/// Mirror of `struct dma_resv` (`include/linux/dma-resv.h`).
#[repr(C)]
pub struct DmaResv {
    pub seq: AtomicU64,
    pub state: *mut DmaResvState,
}

// SAFETY: `state` wraps a leaf `SpinLock`; `seq` is atomic.
unsafe impl Send for DmaResv {}
unsafe impl Sync for DmaResv {}

// Compile-time layout assertions mirrored by `_Static_assert` in C headers.
const _: () = {
    assert!(core::mem::size_of::<DmaFenceCb>() == 32);
    assert!(core::mem::size_of::<DmaFenceOps>() == 48);
    assert!(core::mem::size_of::<DmaFence>() == 72);
    assert!(core::mem::size_of::<DmaResv>() == 16);
};

/// Allocate a globally unique fence timeline context ID.
#[unsafe(no_mangle)]
pub extern "C" fn dma_fence_context_alloc(num: u32) -> u64 {
    let n = (num.max(1)) as u64;
    NEXT_FENCE_CONTEXT.fetch_add(n, Ordering::Relaxed)
}

extern "C" fn dma_fence_kref_release(kref: *mut Kref) {
    // SAFETY: `refcount` is at offset 0 of `DmaFence`.
    let fence = kref as *mut DmaFence;
    let (cb_list, release_cb) = unsafe {
        let list = (*fence).cb_list;
        (*fence).cb_list = core::ptr::null_mut();
        let rel = if !(*fence).ops.is_null() {
            (*(*fence).ops).release
        } else {
            None
        };
        (list, rel)
    };
    if !cb_list.is_null() {
        // SAFETY: `cb_list` was allocated with `Box::into_raw` in `dma_fence_init`.
        unsafe { drop(Box::from_raw(cb_list)) };
    }
    if let Some(rel) = release_cb {
        rel(fence);
    }
}

/// Initialise a caller-allocated `DmaFence` with refcount 1.
#[unsafe(no_mangle)]
pub extern "C" fn dma_fence_init(
    fence: *mut DmaFence,
    ops: *const DmaFenceOps,
    lock: *mut core::ffi::c_void,
    context: u64,
    seqno: u64,
) {
    if fence.is_null() {
        return;
    }
    let cb_list = Box::into_raw(Box::new(DmaFenceCbList {
        cbs: SpinLock::named("KPI_DMA_FENCE_CBS", Vec::new()),
    }));
    // SAFETY: caller provides writable uninitialised `fence`.
    unsafe {
        core::ptr::write(
            fence,
            DmaFence {
                refcount: Kref {
                    refcount: AtomicU32::new(0),
                },
                _pad0: 0,
                ops,
                context,
                seqno,
                flags: AtomicU64::new(0),
                timestamp_ns: AtomicU64::new(0),
                error: AtomicI32::new(0),
                _pad1: 0,
                cb_list,
                lock,
            },
        );
        kref_init(&mut (*fence).refcount);
    }
}

/// Increment reference count on `fence`.
#[unsafe(no_mangle)]
pub extern "C" fn dma_fence_get(fence: *mut DmaFence) -> *mut DmaFence {
    if fence.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: `fence` is live with refcount >= 1.
    unsafe { kref_get(&mut (*fence).refcount) };
    fence
}

/// Drop a reference on `fence`.
#[unsafe(no_mangle)]
pub extern "C" fn dma_fence_put(fence: *mut DmaFence) {
    if fence.is_null() {
        return;
    }
    // SAFETY: caller owns one reference to `fence`.
    unsafe { kref_put(&mut (*fence).refcount, Some(dma_fence_kref_release)) };
}

/// Record an error status on an unsignaled `fence`.
#[unsafe(no_mangle)]
pub extern "C" fn dma_fence_set_error(fence: *mut DmaFence, error: c_int) {
    if fence.is_null() {
        return;
    }
    // SAFETY: `fence` is live per caller contract.
    unsafe { (*fence).error.store(error, Ordering::Release) };
}

/// Query whether `fence` has been signaled (checks `ops->signaled` if present).
#[unsafe(no_mangle)]
pub extern "C" fn dma_fence_is_signaled(fence: *mut DmaFence) -> bool {
    if fence.is_null() {
        return true;
    }
    // SAFETY: `fence` is live per caller contract.
    let flags = unsafe { (*fence).flags.load(Ordering::Acquire) };
    if (flags & DMA_FENCE_FLAG_SIGNALED_BIT) != 0 {
        return true;
    }
    let signaled_cb = unsafe {
        if !(*fence).ops.is_null() {
            (*(*fence).ops).signaled
        } else {
            None
        }
    };
    if let Some(cb) = signaled_cb {
        if cb(fence) {
            let _ = dma_fence_signal(fence);
            return true;
        }
    }
    false
}

/// Signal `fence` and invoke all registered callbacks outside the leaf lock.
#[unsafe(no_mangle)]
pub extern "C" fn dma_fence_signal(fence: *mut DmaFence) -> c_int {
    if fence.is_null() {
        return -EINVAL;
    }
    // SAFETY: `fence` is live per caller contract.
    let prev = unsafe {
        (*fence)
            .flags
            .fetch_or(DMA_FENCE_FLAG_SIGNALED_BIT | DMA_FENCE_FLAG_TIMESTAMP_BIT, Ordering::AcqRel)
    };
    if (prev & DMA_FENCE_FLAG_SIGNALED_BIT) != 0 {
        return -EINVAL;
    }
    let cbs: Vec<*mut DmaFenceCb> = unsafe {
        if !(*fence).cb_list.is_null() {
            (*(*fence).cb_list).cbs.lock().drain(..).collect()
        } else {
            Vec::new()
        }
    };
    for cb_ptr in cbs {
        if !cb_ptr.is_null() {
            // SAFETY: callback pointer remains valid until invoked or removed.
            if let Some(func) = unsafe { (*cb_ptr).func } {
                func(fence, cb_ptr);
            }
        }
    }
    0
}

/// Register a callback to be invoked when `fence` signals.
///
/// Returns `-ENOENT` if the fence is already signaled (matching Linux semantics).
#[unsafe(no_mangle)]
pub extern "C" fn dma_fence_add_callback(
    fence: *mut DmaFence,
    cb: *mut DmaFenceCb,
    func: Option<DmaFenceFuncT>,
) -> c_int {
    if fence.is_null() || cb.is_null() || func.is_none() {
        return -EINVAL;
    }
    if dma_fence_is_signaled(fence) {
        return -ENOENT;
    }
    // SAFETY: caller owns `cb` until signaled or removed.
    unsafe {
        (*cb).func = func;
        (*cb).next = core::ptr::null_mut();
    }
    let list = unsafe { (*fence).cb_list };
    if list.is_null() {
        return -EINVAL;
    }
    unsafe {
        let mut guard = (*list).cbs.lock();
        // Re-check signaled under the lock to close the race window.
        if ((*fence).flags.load(Ordering::Acquire) & DMA_FENCE_FLAG_SIGNALED_BIT) != 0 {
            return -ENOENT;
        }
        guard.push(cb);
    }
    0
}

/// Remove a previously registered callback from `fence`.
#[unsafe(no_mangle)]
pub extern "C" fn dma_fence_remove_callback(fence: *mut DmaFence, cb: *mut DmaFenceCb) -> bool {
    if fence.is_null() || cb.is_null() {
        return false;
    }
    let list = unsafe { (*fence).cb_list };
    if list.is_null() {
        return false;
    }
    unsafe {
        let mut guard = (*list).cbs.lock();
        if let Some(pos) = guard.iter().position(|&p| p == cb) {
            guard.swap_remove(pos);
            return true;
        }
    }
    false
}

/// Wait for `fence` to signal up to `timeout` iterations (`0` = non-blocking poll).
///
/// Returns `> 0` (remaining budget) when signaled, `0` on timeout, or `-EINVAL`.
#[unsafe(no_mangle)]
pub extern "C" fn dma_fence_wait_timeout(
    fence: *mut DmaFence,
    _intr: bool,
    timeout: c_long,
) -> c_long {
    if fence.is_null() {
        return 1;
    }
    if dma_fence_is_signaled(fence) {
        return timeout.max(1);
    }
    if timeout <= 0 {
        return 0;
    }
    let max_spins = (timeout as u64).min(1_000_000);
    for i in 0..max_spins {
        if dma_fence_is_signaled(fence) {
            return (timeout - i as c_long).max(1);
        }
        core::hint::spin_loop();
    }
    0
}

/// Initialise a `DmaResv` reservation object.
#[unsafe(no_mangle)]
pub extern "C" fn dma_resv_init(resv: *mut DmaResv) {
    if resv.is_null() {
        return;
    }
    let state = Box::into_raw(Box::new(DmaResvState {
        entries: SpinLock::named("KPI_DMA_RESV", Vec::new()),
        locked: AtomicBool::new(false),
    }));
    // SAFETY: caller provides writable `resv`.
    unsafe {
        core::ptr::write(
            resv,
            DmaResv {
                seq: AtomicU64::new(0),
                state,
            },
        );
    }
}

/// Destroy a `DmaResv` and drop references to all tracked fences.
#[unsafe(no_mangle)]
pub extern "C" fn dma_resv_fini(resv: *mut DmaResv) {
    if resv.is_null() {
        return;
    }
    // SAFETY: caller ensures no concurrent users remain during fini.
    let state = unsafe {
        let s = (*resv).state;
        (*resv).state = core::ptr::null_mut();
        s
    };
    if state.is_null() {
        return;
    }
    let fences: Vec<*mut DmaFence> = unsafe {
        (*state)
            .entries
            .lock()
            .drain(..)
            .map(|e| e.fence)
            .collect()
    };
    for f in fences {
        dma_fence_put(f);
    }
    // SAFETY: `state` was allocated with `Box::into_raw` in `dma_resv_init`.
    unsafe { drop(Box::from_raw(state)) };
}

/// Attach `fence` to `resv` with the given `usage` (`KERNEL`, `WRITE`, `READ`, `BOOKKEEP`).
#[unsafe(no_mangle)]
pub extern "C" fn dma_resv_add_fence(
    resv: *mut DmaResv,
    fence: *mut DmaFence,
    usage: u32,
) -> c_int {
    if resv.is_null() || fence.is_null() {
        return -EINVAL;
    }
    let state = unsafe { (*resv).state };
    if state.is_null() {
        return -ENOMEM;
    }
    let _ = dma_fence_get(fence);
    // Drop already-signaled entries of the same usage while inserting.
    let dropped: Vec<*mut DmaFence> = unsafe {
        let mut guard = (*state).entries.lock();
        let mut to_drop = Vec::new();
        let mut i = 0;
        while i < guard.len() {
            let f = guard[i].fence;
            let flags = (*f).flags.load(Ordering::Acquire);
            if (flags & DMA_FENCE_FLAG_SIGNALED_BIT) != 0 {
                to_drop.push(guard.swap_remove(i).fence);
            } else {
                i += 1;
            }
        }
        guard.push(ResvEntry { fence, usage });
        (*resv).seq.fetch_add(1, Ordering::Release);
        to_drop
    };
    for f in dropped {
        dma_fence_put(f);
    }
    0
}

fn collect_matching_fences(resv: *mut DmaResv, usage: u32) -> Vec<*mut DmaFence> {
    if resv.is_null() {
        return Vec::new();
    }
    let state = unsafe { (*resv).state };
    if state.is_null() {
        return Vec::new();
    }
    unsafe {
        let guard = (*state).entries.lock();
        guard
            .iter()
            .filter(|e| e.usage <= usage)
            .map(|e| dma_fence_get(e.fence))
            .collect()
    }
}

/// Test whether all fences at or stronger than `usage` are signaled.
#[unsafe(no_mangle)]
pub extern "C" fn dma_resv_test_signaled(resv: *mut DmaResv, usage: u32) -> bool {
    let fences = collect_matching_fences(resv, usage);
    let mut all_done = true;
    for f in fences {
        if !dma_fence_is_signaled(f) {
            all_done = false;
        }
        dma_fence_put(f);
    }
    all_done
}

/// Wait for all fences at or stronger than `usage` up to `timeout`.
///
/// Returns `> 0` when all signaled, `0` on timeout.
#[unsafe(no_mangle)]
pub extern "C" fn dma_resv_wait_timeout(
    resv: *mut DmaResv,
    usage: u32,
    intr: bool,
    timeout: c_long,
) -> c_long {
    let fences = collect_matching_fences(resv, usage);
    let mut remaining = timeout.max(1);
    let mut timed_out = false;
    for f in fences {
        if !timed_out {
            let r = dma_fence_wait_timeout(f, intr, remaining);
            if r <= 0 {
                timed_out = true;
            } else {
                remaining = r;
            }
        }
        dma_fence_put(f);
    }
    if timed_out { 0 } else { remaining }
}

/// Wait indefinitely for `fence` to signal (`0` = signaled, `-ETIMEDOUT` on spin budget).
#[unsafe(no_mangle)]
pub extern "C" fn dma_fence_wait(fence: *mut DmaFence, intr: bool) -> c_int {
    if dma_fence_wait_timeout(fence, intr, c_long::MAX) > 0 {
        0
    } else {
        -ETIMEDOUT
    }
}

/// Try to acquire the `DmaResv` reservation lock without blocking.
#[unsafe(no_mangle)]
pub extern "C" fn dma_resv_trylock(resv: *mut DmaResv) -> bool {
    if resv.is_null() {
        return false;
    }
    // SAFETY: `resv` is live per caller contract.
    let state = unsafe { (*resv).state };
    if state.is_null() {
        return false;
    }
    // SAFETY: `state` is valid while `resv` is live.
    unsafe {
        (*state)
            .locked
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
    }
}

/// Acquire the `DmaResv` reservation lock cooperatively (interrupts remain enabled).
#[unsafe(no_mangle)]
pub extern "C" fn dma_resv_lock(resv: *mut DmaResv, _ctx: *mut c_void) -> c_int {
    if resv.is_null() {
        return -EINVAL;
    }
    // SAFETY: `resv` is live per caller contract.
    let state = unsafe { (*resv).state };
    if state.is_null() {
        return -ENOMEM;
    }
    // SAFETY: `state` is valid while `resv` is live.
    unsafe {
        while (*state)
            .locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
    }
    0
}

/// Release the `DmaResv` reservation lock.
#[unsafe(no_mangle)]
pub extern "C" fn dma_resv_unlock(resv: *mut DmaResv) {
    if resv.is_null() {
        return;
    }
    // SAFETY: `resv` is live per caller contract.
    let state = unsafe { (*resv).state };
    if state.is_null() {
        return;
    }
    // SAFETY: `state` is valid while `resv` is live.
    unsafe { (*state).locked.store(false, Ordering::Release) };
}
