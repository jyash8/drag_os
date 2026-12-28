//! LinuxKPI DRM modeset object core (`include/drm/drm_mode_config.h`,
//! `drm_crtc.h`, `drm_plane.h`, `drm_encoder.h`, `drm_connector.h`,
//! `drm_framebuffer.h`).
//!
//! Tracks per-device mode objects (1-based IDs matching Linux `drm_mode_object`)
//! and provides initialisation/registration/lookup primitives for KMS drivers.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::ffi::{c_char, c_int, c_uint, c_void};

use crate::linuxkpi::drm::{DrmDevice, EINVAL, ENOENT, ENOMEM};
use crate::linuxkpi::kref::{Kref, kref_get, kref_init, kref_put};
use crate::sync::spinlock::SpinLock;

// Linux `DRM_MODE_OBJECT_*` type tags (`uapi/drm/drm_mode.h`).
pub const DRM_MODE_OBJECT_CRTC: u32 = 0xcccc_cccc;
pub const DRM_MODE_OBJECT_CONNECTOR: u32 = 0xc0c0_c0c0;
pub const DRM_MODE_OBJECT_ENCODER: u32 = 0xe0e0_e0e0;
pub const DRM_MODE_OBJECT_MODE: u32 = 0xdede_dede;
pub const DRM_MODE_OBJECT_PROPERTY: u32 = 0xb0b0_b0b0;
pub const DRM_MODE_OBJECT_FB: u32 = 0xfbfb_fbfb;
pub const DRM_MODE_OBJECT_PLANE: u32 = 0xeeee_eeee;

/// Minimal mirror of `struct drm_mode_object`.
#[repr(C)]
pub struct DrmModeObject {
    pub id: u32,
    pub obj_type: u32,
    pub refcount: Kref,
}

/// Minimal mirror of `struct drm_plane`.
#[repr(C)]
pub struct DrmPlane {
    pub base: DrmModeObject,
    pub dev: *mut DrmDevice,
    pub possible_crtcs: u32,
    pub plane_type: c_uint,
}

/// Minimal mirror of `struct drm_crtc`.
#[repr(C)]
pub struct DrmCrtc {
    pub base: DrmModeObject,
    pub dev: *mut DrmDevice,
    pub primary: *mut DrmPlane,
    pub cursor: *mut DrmPlane,
    pub enabled: bool,
}

/// Minimal mirror of `struct drm_encoder`.
#[repr(C)]
pub struct DrmEncoder {
    pub base: DrmModeObject,
    pub dev: *mut DrmDevice,
    pub encoder_type: c_int,
    pub possible_crtcs: u32,
    pub possible_clones: u32,
}

/// Minimal mirror of `struct drm_connector`.
#[repr(C)]
pub struct DrmConnector {
    pub base: DrmModeObject,
    pub dev: *mut DrmDevice,
    pub connector_type: c_int,
    pub encoder_id: u32,
    pub registered: bool,
}

/// Minimal mirror of `struct drm_framebuffer`.
#[repr(C)]
pub struct DrmFramebuffer {
    pub base: DrmModeObject,
    pub dev: *mut DrmDevice,
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub format: u32,
    pub driver_priv: *mut c_void,
}

/// Per-device modeset registry attached to `DrmDevice.mode_config`.
pub struct ModeConfigState {
    inner: SpinLock<ModeConfigInner>,
}

struct ModeConfigInner {
    next_id: u32,
    objects: BTreeMap<u32, (*mut DrmModeObject, u32)>,
    crtcs: Vec<*mut DrmCrtc>,
    planes: Vec<*mut DrmPlane>,
    encoders: Vec<*mut DrmEncoder>,
    connectors: Vec<*mut DrmConnector>,
    fbs: Vec<*mut DrmFramebuffer>,
}

// SAFETY: pointers in `ModeConfigInner` are registered by the driver and
// guarded by the leaf `SpinLock`.
unsafe impl Send for ModeConfigInner {}

impl ModeConfigState {
    /// Disable every registered CRTC (display shutdown helper).
    pub fn disable_all_crtcs(&self) {
        let inner = self.inner.lock();
        for &crtc in &inner.crtcs {
            if !crtc.is_null() {
                // SAFETY: CRTC pointers are registered live objects.
                unsafe { (*crtc).enabled = false; }
            }
        }
    }

    pub fn new() -> Self {
        Self {
            inner: SpinLock::named(
                "KPI_DRM_MODE_CONFIG",
                ModeConfigInner {
                    next_id: 1,
                    objects: BTreeMap::new(),
                    crtcs: Vec::new(),
                    planes: Vec::new(),
                    encoders: Vec::new(),
                    connectors: Vec::new(),
                    fbs: Vec::new(),
                },
            ),
        }
    }
}

fn ensure_mode_config(dev: *mut DrmDevice) -> Result<*mut ModeConfigState, c_int> {
    if dev.is_null() {
        return Err(-EINVAL);
    }
    // SAFETY: caller provides a live `DrmDevice`.
    let existing = unsafe { (*dev).mode_config };
    if !existing.is_null() {
        return Ok(existing);
    }
    let state = Box::into_raw(Box::new(ModeConfigState::new()));
    unsafe { (*dev).mode_config = state };
    Ok(state)
}

fn register_mode_obj(
    state: &ModeConfigState,
    obj: *mut DrmModeObject,
    obj_type: u32,
) -> Result<u32, c_int> {
    let mut g = state.inner.lock();
    let mut id = g.next_id;
    if id == 0 {
        id = 1;
    }
    while g.objects.contains_key(&id) {
        id = id.wrapping_add(1);
        if id == 0 {
            id = 1;
        }
        if id == g.next_id {
            return Err(-ENOMEM);
        }
    }
    g.next_id = id.wrapping_add(1);
    g.objects.insert(id, (obj, obj_type));
    // SAFETY: `obj` is caller-owned and initialised right after allocation.
    unsafe {
        (*obj).id = id;
        (*obj).obj_type = obj_type;
        kref_init(&mut (*obj).refcount);
    }
    Ok(id)
}

/// Initialise `dev->mode_config`.
#[unsafe(no_mangle)]
pub extern "C" fn drm_mode_config_init(dev: *mut DrmDevice) -> c_int {
    match ensure_mode_config(dev) { Ok(_) => 0, Err(e) => e }
}

/// Clear and free `dev->mode_config`.
#[unsafe(no_mangle)]
pub extern "C" fn drm_mode_config_cleanup(dev: *mut DrmDevice) {
    if dev.is_null() {
        return;
    }
    // SAFETY: caller tears down `dev` exclusively after unregister.
    let cfg = unsafe {
        let c = (*dev).mode_config;
        (*dev).mode_config = core::ptr::null_mut();
        c
    };
    if !cfg.is_null() {
        unsafe { drop(Box::from_raw(cfg)) };
    }
}

/// Reset hook (no hardware state cached in the core yet).
#[unsafe(no_mangle)]
pub extern "C" fn drm_mode_config_reset(_dev: *mut DrmDevice) {}

/// Look up a registered mode object by `(id, obj_type)`.
#[unsafe(no_mangle)]
pub extern "C" fn drm_mode_object_find(
    dev: *mut DrmDevice,
    id: u32,
    obj_type: u32,
) -> *mut DrmModeObject {
    if dev.is_null() || id == 0 {
        return core::ptr::null_mut();
    }
    // SAFETY: `dev` is live per caller contract.
    let cfg = unsafe { (*dev).mode_config };
    if cfg.is_null() {
        return core::ptr::null_mut();
    }
    let state = unsafe { &*cfg };
    let g = state.inner.lock();
    match g.objects.get(&id).copied() {
        Some((ptr, ty)) if obj_type == 0 || ty == obj_type => ptr,
        _ => core::ptr::null_mut(),
    }
}

/// Register a universal plane with `dev`.
#[unsafe(no_mangle)]
pub extern "C" fn drm_universal_plane_init(
    dev: *mut DrmDevice,
    plane: *mut DrmPlane,
    possible_crtcs: u32,
    _funcs: *const c_void,
    _formats: *const u32,
    _format_count: c_uint,
    _format_modifiers: *const u64,
    plane_type: c_uint,
    _name: *const c_char,
) -> c_int {
    if dev.is_null() || plane.is_null() {
        return -EINVAL;
    }
    let cfg = match ensure_mode_config(dev) {
        Ok(c) => c,
        Err(e) => return e,
    };
    // SAFETY: `plane` and `cfg` are live.
    unsafe {
        (*plane).dev = dev;
        (*plane).possible_crtcs = possible_crtcs;
        (*plane).plane_type = plane_type;
    }
    let state = unsafe { &*cfg };
    if let Err(e) = register_mode_obj(state, unsafe { &mut (*plane).base }, DRM_MODE_OBJECT_PLANE) {
        return e;
    }
    state.inner.lock().planes.push(plane);
    0
}

/// Register a CRTC with its primary and optional cursor planes.
#[unsafe(no_mangle)]
pub extern "C" fn drm_crtc_init_with_planes(
    dev: *mut DrmDevice,
    crtc: *mut DrmCrtc,
    primary: *mut DrmPlane,
    cursor: *mut DrmPlane,
    _funcs: *const c_void,
    _name: *const c_char,
) -> c_int {
    if dev.is_null() || crtc.is_null() {
        return -EINVAL;
    }
    let cfg = match ensure_mode_config(dev) {
        Ok(c) => c,
        Err(e) => return e,
    };
    // SAFETY: `crtc` and `cfg` are live.
    unsafe {
        (*crtc).dev = dev;
        (*crtc).primary = primary;
        (*crtc).cursor = cursor;
        (*crtc).enabled = false;
    }
    let state = unsafe { &*cfg };
    if let Err(e) = register_mode_obj(state, unsafe { &mut (*crtc).base }, DRM_MODE_OBJECT_CRTC) {
        return e;
    }
    state.inner.lock().crtcs.push(crtc);
    0
}

/// Register an encoder with `dev`.
#[unsafe(no_mangle)]
pub extern "C" fn drm_encoder_init(
    dev: *mut DrmDevice,
    encoder: *mut DrmEncoder,
    _funcs: *const c_void,
    encoder_type: c_int,
    _name: *const c_char,
) -> c_int {
    if dev.is_null() || encoder.is_null() {
        return -EINVAL;
    }
    let cfg = match ensure_mode_config(dev) {
        Ok(c) => c,
        Err(e) => return e,
    };
    // SAFETY: `encoder` and `cfg` are live.
    unsafe {
        (*encoder).dev = dev;
        (*encoder).encoder_type = encoder_type;
        (*encoder).possible_crtcs = 0;
        (*encoder).possible_clones = 0;
    }
    let state = unsafe { &*cfg };
    if let Err(e) =
        register_mode_obj(state, unsafe { &mut (*encoder).base }, DRM_MODE_OBJECT_ENCODER)
    {
        return e;
    }
    state.inner.lock().encoders.push(encoder);
    0
}

/// Register a connector with `dev`.
#[unsafe(no_mangle)]
pub extern "C" fn drm_connector_init(
    dev: *mut DrmDevice,
    connector: *mut DrmConnector,
    _funcs: *const c_void,
    connector_type: c_int,
) -> c_int {
    if dev.is_null() || connector.is_null() {
        return -EINVAL;
    }
    let cfg = match ensure_mode_config(dev) {
        Ok(c) => c,
        Err(e) => return e,
    };
    // SAFETY: `connector` and `cfg` are live.
    unsafe {
        (*connector).dev = dev;
        (*connector).connector_type = connector_type;
        (*connector).encoder_id = 0;
        (*connector).registered = false;
    }
    let state = unsafe { &*cfg };
    if let Err(e) =
        register_mode_obj(state, unsafe { &mut (*connector).base }, DRM_MODE_OBJECT_CONNECTOR)
    {
        return e;
    }
    state.inner.lock().connectors.push(connector);
    0
}

/// Attach `encoder` to `connector`.
#[unsafe(no_mangle)]
pub extern "C" fn drm_connector_attach_encoder(
    connector: *mut DrmConnector,
    encoder: *mut DrmEncoder,
) -> c_int {
    if connector.is_null() || encoder.is_null() {
        return -EINVAL;
    }
    // SAFETY: both pointers are live per caller contract.
    unsafe { (*connector).encoder_id = (*encoder).base.id };
    0
}

/// Mark a connector as registered (exposed to userspace).
#[unsafe(no_mangle)]
pub extern "C" fn drm_connector_register(connector: *mut DrmConnector) -> c_int {
    if connector.is_null() {
        return -EINVAL;
    }
    // SAFETY: `connector` is live per caller contract.
    unsafe { (*connector).registered = true };
    0
}

/// Mark a connector as unregistered.
#[unsafe(no_mangle)]
pub extern "C" fn drm_connector_unregister(connector: *mut DrmConnector) {
    if connector.is_null() {
        return;
    }
    // SAFETY: `connector` is live per caller contract.
    unsafe { (*connector).registered = false };
}

extern "C" fn fb_kref_release(_kref: *mut Kref) {}

/// Register a framebuffer with `dev`.
#[unsafe(no_mangle)]
pub extern "C" fn drm_framebuffer_init(dev: *mut DrmDevice, fb: *mut DrmFramebuffer) -> c_int {
    if dev.is_null() || fb.is_null() {
        return -EINVAL;
    }
    let cfg = match ensure_mode_config(dev) {
        Ok(c) => c,
        Err(e) => return e,
    };
    // SAFETY: `fb` and `cfg` are live.
    unsafe { (*fb).dev = dev };
    let state = unsafe { &*cfg };
    if let Err(e) = register_mode_obj(state, unsafe { &mut (*fb).base }, DRM_MODE_OBJECT_FB) {
        return e;
    }
    state.inner.lock().fbs.push(fb);
    0
}

/// Take a reference on a framebuffer.
#[unsafe(no_mangle)]
pub extern "C" fn drm_framebuffer_get(fb: *mut DrmFramebuffer) {
    if fb.is_null() {
        return;
    }
    // SAFETY: `fb` is live with refcount >= 1.
    unsafe { kref_get(&mut (*fb).base.refcount) };
}

/// Drop a reference on a framebuffer.
#[unsafe(no_mangle)]
pub extern "C" fn drm_framebuffer_put(fb: *mut DrmFramebuffer) {
    if fb.is_null() {
        return;
    }
    // SAFETY: caller owns one reference to `fb`.
    unsafe { kref_put(&mut (*fb).base.refcount, Some(fb_kref_release)) };
}

/// Look up a framebuffer by ID, returning a new reference.
#[unsafe(no_mangle)]
pub extern "C" fn drm_framebuffer_lookup(dev: *mut DrmDevice, id: u32) -> *mut DrmFramebuffer {
    let obj = drm_mode_object_find(dev, id, DRM_MODE_OBJECT_FB);
    if obj.is_null() {
        return core::ptr::null_mut();
    }
    let fb = obj as *mut DrmFramebuffer;
    drm_framebuffer_get(fb);
    fb
}

/// Unregister a mode object by ID (internal helper for teardown).
pub fn remove_mode_object(dev: *mut DrmDevice, id: u32) -> c_int {
    if dev.is_null() || id == 0 {
        return -EINVAL;
    }
    // SAFETY: `dev` is live per caller contract.
    let cfg = unsafe { (*dev).mode_config };
    if cfg.is_null() {
        return -ENOENT;
    }
    let state = unsafe { &*cfg };
    if state.inner.lock().objects.remove(&id).is_some() {
        0
    } else {
        -ENOENT
    }
}

/// Remove a framebuffer from its device's mode_config registry
/// (Linux `drm_framebuffer_cleanup`).
#[unsafe(no_mangle)]
pub extern "C" fn drm_framebuffer_cleanup(fb: *mut DrmFramebuffer) {
    if fb.is_null() {
        return;
    }
    // SAFETY: `fb` is live per caller contract.
    let (dev, id) = unsafe { ((*fb).dev, (*fb).base.id) };
    if dev.is_null() || id == 0 {
        return;
    }
    let cfg = unsafe { (*dev).mode_config };
    if cfg.is_null() {
        return;
    }
    let state = unsafe { &*cfg };
    let mut g = state.inner.lock();
    g.objects.remove(&id);
    if let Some(pos) = g.fbs.iter().position(|&p| p == fb) {
        g.fbs.swap_remove(pos);
    }
}

/// Look up a CRTC by object ID (Linux `drm_crtc_find`).
#[unsafe(no_mangle)]
pub extern "C" fn drm_crtc_find(
    dev: *mut DrmDevice,
    _file_priv: *mut c_void,
    id: u32,
) -> *mut DrmCrtc {
    drm_mode_object_find(dev, id, DRM_MODE_OBJECT_CRTC) as *mut DrmCrtc
}
