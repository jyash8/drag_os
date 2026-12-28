//! LinuxKPI DRM GEM core (`include/drm/drm_gem.h`).
//!
//! Provides `drm_gem_object` refcounting and per-`drm_file` handle tables
//! (1-based `u32` handles, matching Linux's `idr` semantics).

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use core::ffi::{c_int, c_void};
use core::sync::atomic::AtomicU32;

use crate::linuxkpi::drm::{DrmDevice, DrmFile, EINVAL, ENOENT, ENOMEM};
use crate::linuxkpi::kref::{Kref, kref_get, kref_init, kref_put};
use crate::sync::spinlock::SpinLock;

/// Minimal mirror of `struct drm_gem_object`.
#[repr(C)]
pub struct DrmGemObject {
    pub refcount: Kref,
    pub dev: *mut DrmDevice,
    pub size: usize,
    pub handle_count: AtomicU32,
    pub _pad: u32,
    pub resv: *mut crate::linuxkpi::drm::dma_fence::DmaResv,
    pub funcs: *const c_void,
    pub vma_node: u64,
    pub import_attach: *mut c_void,
    pub dma_buf: *mut c_void,
}

// SAFETY: `DrmGemObject` uses atomic refcount and handle_count.
unsafe impl Send for DrmGemObject {}
unsafe impl Sync for DrmGemObject {}

/// Per-`drm_file` handle table mapping 1-based GEM handles to objects.
pub struct GemHandleTable {
    inner: SpinLock<HandleTableInner>,
}

struct HandleTableInner {
    next_handle: u32,
    map: BTreeMap<u32, *mut DrmGemObject>,
}

// SAFETY: `map` entries hold a `drm_gem_object_get` reference and are
// protected by the leaf `SpinLock`.
unsafe impl Send for HandleTableInner {}

impl GemHandleTable {
    pub fn new() -> Self {
        Self {
            inner: SpinLock::named(
                "KPI_DRM_GEM_HANDLES",
                HandleTableInner {
                    next_handle: 1,
                    map: BTreeMap::new(),
                },
            ),
        }
    }
}

fn ensure_handles(file_priv: *mut DrmFile) -> Result<*mut GemHandleTable, c_int> {
    if file_priv.is_null() {
        return Err(-EINVAL);
    }
    // SAFETY: caller passes a live `DrmFile`.
    let existing = unsafe { (*file_priv).handles };
    if !existing.is_null() {
        return Ok(existing);
    }
    let table = Box::into_raw(Box::new(GemHandleTable::new()));
    unsafe { (*file_priv).handles = table };
    Ok(table)
}

extern "C" fn gem_kref_release(kref: *mut Kref) {
    // SAFETY: `refcount` is at offset 0 of `DrmGemObject`.
    let obj = kref as *mut DrmGemObject;
    let free_cb = unsafe {
        let dev = (*obj).dev;
        if !dev.is_null() && !(*dev).driver.is_null() {
            (*(*dev).driver).gem_free_object
        } else {
            None
        }
    };
    if let Some(cb) = free_cb {
        cb(obj);
    }
}

/// Initialise a GEM object (caller-allocated) with refcount 1.
#[unsafe(no_mangle)]
pub extern "C" fn drm_gem_private_object_init(
    dev: *mut DrmDevice,
    obj: *mut DrmGemObject,
    size: usize,
) -> c_int {
    if dev.is_null() || obj.is_null() || size == 0 {
        return -EINVAL;
    }
    // SAFETY: caller provides a valid, uninitialised `DrmGemObject`.
    unsafe {
        (*obj).dev = dev;
        (*obj).size = size;
        (*obj).handle_count = AtomicU32::new(0);
        (*obj)._pad = 0;
        (*obj).resv = core::ptr::null_mut();
        (*obj).funcs = core::ptr::null();
        (*obj).vma_node = 0;
        (*obj).import_attach = core::ptr::null_mut();
        (*obj).dma_buf = core::ptr::null_mut();
        kref_init(&mut (*obj).refcount);
    }
    0
}

/// Alias for `drm_gem_private_object_init` (no shmem backing file yet).
#[unsafe(no_mangle)]
pub extern "C" fn drm_gem_object_init(
    dev: *mut DrmDevice,
    obj: *mut DrmGemObject,
    size: usize,
) -> c_int {
    drm_gem_private_object_init(dev, obj, size)
}

/// Increment GEM object refcount.
#[unsafe(no_mangle)]
pub extern "C" fn drm_gem_object_get(obj: *mut DrmGemObject) {
    if obj.is_null() {
        return;
    }
    // SAFETY: `obj` is live with refcount >= 1.
    unsafe { kref_get(&mut (*obj).refcount) };
}

/// Decrement GEM object refcount, invoking `driver->gem_free_object` at 0.
#[unsafe(no_mangle)]
pub extern "C" fn drm_gem_object_put(obj: *mut DrmGemObject) {
    if obj.is_null() {
        return;
    }
    // SAFETY: caller owns one reference to `obj`.
    unsafe { kref_put(&mut (*obj).refcount, Some(gem_kref_release)) };
}

/// Release hook (no shmem filp yet).
#[unsafe(no_mangle)]
pub extern "C" fn drm_gem_object_release(_obj: *mut DrmGemObject) {}

/// Create a 1-based userspace handle for `obj` in `file_priv`.
#[unsafe(no_mangle)]
pub extern "C" fn drm_gem_handle_create(
    file_priv: *mut DrmFile,
    obj: *mut DrmGemObject,
    handlep: *mut u32,
) -> c_int {
    if obj.is_null() || handlep.is_null() {
        return -EINVAL;
    }
    let table_ptr = match ensure_handles(file_priv) {
        Ok(t) => t,
        Err(e) => return e,
    };
    let handle = {
        // SAFETY: `table_ptr` is owned by `file_priv` and valid for this call.
        let table = unsafe { &*table_ptr };
        let mut g = table.inner.lock();
        let mut h = g.next_handle;
        if h == 0 {
            h = 1;
        }
        while g.map.contains_key(&h) {
            h = h.wrapping_add(1);
            if h == 0 {
                h = 1;
            }
            if h == g.next_handle {
                return -ENOMEM;
            }
        }
        g.next_handle = h.wrapping_add(1);
        g.map.insert(h, obj);
        h
    };
    drm_gem_object_get(obj);
    // SAFETY: `obj` is live; `handlep` is caller-owned writable out-pointer.
    unsafe {
        (*obj)
            .handle_count
            .fetch_add(1, core::sync::atomic::Ordering::AcqRel);
        *handlep = handle;
    }
    0
}

/// Look up a GEM object by handle in `file_priv`, returning a new ref.
#[unsafe(no_mangle)]
pub extern "C" fn drm_gem_object_lookup(
    file_priv: *mut DrmFile,
    handle: u32,
) -> *mut DrmGemObject {
    if file_priv.is_null() || handle == 0 {
        return core::ptr::null_mut();
    }
    // SAFETY: `file_priv` is live per caller contract.
    let table_ptr = unsafe { (*file_priv).handles };
    if table_ptr.is_null() {
        return core::ptr::null_mut();
    }
    let obj = {
        // SAFETY: `table_ptr` is live while `file_priv` is open.
        let table = unsafe { &*table_ptr };
        let g = table.inner.lock();
        g.map.get(&handle).copied().unwrap_or(core::ptr::null_mut())
    };
    if !obj.is_null() {
        drm_gem_object_get(obj);
    }
    obj
}

/// Delete a GEM handle from `file_priv` and drop the handle's reference.
#[unsafe(no_mangle)]
pub extern "C" fn drm_gem_handle_delete(file_priv: *mut DrmFile, handle: u32) -> c_int {
    if file_priv.is_null() || handle == 0 {
        return -EINVAL;
    }
    // SAFETY: `file_priv` is live per caller contract.
    let table_ptr = unsafe { (*file_priv).handles };
    if table_ptr.is_null() {
        return -ENOENT;
    }
    let obj = {
        // SAFETY: `table_ptr` is live while `file_priv` is open.
        let table = unsafe { &*table_ptr };
        let mut g = table.inner.lock();
        g.map.remove(&handle)
    };
    let Some(obj) = obj else {
        return -ENOENT;
    };
    // SAFETY: `obj` is live because the table owned a reference.
    unsafe {
        (*obj)
            .handle_count
            .fetch_sub(1, core::sync::atomic::Ordering::AcqRel);
    }
    drm_gem_object_put(obj);
    0
}
