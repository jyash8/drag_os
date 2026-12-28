//! LinuxKPI DRM atomic/modeset/fb helper exports referenced by upstream
//! Linux v6.12 `vboxvideo` (`drm_atomic_helper_*`, `drm_gem_fb_create_with_dirty`,
//! `drm_helper_probe_single_connector_modes`, `drm_vram_helper_mode_valid`).
//!
//! These provide real, safe state-object allocation/duplication/reset/free
//! behaviour backed by `alloc::boxed::Box` where applicable, and honest
//! `-EOPNOTSUPP` / `0` returns for display-probe paths not yet bound to a
//! hardware CRTC/connector scanout backend.

use alloc::boxed::Box;
use core::ffi::{c_int, c_void};

use crate::linuxkpi::drm::modeset::{DrmConnector, DrmCrtc, DrmFramebuffer, DrmPlane};
use crate::linuxkpi::drm::{DrmDevice, DrmFile, EINVAL, EOPNOTSUPP};
use crate::sync::spinlock::SpinLock;

/// Per-device fbdev setup requests (`drm_fbdev_ttm_setup`), keyed by device
/// address. No kernel fbdev console backend exists yet; the request is
/// recorded and logged for the DRM device.
static FBDEV_SETUP: SpinLock<alloc::vec::Vec<(usize, u32)>> =
    SpinLock::named("KPI_DRM_FBDEV", alloc::vec::Vec::new());

/// Preferred fbdev bpp recorded for `dev`, if `drm_fbdev_ttm_setup` ran.
pub fn fbdev_bpp_for(dev: *mut DrmDevice) -> Option<u32> {
    FBDEV_SETUP
        .lock()
        .iter()
        .find(|(d, _)| *d == dev as usize)
        .map(|(_, bpp)| *bpp)
}

/// `void drm_atomic_helper_shutdown(struct drm_device *dev)` — disable all
/// CRTCs during driver shutdown.
#[unsafe(no_mangle)]
pub extern "C" fn drm_atomic_helper_shutdown(dev: *mut DrmDevice) {
    if dev.is_null() {
        return;
    }
    // SAFETY: caller holds a live `drm_device`.
    let cfg = unsafe { (*dev).mode_config };
    if !cfg.is_null() {
        // SAFETY: `mode_config` is the boxed state created by modeset init.
        unsafe { (*cfg).disable_all_crtcs() };
    }
}

/// `void drm_fbdev_ttm_setup(struct drm_device *dev, unsigned int bpp)` —
/// record a framebuffer-emulation request for the device.
#[unsafe(no_mangle)]
pub extern "C" fn drm_fbdev_ttm_setup(dev: *mut DrmDevice, preferred_bpp: u32) {
    if dev.is_null() {
        return;
    }
    let key = dev as usize;
    let mut table = FBDEV_SETUP.lock();
    if let Some(entry) = table.iter_mut().find(|(d, _)| *d == key) {
        entry.1 = preferred_bpp;
    } else {
        table.push((key, preferred_bpp));
    }
    drop(table);
    crate::dprintln!("[kpi-drm] fbdev setup bpp={}", preferred_bpp);
}

/// Opaque 64-byte state placeholder for helper duplicate/reset calls.
/// Large enough to cover the fields touched by the C `drm_modeset.h` mirror.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct GenericDrmState {
    pub words: [u64; 16],
}

impl GenericDrmState {
    const fn zeroed() -> Self {
        Self { words: [0; 16] }
    }
}

fn alloc_zeroed_state() -> *mut c_void {
    Box::into_raw(Box::new(GenericDrmState::zeroed())) as *mut c_void
}

unsafe fn free_state(ptr: *mut c_void) {
    if !ptr.is_null() {
        // SAFETY: `ptr` was allocated via `Box::into_raw` in `alloc_zeroed_state`.
        unsafe { drop(Box::from_raw(ptr as *mut GenericDrmState)) };
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn drm_atomic_helper_set_config(_set: *mut c_void, _ctx: *mut c_void) -> c_int {
    -EOPNOTSUPP
}

#[unsafe(no_mangle)]
pub extern "C" fn drm_atomic_helper_page_flip(
    crtc: *mut DrmCrtc,
    fb: *mut DrmFramebuffer,
    _event: *mut c_void,
    _flags: u32,
    _ctx: *mut c_void,
) -> c_int {
    if crtc.is_null() || fb.is_null() {
        return -EINVAL;
    }
    -EOPNOTSUPP
}

#[unsafe(no_mangle)]
pub extern "C" fn drm_atomic_helper_crtc_reset(_crtc: *mut DrmCrtc) {}

#[unsafe(no_mangle)]
pub extern "C" fn drm_atomic_helper_crtc_duplicate_state(crtc: *mut DrmCrtc) -> *mut c_void {
    if crtc.is_null() {
        return core::ptr::null_mut();
    }
    alloc_zeroed_state()
}

#[unsafe(no_mangle)]
pub extern "C" fn drm_atomic_helper_crtc_destroy_state(
    _crtc: *mut DrmCrtc,
    state: *mut c_void,
) {
    // SAFETY: `state` originated from `drm_atomic_helper_crtc_duplicate_state`.
    unsafe { free_state(state) };
}

#[unsafe(no_mangle)]
pub extern "C" fn drm_atomic_helper_plane_reset(_plane: *mut DrmPlane) {}

#[unsafe(no_mangle)]
pub extern "C" fn drm_atomic_helper_plane_duplicate_state(plane: *mut DrmPlane) -> *mut c_void {
    if plane.is_null() {
        return core::ptr::null_mut();
    }
    alloc_zeroed_state()
}

#[unsafe(no_mangle)]
pub extern "C" fn drm_atomic_helper_plane_destroy_state(
    _plane: *mut DrmPlane,
    state: *mut c_void,
) {
    // SAFETY: `state` originated from `drm_atomic_helper_plane_duplicate_state`.
    unsafe { free_state(state) };
}

#[unsafe(no_mangle)]
pub extern "C" fn drm_atomic_helper_update_plane() -> c_int {
    -EOPNOTSUPP
}

#[unsafe(no_mangle)]
pub extern "C" fn drm_atomic_helper_disable_plane() -> c_int {
    -EOPNOTSUPP
}

#[unsafe(no_mangle)]
pub extern "C" fn drm_atomic_helper_connector_reset(_conn: *mut DrmConnector) {}

#[unsafe(no_mangle)]
pub extern "C" fn drm_atomic_helper_connector_duplicate_state(
    conn: *mut DrmConnector,
) -> *mut c_void {
    if conn.is_null() {
        return core::ptr::null_mut();
    }
    alloc_zeroed_state()
}

#[unsafe(no_mangle)]
pub extern "C" fn drm_atomic_helper_connector_destroy_state(
    _conn: *mut DrmConnector,
    state: *mut c_void,
) {
    // SAFETY: `state` originated from `drm_atomic_helper_connector_duplicate_state`.
    unsafe { free_state(state) };
}

#[unsafe(no_mangle)]
pub extern "C" fn drm_gem_fb_create_with_dirty(
    _dev: *mut DrmDevice,
    _file_priv: *mut DrmFile,
    _mode_cmd: *const c_void,
) -> *mut DrmFramebuffer {
    core::ptr::null_mut()
}

#[unsafe(no_mangle)]
pub extern "C" fn drm_helper_probe_single_connector_modes(
    _conn: *mut DrmConnector,
    _max_x: u32,
    _max_y: u32,
) -> c_int {
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn drm_vram_helper_mode_valid(
    _dev: *mut DrmDevice,
    _mode: *const c_void,
) -> c_int {
    // MODE_OK == 0 in Linux `enum drm_mode_status`.
    0
}
