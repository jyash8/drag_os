//! DragOS-side LinuxKPI DRM core (`include/drm/drm_device.h`, `drm_drv.h`).
//!
//! Provides the core `drm_device` lifecycle, `drm_driver` registration,
//! minor registry, and unplugged-state guards that stock Linux DRM drivers
//! (starting with `simpledrm` and VirtualBox `vboxvideo`, PCI `80EE:BEEF`)
//! link against.
//!
//! Submodules:
//! - [`gem`] — `drm_gem_object` refcounting and per-file handle tables.
//! - [`modeset`] — `drm_mode_config` and CRTC/plane/encoder/connector/FB IDs.
//! - [`atomic`] — `drm_atomic_state` transaction lifecycle and commit dispatch.
//! - [`dma_fence`] — `dma_fence` callback/wait primitives and `dma_resv`.
//! - [`ttm`] — TTM memory manager (`ttm_device`, range allocator, LRU eviction, `ttm_buffer_object`).
//! - [`sched`] — GPU command-submission scheduler (priority queues, credits, fences).
//!
//! # Lock ordering (`AGENTS.md §1`)
//! All registry locks (`DRM_DEVICES`, per-device `ModeConfig`, per-file handle
//! tables, `dma_fence` callbacks, `dma_resv` lists, TTM range/LRU allocators,
//! scheduler queues) are leaf `SpinLock`s. They are never held across driver
//! callbacks (`load`, `unload`, `release`, `atomic_check`, `atomic_commit`,
//! `move`, `evict_flags`, `run_job`, `timedout_job`, `free_job`), sleeping
//! paths, or other kernel locks.

pub mod atomic;
pub mod dma_fence;
pub mod events;
pub mod gem;
pub mod helpers;
pub mod modeset;
pub mod prime;
pub mod sched;
pub mod ttm;
pub mod vram;

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use core::ffi::{c_char, c_int, c_uint, c_void};
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};

use crate::linuxkpi::kref::{Kref, kref_get, kref_init, kref_put};
use crate::sync::spinlock::SpinLock;

pub const EINVAL: c_int = 22;
pub const ENOMEM: c_int = 12;
pub const ENODEV: c_int = 19;
pub const ENOENT: c_int = 2;
pub const ENOSPC: c_int = 28;
pub const ENOTTY: c_int = 25;
pub const EOPNOTSUPP: c_int = 95;

/// Mirror of `struct drm_ioctl_desc` (`include/drm/drm_ioctl.h`).
#[repr(C)]
pub struct DrmIoctlDesc {
    pub cmd: c_uint,
    pub flags: c_uint,
    pub func: Option<extern "C" fn(*mut DrmDevice, *mut c_void, *mut DrmFile) -> c_int>,
    pub name: *const c_char,
}

// Linux `enum drm_driver_feature` bits (subset used by KMS/GEM drivers).
pub const DRIVER_GEM: u32 = 1 << 0;
pub const DRIVER_MODESET: u32 = 1 << 1;
pub const DRIVER_RENDER: u32 = 1 << 3;
pub const DRIVER_ATOMIC: u32 = 1 << 4;

/// Minimal mirror of `struct drm_driver` (`include/drm/drm_drv.h`).
#[repr(C)]
pub struct DrmDriver {
    pub driver_features: u32,
    pub name: *const c_char,
    pub desc: *const c_char,
    pub date: *const c_char,
    pub fops: *const c_void,
    pub major: c_int,
    pub minor: c_int,
    pub patchlevel: c_int,
    pub load: Option<extern "C" fn(*mut DrmDevice, usize) -> c_int>,
    pub unload: Option<extern "C" fn(*mut DrmDevice)>,
    pub release: Option<extern "C" fn(*mut DrmDevice)>,
    pub open: Option<extern "C" fn(*mut DrmDevice, *mut DrmFile) -> c_int>,
    pub postclose: Option<extern "C" fn(*mut DrmDevice, *mut DrmFile)>,
    pub gem_free_object: Option<extern "C" fn(*mut gem::DrmGemObject)>,
    pub atomic_check: Option<extern "C" fn(*mut DrmDevice, *mut atomic::DrmAtomicState) -> c_int>,
    pub atomic_commit: Option<extern "C" fn(*mut DrmDevice, *mut atomic::DrmAtomicState, bool) -> c_int>,
    pub ioctls: *const DrmIoctlDesc,
    pub num_ioctls: c_int,
}

/// Minimal mirror of `struct drm_file` (`include/drm/drm_file.h`).
#[repr(C)]
pub struct DrmFile {
    pub minor_id: c_int,
    pub master: bool,
    pub atomic: bool,
    pub authenticated: bool,
    pub _pad: [u8; 1],
    pub driver_priv: *mut c_void,
    pub handles: *mut gem::GemHandleTable,
}

/// Minimal mirror of `struct drm_device` (`include/drm/drm_device.h`).
///
/// Allocated via `drm_dev_alloc` / initialized via `drm_dev_init` and
/// reference-counted through `refcount`.
#[repr(C)]
pub struct DrmDevice {
    pub refcount: Kref,
    pub dev: *mut c_void,
    pub driver: *const DrmDriver,
    pub dev_private: *mut c_void,
    pub primary_minor: c_int,
    pub render_minor: c_int,
    pub registered: AtomicBool,
    pub unplugged: AtomicBool,
    pub driver_features: u32,
    pub mode_config: *mut modeset::ModeConfigState,
}

// SAFETY: `DrmDevice` is shared across threads via its atomic `Kref`,
// atomic status flags, and leaf-locked child tables (`mode_config`).
unsafe impl Send for DrmDevice {}
unsafe impl Sync for DrmDevice {}

struct MinorEntry {
    dev: *mut DrmDevice,
    is_render: bool,
}

// SAFETY: `MinorEntry` stores a refcounted `*mut DrmDevice`; callers must
// hold a `drm_dev_get` reference whenever dereferencing outside the registry.
unsafe impl Send for MinorEntry {}
unsafe impl Sync for MinorEntry {}

struct DeviceRegistry {
    next_primary: c_int,
    next_render: c_int,
    minors: BTreeMap<c_int, MinorEntry>,
}

impl DeviceRegistry {
    const fn new() -> Self {
        Self {
            next_primary: 0,
            next_render: 128,
            minors: BTreeMap::new(),
        }
    }
}

static DRM_DEVICES: SpinLock<DeviceRegistry> = SpinLock::named("KPI_DRM_DEVICES", DeviceRegistry::new());
static NEXT_DEV_ID: AtomicU32 = AtomicU32::new(1);
static DRM_ENTER_DEPTH: AtomicI32 = AtomicI32::new(0);

/// Return a monotonically increasing internal device ID (diagnostic use).
pub fn next_dev_id() -> u32 {
    NEXT_DEV_ID.fetch_add(1, Ordering::Relaxed)
}

extern "C" fn drm_dev_kref_release(kref: *mut Kref) {
    // SAFETY: `refcount` is at offset 0 of `DrmDevice` (repr(C)), and this
    // release callback runs exactly once when the last reference drops.
    let dev = kref as *mut DrmDevice;
    let (release_cb, mode_cfg) = unsafe {
        let drv = (*dev).driver;
        let cb = if !drv.is_null() { (*drv).release } else { None };
        let cfg = (*dev).mode_config;
        (*dev).mode_config = core::ptr::null_mut();
        (cb, cfg)
    };
    if let Some(cb) = release_cb {
        cb(dev);
    }
    if !mode_cfg.is_null() {
        // SAFETY: `mode_cfg` was exclusively owned by `dev` and allocated via
        // `Box::into_raw` in `drm_mode_config_init`.
        unsafe { drop(Box::from_raw(mode_cfg)) };
    }
    // SAFETY: `dev` was allocated via `Box::into_raw` in `drm_dev_alloc`.
    // For caller-allocated `drm_dev_init`, callers should use their own
    // `release` hook; we only free heap allocations created here.
    let _ = dev;
}

/// Initialise a caller-allocated `DrmDevice`.
#[unsafe(no_mangle)]
pub extern "C" fn drm_dev_init(
    dev: *mut DrmDevice,
    driver: *const DrmDriver,
    parent: *mut c_void,
) -> c_int {
    if dev.is_null() || driver.is_null() {
        return -EINVAL;
    }
    // SAFETY: caller provides a valid, exclusively owned `DrmDevice` and
    // a valid `DrmDriver` for the lifetime of the device.
    let features = unsafe { (*driver).driver_features };
    unsafe {
        core::ptr::write(
            dev,
            DrmDevice {
                refcount: Kref {
                    refcount: AtomicU32::new(0),
                },
                dev: parent,
                driver,
                dev_private: core::ptr::null_mut(),
                primary_minor: -1,
                render_minor: -1,
                registered: AtomicBool::new(false),
                unplugged: AtomicBool::new(false),
                driver_features: features,
                mode_config: core::ptr::null_mut(),
            },
        );
        kref_init(&mut (*dev).refcount);
    }
    0
}

/// Allocate and initialise a new `DrmDevice` with initial refcount 1.
#[unsafe(no_mangle)]
pub extern "C" fn drm_dev_alloc(driver: *const DrmDriver, parent: *mut c_void) -> *mut DrmDevice {
    if driver.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: `driver` is checked non-null and stays valid per C contract.
    let features = unsafe { (*driver).driver_features };
    let boxed = Box::new(DrmDevice {
        refcount: Kref {
            refcount: AtomicU32::new(1),
        },
        dev: parent,
        driver,
        dev_private: core::ptr::null_mut(),
        primary_minor: -1,
        render_minor: -1,
        registered: AtomicBool::new(false),
        unplugged: AtomicBool::new(false),
        driver_features: features,
        mode_config: core::ptr::null_mut(),
    });
    Box::into_raw(boxed)
}

/// `devm_drm_dev_alloc` runtime: allocate a zeroed driver object of `size`
/// bytes whose embedded `drm_device` lives at `member_offset`, initialise
/// that device, and register the container for release with `dev`.
///
/// Returns `ERR_PTR(-errno)` on failure.
#[unsafe(no_mangle)]
pub extern "C" fn drm_devm_alloc(
    dev: *mut c_void,
    driver: *const DrmDriver,
    size: usize,
    member_offset: usize,
) -> *mut c_void {
    if driver.is_null() || size == 0 {
        return (-EINVAL as isize) as *mut c_void;
    }
    let Some(end) = member_offset.checked_add(core::mem::size_of::<DrmDevice>()) else {
        return (-EINVAL as isize) as *mut c_void;
    };
    if end > size {
        return (-EINVAL as isize) as *mut c_void;
    }
    // SAFETY: kzalloc returns zeroed, 16-byte-aligned heap memory.
    let base = unsafe { ::linuxkpi::kzalloc(size, ::linuxkpi::GFP_KERNEL) };
    if base.is_null() {
        return (-ENOMEM as isize) as *mut c_void;
    }
    let ddev = unsafe { base.add(member_offset) } as *mut DrmDevice;
    let rc = drm_dev_init(ddev, driver, dev);
    if rc != 0 {
        // SAFETY: `base` was allocated above and has not been published.
        unsafe { ::linuxkpi::kfree(base) };
        return (rc as isize) as *mut c_void;
    }
    crate::linuxkpi::devres::record_mem(dev, base);
    base as *mut c_void
}

/// Take a reference on `dev`.
#[unsafe(no_mangle)]
pub extern "C" fn drm_dev_get(dev: *mut DrmDevice) {
    if dev.is_null() {
        return;
    }
    // SAFETY: `dev` is a live `DrmDevice` with refcount >= 1.
    unsafe { kref_get(&mut (*dev).refcount) };
}

/// Drop a reference on `dev`, running `driver->release` on the last put.
#[unsafe(no_mangle)]
pub extern "C" fn drm_dev_put(dev: *mut DrmDevice) {
    if dev.is_null() {
        return;
    }
    // SAFETY: caller owns one reference to `dev`.
    unsafe { kref_put(&mut (*dev).refcount, Some(drm_dev_kref_release)) };
}

/// Register a `DrmDevice` and assign primary (and optional render) minors.
#[unsafe(no_mangle)]
pub extern "C" fn drm_dev_register(dev: *mut DrmDevice, flags: usize) -> c_int {
    if dev.is_null() {
        return -EINVAL;
    }
    // SAFETY: caller holds a live reference to `dev`.
    let (drv, features) = unsafe { ((*dev).driver, (*dev).driver_features) };
    if drv.is_null() {
        return -EINVAL;
    }

    // Call optional driver `load` hook outside DRM_DEVICES lock.
    let load_cb = unsafe { (*drv).load };
    if let Some(load) = load_cb {
        let rc = load(dev, flags);
        if rc != 0 {
            return rc;
        }
    }

    let (primary, render) = {
        let mut reg = DRM_DEVICES.lock();
        if reg.minors.values().any(|e| e.dev == dev) {
            return 0;
        }
        let primary = reg.next_primary;
        reg.next_primary += 1;
        reg.minors.insert(primary, MinorEntry { dev, is_render: false });
        let render = if (features & DRIVER_RENDER) != 0 {
            let r = reg.next_render;
            reg.next_render += 1;
            reg.minors.insert(r, MinorEntry { dev, is_render: true });
            r
        } else {
            -1
        };
        (primary, render)
    };

    // SAFETY: `dev` is live and just registered.
    unsafe {
        (*dev).primary_minor = primary;
        (*dev).render_minor = render;
        (*dev).registered.store(true, Ordering::Release);
    }
    crate::dprintln!(
        "[kpi-drm] registered minor={} render={} features={:#x}",
        primary,
        render,
        features
    );
    0
}

/// Unregister a `DrmDevice` and mark it unplugged.
#[unsafe(no_mangle)]
pub extern "C" fn drm_dev_unregister(dev: *mut DrmDevice) {
    if dev.is_null() {
        return;
    }
    // SAFETY: caller holds a live reference to `dev`.
    let (primary, render, drv) = unsafe {
        (*dev).unplugged.store(true, Ordering::Release);
        (*dev).registered.store(false, Ordering::Release);
        ((*dev).primary_minor, (*dev).render_minor, (*dev).driver)
    };
    {
        let mut reg = DRM_DEVICES.lock();
        if primary >= 0 {
            reg.minors.remove(&primary);
        }
        if render >= 0 {
            reg.minors.remove(&render);
        }
    }
    if !drv.is_null() {
        // SAFETY: `drv` stays valid per C contract; invoked unlocked.
        if let Some(unload) = unsafe { (*drv).unload } {
            unload(dev);
        }
    }
}

/// Return true if `dev` has been unplugged or is NULL.
#[unsafe(no_mangle)]
pub extern "C" fn drm_dev_is_unplugged(dev: *const DrmDevice) -> bool {
    if dev.is_null() {
        return true;
    }
    // SAFETY: `dev` is non-null and live per caller contract.
    unsafe { (*dev).unplugged.load(Ordering::Acquire) }
}

/// Enter a DRM critical section; returns false if the device is unplugged.
#[unsafe(no_mangle)]
pub extern "C" fn drm_dev_enter(dev: *mut DrmDevice, idx: *mut c_int) -> bool {
    if drm_dev_is_unplugged(dev) {
        return false;
    }
    let d = DRM_ENTER_DEPTH.fetch_add(1, Ordering::AcqRel);
    if !idx.is_null() {
        // SAFETY: caller provided writable `idx` out-pointer.
        unsafe { *idx = d };
    }
    true
}

/// Exit a DRM critical section previously entered with `drm_dev_enter`.
#[unsafe(no_mangle)]
pub extern "C" fn drm_dev_exit(_idx: c_int) {
    DRM_ENTER_DEPTH.fetch_sub(1, Ordering::AcqRel);
}

/// Return whether `dev`'s driver advertises `DRIVER_ATOMIC`.
#[unsafe(no_mangle)]
pub extern "C" fn drm_drv_uses_atomic_modeset(dev: *const DrmDevice) -> bool {
    if dev.is_null() {
        return false;
    }
    // SAFETY: `dev` is non-null and live per caller contract.
    unsafe { ((*dev).driver_features & DRIVER_ATOMIC) != 0 }
}

/// Return true if `dev` has `feature` bit set.
#[unsafe(no_mangle)]
pub extern "C" fn drm_core_check_feature(dev: *const DrmDevice, feature: c_uint) -> bool {
    if dev.is_null() {
        return false;
    }
    // SAFETY: `dev` is non-null and live per caller contract.
    unsafe { ((*dev).driver_features & feature) == feature }
}

/// Number of currently registered DRM minors (primary + render).
pub fn registered_minor_count() -> usize {
    DRM_DEVICES.lock().minors.len()
}

/// Look up a registered device by minor number (does not take a ref).
pub fn lookup_minor(minor: c_int) -> Option<(*mut DrmDevice, bool)> {
    let reg = DRM_DEVICES.lock();
    reg.minors.get(&minor).map(|e| (e.dev, e.is_render))
}

/// Dispatch a driver-private DRM ioctl against `dev->driver->ioctls`.
///
/// Matches the full 32-bit `cmd` (`AGENTS.md §0`) and returns `-ENOTTY` when
/// no matching handler is registered (never `-EINVAL` or success).
pub fn dispatch_driver_ioctl(
    dev: *mut DrmDevice,
    file: *mut DrmFile,
    cmd: u32,
    data: *mut c_void,
) -> c_int {
    if dev.is_null() {
        return -ENODEV;
    }
    // SAFETY: `dev` is live per caller contract; `driver->ioctls` is a static
    // driver table of length `num_ioctls`.
    let (ioctls, num) = unsafe {
        let drv = (*dev).driver;
        if drv.is_null() {
            return -ENOTTY;
        }
        ((*drv).ioctls, (*drv).num_ioctls)
    };
    if ioctls.is_null() || num <= 0 {
        return -ENOTTY;
    }
    for i in 0..(num as usize) {
        // SAFETY: index is bounded by `num_ioctls`.
        let desc = unsafe { &*ioctls.add(i) };
        if desc.cmd == cmd {
            return match desc.func {
                Some(f) => f(dev, data, file),
                None => -ENOTTY,
            };
        }
    }
    -ENOTTY
}
