//! LinuxKPI DRM pending-event queue, CRTC vblank state, and core ioctl flags
//! (`drivers/gpu/drm/drm_file.c`, `drm_vblank.c`, `drm_ioctl.c`).
//!
//! # Lock ordering (`AGENTS.md §1`)
//! `EVENT_STATE` and `VBLANK_STATE` are leaf `SpinLock`s. They are never held
//! across driver `destroy` callbacks or while calling between the two tables.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::ffi::{c_int, c_void};

use crate::linuxkpi::drm::EINVAL;
use crate::sync::spinlock::SpinLock;

/// Mirror of `struct drm_pending_event` in `vmwgfx_kpi_ext.h`.
#[repr(C)]
pub struct DrmPendingEvent {
    pub event: *mut c_void,
    pub file_priv: *mut c_void,
    pub link: [*mut c_void; 2],
    pub destroy: Option<extern "C" fn(*mut DrmPendingEvent)>,
}

// SAFETY: pointers are transferred under leaf `SpinLock`s.
unsafe impl Send for DrmPendingEvent {}
unsafe impl Sync for DrmPendingEvent {}

const _: () = {
    assert!(core::mem::size_of::<DrmPendingEvent>() == 40);
};

// DRM ioctl permission flags (`include/drm/drm_ioctl.h`).
pub const DRM_AUTH: u32 = 1 << 0;
pub const DRM_MASTER: u32 = 1 << 2;
pub const DRM_ROOT_ONLY: u32 = 1 << 3;
pub const DRM_RENDER_ALLOW: u32 = 1 << 7;

struct EventTables {
    reserved: Vec<(usize, usize)>,   // (dev_ptr, event_ptr)
    delivered: Vec<(usize, usize)>,  // (dev_ptr, event_ptr)
}

impl EventTables {
    const fn new() -> Self {
        Self {
            reserved: Vec::new(),
            delivered: Vec::new(),
        }
    }
}

struct CrtcVblank {
    enabled: bool,
    refcount: u32,
    count: u64,
    armed: Vec<usize>, // *mut DrmPendingEvent
}

impl CrtcVblank {
    const fn new() -> Self {
        Self {
            enabled: false,
            refcount: 0,
            count: 0,
            armed: Vec::new(),
        }
    }
}

static EVENT_STATE: SpinLock<EventTables> = SpinLock::named("KPI_DRM_EVENTS", EventTables::new());
static VBLANK_STATE: SpinLock<BTreeMap<usize, CrtcVblank>> =
    SpinLock::named("KPI_DRM_VBLANK", BTreeMap::new());

/// Reserve a pending DRM event for `file_priv` (Linux `drm_event_reserve_init`).
#[unsafe(no_mangle)]
pub extern "C" fn drm_event_reserve_init(
    dev: *mut c_void,
    file_priv: *mut c_void,
    p: *mut DrmPendingEvent,
    e: *mut c_void,
) -> c_int {
    if p.is_null() || e.is_null() {
        return -EINVAL;
    }
    // SAFETY: caller provides writable `p`.
    unsafe {
        (*p).event = e;
        (*p).file_priv = file_priv;
        (*p).link = [core::ptr::null_mut(), core::ptr::null_mut()];
    }
    let key = (dev as usize, p as usize);
    let mut g = EVENT_STATE.lock();
    if !g.reserved.contains(&key) {
        g.reserved.push(key);
    }
    0
}

/// Cancel a reserved pending event and invoke its `destroy` callback outside
/// the leaf lock (Linux `drm_event_cancel_free`).
#[unsafe(no_mangle)]
pub extern "C" fn drm_event_cancel_free(dev: *mut c_void, p: *mut DrmPendingEvent) {
    if p.is_null() {
        return;
    }
    let key = (dev as usize, p as usize);
    {
        let mut g = EVENT_STATE.lock();
        if let Some(pos) = g.reserved.iter().position(|&k| k == key) {
            g.reserved.swap_remove(pos);
        }
    }
    // SAFETY: caller relinquishes ownership of `p` to cancel/free.
    if let Some(destroy) = unsafe { (*p).destroy } {
        destroy(p);
    }
}

/// Move a pending event from the reserved list to the delivered queue
/// (Linux `drm_send_event_locked`).
#[unsafe(no_mangle)]
pub extern "C" fn drm_send_event_locked(dev: *mut c_void, p: *mut DrmPendingEvent) {
    if p.is_null() {
        return;
    }
    let key = (dev as usize, p as usize);
    let mut g = EVENT_STATE.lock();
    if let Some(pos) = g.reserved.iter().position(|&k| k == key) {
        g.reserved.swap_remove(pos);
    }
    g.delivered.push(key);
}

/// Enable vblank tracking on `crtc` (Linux `drm_crtc_vblank_on`).
#[unsafe(no_mangle)]
pub extern "C" fn drm_crtc_vblank_on(crtc: *mut c_void) {
    if crtc.is_null() {
        return;
    }
    let mut g = VBLANK_STATE.lock();
    let entry = g.entry(crtc as usize).or_insert_with(CrtcVblank::new);
    entry.enabled = true;
}

/// Disable vblank tracking on `crtc` and flush any armed events
/// (Linux `drm_crtc_vblank_off`).
#[unsafe(no_mangle)]
pub extern "C" fn drm_crtc_vblank_off(crtc: *mut c_void) {
    if crtc.is_null() {
        return;
    }
    let drained: Vec<usize> = {
        let mut g = VBLANK_STATE.lock();
        if let Some(entry) = g.get_mut(&(crtc as usize)) {
            entry.enabled = false;
            entry.refcount = 0;
            core::mem::take(&mut entry.armed)
        } else {
            Vec::new()
        }
    };
    for ev in drained {
        drm_send_event_locked(core::ptr::null_mut(), ev as *mut DrmPendingEvent);
    }
}

/// Take a vblank reference on `crtc` (Linux `drm_crtc_vblank_get`).
///
/// Returns `-EINVAL` when vblank is disabled on `crtc`.
#[unsafe(no_mangle)]
pub extern "C" fn drm_crtc_vblank_get(crtc: *mut c_void) -> c_int {
    if crtc.is_null() {
        return -EINVAL;
    }
    let mut g = VBLANK_STATE.lock();
    match g.get_mut(&(crtc as usize)) {
        Some(entry) if entry.enabled => {
            entry.refcount = entry.refcount.saturating_add(1);
            0
        }
        _ => -EINVAL,
    }
}

/// Drop a vblank reference on `crtc` (Linux `drm_crtc_vblank_put`).
#[unsafe(no_mangle)]
pub extern "C" fn drm_crtc_vblank_put(crtc: *mut c_void) {
    if crtc.is_null() {
        return;
    }
    let mut g = VBLANK_STATE.lock();
    if let Some(entry) = g.get_mut(&(crtc as usize)) {
        entry.refcount = entry.refcount.saturating_sub(1);
    }
}

/// Return the current vblank counter for `crtc`
/// (Linux `drm_crtc_accurate_vblank_count`).
#[unsafe(no_mangle)]
pub extern "C" fn drm_crtc_accurate_vblank_count(crtc: *mut c_void) -> u64 {
    if crtc.is_null() {
        return 0;
    }
    let g = VBLANK_STATE.lock();
    g.get(&(crtc as usize)).map(|e| e.count).unwrap_or(0)
}

/// Immediately complete a vblank event (Linux `drm_crtc_send_vblank_event`).
#[unsafe(no_mangle)]
pub extern "C" fn drm_crtc_send_vblank_event(_crtc: *mut c_void, e: *mut DrmPendingEvent) {
    if e.is_null() {
        return;
    }
    drm_send_event_locked(core::ptr::null_mut(), e);
}

/// Arm a vblank event to fire on the next `drm_crtc_handle_vblank` call, or
/// deliver immediately if vblank is disabled (Linux `drm_crtc_arm_vblank_event`).
#[unsafe(no_mangle)]
pub extern "C" fn drm_crtc_arm_vblank_event(crtc: *mut c_void, e: *mut DrmPendingEvent) {
    if crtc.is_null() || e.is_null() {
        return;
    }
    let send_now = {
        let mut g = VBLANK_STATE.lock();
        if let Some(entry) = g.get_mut(&(crtc as usize)) {
            if entry.enabled {
                entry.armed.push(e as usize);
                false
            } else {
                true
            }
        } else {
            true
        }
    };
    if send_now {
        drm_send_event_locked(core::ptr::null_mut(), e);
    }
}

/// Advance the vblank counter on `crtc` and dispatch all armed events outside
/// the leaf lock (Linux `drm_crtc_handle_vblank`).
#[unsafe(no_mangle)]
pub extern "C" fn drm_crtc_handle_vblank(crtc: *mut c_void) -> bool {
    if crtc.is_null() {
        return false;
    }
    let drained: Vec<usize> = {
        let mut g = VBLANK_STATE.lock();
        match g.get_mut(&(crtc as usize)) {
            Some(entry) if entry.enabled => {
                entry.count = entry.count.wrapping_add(1);
                core::mem::take(&mut entry.armed)
            }
            _ => return false,
        }
    };
    for ev in drained {
        drm_send_event_locked(core::ptr::null_mut(), ev as *mut DrmPendingEvent);
    }
    true
}

/// Return the permission flags for a core DRM ioctl number
/// (Linux `drivers/gpu/drm/drm_ioctl.c: drm_ioctl_flags`).
///
/// Returns `false` if `nr` is not a recognized core DRM ioctl.
#[unsafe(no_mangle)]
pub extern "C" fn drm_ioctl_flags(nr: u32, flags: *mut u32) -> bool {
    let f = match nr {
        0x00 => DRM_RENDER_ALLOW,                        // VERSION
        0x01 => 0,                                       // GET_UNIQUE
        0x02 => DRM_RENDER_ALLOW,                        // GET_MAGIC
        0x09 => DRM_AUTH | DRM_MASTER | DRM_ROOT_ONLY,   // GEM_CLOSE (driver-specific: 0x09)
        0x0a => DRM_AUTH | DRM_MASTER | DRM_ROOT_ONLY,   // FLINK
        0x0b => DRM_AUTH,                                // GEM_OPEN
        0x0c => DRM_RENDER_ALLOW,                        // GET_CAP
        0x0d => DRM_RENDER_ALLOW,                        // SET_CLIENT_CAP
        0x10 => DRM_AUTH | DRM_MASTER | DRM_ROOT_ONLY,   // SET_UNIQUE
        0x11 => DRM_AUTH | DRM_MASTER | DRM_ROOT_ONLY,   // AUTH_MAGIC
        0x1e => DRM_ROOT_ONLY,                           // SET_MASTER
        0x1f => DRM_ROOT_ONLY,                           // DROP_MASTER
        0x2d => DRM_AUTH | DRM_RENDER_ALLOW,             // PRIME_HANDLE_TO_FD
        0x2e => DRM_AUTH | DRM_RENDER_ALLOW,             // PRIME_FD_TO_HANDLE
        0xa0..=0xcf => DRM_RENDER_ALLOW,                 // MODE_* (core modeset range)
        _ => return false,
    };
    if !flags.is_null() {
        // SAFETY: caller provides writable `flags`.
        unsafe { *flags = f };
    }
    true
}
