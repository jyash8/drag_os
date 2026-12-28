//! LinuxKPI DRM GEM VRAM helper (`include/drm/drm_gem_vram_helper.h`).
//!
//! Provides a minimal `drm_gem_vram_object` backing layer for VRAM-based
//! KMS drivers such as VirtualBox `vboxvideo` (PCI `80EE:BEEF`).
//!
//! Allocations use `alloc::alloc::alloc_zeroed` for now; once paired with
//! a PCI VRAM BAR / `gen_pool` allocator, `backing` can address the real
//! guest-heap/VRAM aperture without changing the C ABI.

use alloc::alloc::{Layout, alloc_zeroed, dealloc};
use alloc::boxed::Box;
use core::ffi::{c_int, c_void};
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use crate::linuxkpi::drm::gem::{DrmGemObject, drm_gem_object_init, drm_gem_object_put};
use crate::linuxkpi::drm::{DrmDevice, EINVAL, ENODEV};

/// Next synthetic mmap offset (page-aligned, starts above 0 so 0 means unset).
static NEXT_VRAM_OFFSET: AtomicU64 = AtomicU64::new(0x1000);

/// Minimal mirror of `struct drm_gem_vram_object`.
#[repr(C)]
pub struct DrmGemVramObject {
    pub bo: DrmGemObject,
    pub offset: i64,
    pub pin_count: AtomicU32,
    pub map_count: AtomicU32,
    pub kmap_addr: *mut c_void,
    pub backing: *mut u8,
    pub backing_layout_size: usize,
    pub backing_layout_align: usize,
    pub owns_backing: bool,
}

// SAFETY: atomic pin/map counts and embedded `DrmGemObject` atomic refcount.
unsafe impl Send for DrmGemVramObject {}
unsafe impl Sync for DrmGemVramObject {}

/// Allocate a zero-initialised `DrmGemVramObject` of `size` bytes.
#[unsafe(no_mangle)]
pub extern "C" fn drm_gem_vram_create(
    dev: *mut DrmDevice,
    size: usize,
    pg_align: usize,
) -> *mut DrmGemVramObject {
    if dev.is_null() || size == 0 {
        return core::ptr::null_mut();
    }
    let page = 4096usize;
    let rounded = size.saturating_add(page - 1) & !(page - 1);
    let align = if pg_align > 0 {
        pg_align.saturating_mul(page).max(page)
    } else {
        page
    };
    let align = align.next_power_of_two();
    let Ok(layout) = Layout::from_size_align(rounded, align) else {
        return core::ptr::null_mut();
    };
    // SAFETY: `layout` has non-zero size and power-of-two alignment.
    let backing = unsafe { alloc_zeroed(layout) };
    if backing.is_null() {
        return core::ptr::null_mut();
    }
    let offset = NEXT_VRAM_OFFSET.fetch_add(rounded as u64, Ordering::Relaxed) as i64;
    let gbo = Box::into_raw(Box::new(DrmGemVramObject {
        bo: DrmGemObject {
            refcount: crate::linuxkpi::kref::Kref {
                refcount: AtomicU32::new(0),
            },
            dev: core::ptr::null_mut(),
            size: 0,
            handle_count: AtomicU32::new(0),
            _pad: 0,
            resv: core::ptr::null_mut(),
            funcs: core::ptr::null(),
            vma_node: 0,
            import_attach: core::ptr::null_mut(),
            dma_buf: core::ptr::null_mut(),
        },
        offset,
        pin_count: AtomicU32::new(0),
        map_count: AtomicU32::new(0),
        kmap_addr: backing as *mut c_void,
        backing,
        backing_layout_size: rounded,
        backing_layout_align: align,
        owns_backing: true,
    }));
    // SAFETY: `gbo` was just allocated and is exclusively owned here.
    let rc = unsafe { drm_gem_object_init(dev, &mut (*gbo).bo, rounded) };
    if rc != 0 {
        unsafe {
            dealloc(backing, layout);
            drop(Box::from_raw(gbo));
        }
        return core::ptr::null_mut();
    }
    gbo
}

/// Drop a reference on `gbo`.
#[unsafe(no_mangle)]
pub extern "C" fn drm_gem_vram_put(gbo: *mut DrmGemVramObject) {
    if gbo.is_null() {
        return;
    }
    // SAFETY: `bo` is at offset 0 of `DrmGemVramObject`.
    unsafe { drm_gem_object_put(&mut (*gbo).bo) };
}

/// Free backing memory and the `DrmGemVramObject` itself (driver release helper).
#[unsafe(no_mangle)]
pub extern "C" fn drm_gem_vram_free(gbo: *mut DrmGemVramObject) {
    if gbo.is_null() {
        return;
    }
    // SAFETY: caller ensures refcount reached 0 and no live mappings remain.
    unsafe {
        if (*gbo).owns_backing && !(*gbo).backing.is_null() {
            if let Ok(layout) =
                Layout::from_size_align((*gbo).backing_layout_size, (*gbo).backing_layout_align)
            {
                dealloc((*gbo).backing, layout);
            }
            (*gbo).backing = core::ptr::null_mut();
        }
        drop(Box::from_raw(gbo));
    }
}

/// Pin `gbo` in VRAM (increments `pin_count`).
#[unsafe(no_mangle)]
pub extern "C" fn drm_gem_vram_pin(gbo: *mut DrmGemVramObject, _pl_flag: u64) -> c_int {
    if gbo.is_null() {
        return -EINVAL;
    }
    // SAFETY: `gbo` is live per caller contract.
    unsafe { (*gbo).pin_count.fetch_add(1, Ordering::AcqRel) };
    0
}

/// Unpin `gbo` (decrements `pin_count`; returns `-EINVAL` on underflow).
#[unsafe(no_mangle)]
pub extern "C" fn drm_gem_vram_unpin(gbo: *mut DrmGemVramObject) -> c_int {
    if gbo.is_null() {
        return -EINVAL;
    }
    // SAFETY: `gbo` is live per caller contract.
    let prev = unsafe { (*gbo).pin_count.load(Ordering::Acquire) };
    if prev == 0 {
        return -EINVAL;
    }
    unsafe { (*gbo).pin_count.fetch_sub(1, Ordering::AcqRel) };
    0
}

/// Return the VRAM byte offset assigned to `gbo`, or `-ENODEV` if NULL.
#[unsafe(no_mangle)]
pub extern "C" fn drm_gem_vram_offset(gbo: *mut DrmGemVramObject) -> i64 {
    if gbo.is_null() {
        return -(ENODEV as i64);
    }
    // SAFETY: `gbo` is live per caller contract.
    unsafe { (*gbo).offset }
}

/// Map `gbo` into kernel virtual address space and return the pointer.
#[unsafe(no_mangle)]
pub extern "C" fn drm_gem_vram_kmap(
    gbo: *mut DrmGemVramObject,
    is_iomem: *mut bool,
) -> *mut c_void {
    if gbo.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: `gbo` is live; `is_iomem` is optional out-pointer.
    unsafe {
        (*gbo).map_count.fetch_add(1, Ordering::AcqRel);
        if !is_iomem.is_null() {
            *is_iomem = false;
        }
        (*gbo).kmap_addr
    }
}

/// Unmap a previous `drm_gem_vram_kmap`.
#[unsafe(no_mangle)]
pub extern "C" fn drm_gem_vram_kunmap(gbo: *mut DrmGemVramObject) {
    if gbo.is_null() {
        return;
    }
    // SAFETY: `gbo` is live; clamp at 0 instead of wrapping.
    unsafe {
        let cur = (*gbo).map_count.load(Ordering::Acquire);
        if cur > 0 {
            (*gbo).map_count.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

/// Alias matching Linux 6.x `drm_gem_vram_vmap`.
#[unsafe(no_mangle)]
pub extern "C" fn drm_gem_vram_vmap(gbo: *mut DrmGemVramObject) -> *mut c_void {
    drm_gem_vram_kmap(gbo, core::ptr::null_mut())
}

/// Alias matching Linux 6.x `drm_gem_vram_vunmap`.
#[unsafe(no_mangle)]
pub extern "C" fn drm_gem_vram_vunmap(gbo: *mut DrmGemVramObject) {
    drm_gem_vram_kunmap(gbo);
}

/// Return the rounded backing size in bytes.
#[unsafe(no_mangle)]
pub extern "C" fn drm_gem_vram_size(gbo: *const DrmGemVramObject) -> usize {
    if gbo.is_null() {
        return 0;
    }
    // SAFETY: `gbo` is live per caller contract.
    unsafe { (*gbo).bo.size }
}
