//! LinuxKPI DRM PRIME / `dma_buf` import-export and `iosys_map` vmap helpers
//! (`drivers/gpu/drm/drm_prime.c`, `drivers/gpu/drm/ttm/ttm_bo.c`).
//!
//! # Lock ordering (`AGENTS.md §1`)
//! `PRIME_TABLE` is a leaf `SpinLock`. GEM/TTM calls (`drm_gem_object_lookup`,
//! `drm_gem_handle_create`, `ttm_bo_kmap`, `ttm_bo_kunmap`) always run outside
//! `PRIME_TABLE`.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::ffi::{c_int, c_uint, c_ulong, c_void};
use core::sync::atomic::{AtomicI32, Ordering};

use crate::linuxkpi::drm::gem::{
    DrmGemObject, drm_gem_handle_create, drm_gem_object_get, drm_gem_object_lookup,
    drm_gem_object_put,
};
use crate::linuxkpi::drm::ttm::{TtmBoKmapObj, TtmBufferObject, ttm_bo_kmap, ttm_bo_kunmap};
use crate::linuxkpi::drm::{DrmDevice, DrmFile, EINVAL, ENOENT, EOPNOTSUPP};
use crate::sync::spinlock::SpinLock;

/// Mirror of `struct iosys_map` (`include/linux/iosys-map.h`).
#[repr(C)]
pub struct IosysMap {
    pub vaddr: *mut c_void,
    pub is_iomem: bool,
    pub _pad: [u8; 7],
}

// SAFETY: `IosysMap` is a plain value struct carrying a mapped address.
unsafe impl Send for IosysMap {}
unsafe impl Sync for IosysMap {}

const _: () = {
    assert!(core::mem::size_of::<IosysMap>() == 16);
};

// Dedicated PRIME fd namespace so exported DMA-BUF handles never collide with
// low POSIX file descriptor numbers until wired into the VFS fd table.
const PRIME_FD_BASE: i32 = 0x4000;
static NEXT_PRIME_FD: AtomicI32 = AtomicI32::new(PRIME_FD_BASE);

struct PrimeEntry {
    obj: *mut DrmGemObject,
}

// SAFETY: each entry owns one `drm_gem_object_get` reference under the leaf lock.
unsafe impl Send for PrimeEntry {}
unsafe impl Sync for PrimeEntry {}

static PRIME_TABLE: SpinLock<BTreeMap<i32, PrimeEntry>> =
    SpinLock::named("KPI_DRM_PRIME", BTreeMap::new());

/// Map a TTM buffer object into kernel virtual address space using `IosysMap`
/// (Linux `ttm_bo_vmap`).
#[unsafe(no_mangle)]
pub extern "C" fn ttm_bo_vmap(bo: *mut TtmBufferObject, map: *mut IosysMap) -> c_int {
    if bo.is_null() || map.is_null() {
        return -EINVAL;
    }
    // SAFETY: `bo` is live per caller contract.
    let size = unsafe { (*bo).backing_size };
    let num_pages = (size.saturating_add(4095) / 4096).max(1);
    let mut kmap = TtmBoKmapObj {
        bo: core::ptr::null_mut(),
        virtual_: core::ptr::null_mut(),
        is_iomem: false,
        _pad: [0; 7],
    };
    let rc = ttm_bo_kmap(bo, 0, num_pages, &mut kmap);
    if rc != 0 {
        // SAFETY: `map` is writable per caller contract.
        unsafe {
            (*map).vaddr = core::ptr::null_mut();
            (*map).is_iomem = false;
        }
        return rc;
    }
    // SAFETY: `map` is writable per caller contract.
    unsafe {
        (*map).vaddr = kmap.virtual_;
        (*map).is_iomem = kmap.is_iomem;
    }
    0
}

/// Undo a previous `ttm_bo_vmap` mapping (Linux `ttm_bo_vunmap`).
#[unsafe(no_mangle)]
pub extern "C" fn ttm_bo_vunmap(bo: *mut TtmBufferObject, map: *mut IosysMap) {
    if map.is_null() {
        return;
    }
    // SAFETY: `map` is writable per caller contract.
    let (vaddr, is_iomem) = unsafe { ((*map).vaddr, (*map).is_iomem) };
    if !bo.is_null() && !vaddr.is_null() {
        let mut kmap = TtmBoKmapObj {
            bo,
            virtual_: vaddr,
            is_iomem,
            _pad: [0; 7],
        };
        ttm_bo_kunmap(&mut kmap);
    }
    // SAFETY: `map` is writable per caller contract.
    unsafe {
        (*map).vaddr = core::ptr::null_mut();
        (*map).is_iomem = false;
    }
}

/// Map a DMA-BUF object (backed by a `TtmBufferObject` in this KPI) into
/// kernel virtual space (Linux `dma_buf_vmap`).
#[unsafe(no_mangle)]
pub extern "C" fn dma_buf_vmap(dmabuf: *mut c_void, map: *mut IosysMap) -> c_int {
    if dmabuf.is_null() || map.is_null() {
        if !map.is_null() {
            // SAFETY: `map` is writable.
            unsafe {
                (*map).vaddr = core::ptr::null_mut();
                (*map).is_iomem = false;
            }
        }
        return -EOPNOTSUPP;
    }
    ttm_bo_vmap(dmabuf as *mut TtmBufferObject, map)
}

/// Release a previous `dma_buf_vmap` mapping (Linux `dma_buf_vunmap`).
#[unsafe(no_mangle)]
pub extern "C" fn dma_buf_vunmap(dmabuf: *mut c_void, map: *mut IosysMap) {
    if dmabuf.is_null() || map.is_null() {
        return;
    }
    ttm_bo_vunmap(dmabuf as *mut TtmBufferObject, map);
}

/// Export a GEM handle to a PRIME DMA-BUF fd
/// (Linux `drm_gem_prime_handle_to_fd`).
#[unsafe(no_mangle)]
pub extern "C" fn drm_gem_prime_handle_to_fd(
    _dev: *mut DrmDevice,
    file_priv: *mut DrmFile,
    handle: u32,
    _flags: u32,
    prime_fd: *mut c_int,
) -> c_int {
    if file_priv.is_null() || prime_fd.is_null() {
        return -EINVAL;
    }
    let obj = drm_gem_object_lookup(file_priv, handle);
    if obj.is_null() {
        return -ENOENT;
    }
    // `drm_gem_object_lookup` already returns an owning ref; store it directly.
    let fd = NEXT_PRIME_FD.fetch_add(1, Ordering::Relaxed);
    PRIME_TABLE.lock().insert(fd, PrimeEntry { obj });
    // SAFETY: caller provides writable `prime_fd`.
    unsafe { *prime_fd = fd };
    0
}

/// Import a PRIME DMA-BUF fd into a per-file GEM handle
/// (Linux `drm_gem_prime_fd_to_handle`).
#[unsafe(no_mangle)]
pub extern "C" fn drm_gem_prime_fd_to_handle(
    _dev: *mut DrmDevice,
    file_priv: *mut DrmFile,
    prime_fd: c_int,
    handle: *mut u32,
) -> c_int {
    if file_priv.is_null() || handle.is_null() {
        return -EINVAL;
    }
    let obj = {
        let table = PRIME_TABLE.lock();
        let Some(entry) = table.get(&prime_fd) else {
            return -ENOENT;
        };
        drm_gem_object_get(entry.obj);
        entry.obj
    };
    let rc = drm_gem_handle_create(file_priv, obj, handle);
    // Drop our temporary lookup ref; `handle_create` owns its own ref on success.
    drm_gem_object_put(obj);
    rc
}

/// Mirror of `struct sg_table` in `vmwgfx_kpi_ext.h` (16 bytes).
#[repr(C)]
pub struct SgTable {
    pub sgl: *mut c_void,
    pub nents: c_uint,
    pub orig_nents: c_uint,
}

/// Internal scatter-gather entry stored in `SgTable.sgl`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SgEntry {
    pub page: *mut c_void,
    pub dma_addr: u64,
    pub length: u32,
    pub offset: u32,
}

// SAFETY: `SgTable` and `SgEntry` are plain value containers transferred by pointer.
unsafe impl Send for SgTable {}
unsafe impl Sync for SgTable {}
unsafe impl Send for SgEntry {}
unsafe impl Sync for SgEntry {}

const _: () = {
    assert!(core::mem::size_of::<SgTable>() == 16);
    assert!(core::mem::size_of::<SgEntry>() == 24);
};

/// Build a scatter-gather table from an array of page pointers
/// (Linux `sg_alloc_table_from_pages_segment`).
#[unsafe(no_mangle)]
pub extern "C" fn sg_alloc_table_from_pages_segment(
    sgt: *mut SgTable,
    pages: *mut *mut c_void,
    n_pages: c_uint,
    offset: c_uint,
    size: c_ulong,
    _max_segment: c_uint,
    _gfp: c_uint,
) -> c_int {
    if sgt.is_null() {
        return -EINVAL;
    }
    if n_pages == 0 || pages.is_null() {
        // SAFETY: caller provides writable `sgt`.
        unsafe {
            (*sgt).sgl = core::ptr::null_mut();
            (*sgt).nents = 0;
            (*sgt).orig_nents = 0;
        }
        return 0;
    }
    let mut entries = Vec::with_capacity(n_pages as usize);
    let mut remaining = size as usize;
    for i in 0..(n_pages as usize) {
        // SAFETY: caller provides `n_pages` readable page pointers.
        let page = unsafe { *pages.add(i) };
        let dma_addr = if !page.is_null() {
            crate::linuxkpi::mm::page_to_phys(page as *mut crate::linuxkpi::mm::Page)
        } else {
            0
        };
        let pg_off = if i == 0 { offset } else { 0 };
        let chunk = if remaining == 0 {
            4096u32
        } else {
            remaining.min(4096 - (pg_off as usize).min(4096)) as u32
        };
        remaining = remaining.saturating_sub(chunk as usize);
        entries.push(SgEntry {
            page,
            dma_addr,
            length: chunk,
            offset: pg_off,
        });
    }
    let boxed: Box<[SgEntry]> = entries.into_boxed_slice();
    let ptr = Box::into_raw(boxed) as *mut SgEntry;
    // SAFETY: caller provides writable `sgt`.
    unsafe {
        (*sgt).sgl = ptr as *mut c_void;
        (*sgt).nents = n_pages;
        (*sgt).orig_nents = n_pages;
    }
    0
}

/// Free the entry buffer backing `sgt` (Linux `sg_free_table`).
#[unsafe(no_mangle)]
pub extern "C" fn sg_free_table(sgt: *mut SgTable) {
    if sgt.is_null() {
        return;
    }
    // SAFETY: `sgl` was allocated as `Box<[SgEntry]>` of length `orig_nents`.
    let (sgl, orig_nents) = unsafe {
        let s = (*sgt).sgl;
        let n = (*sgt).orig_nents as usize;
        (*sgt).sgl = core::ptr::null_mut();
        (*sgt).nents = 0;
        (*sgt).orig_nents = 0;
        (s, n)
    };
    if !sgl.is_null() && orig_nents > 0 {
        // SAFETY: exact pointer/length pair produced by `Box::into_raw` above.
        unsafe {
            let slice = core::ptr::slice_from_raw_parts_mut(sgl as *mut SgEntry, orig_nents);
            drop(Box::from_raw(slice));
        }
    }
}

/// Allocate and populate an `SgTable` from a page array
/// (Linux `drm_prime_pages_to_sg`).
#[unsafe(no_mangle)]
pub extern "C" fn drm_prime_pages_to_sg(
    _dev: *mut c_void,
    pages: *mut *mut c_void,
    nr_pages: c_uint,
) -> *mut SgTable {
    if pages.is_null() || nr_pages == 0 {
        return core::ptr::null_mut();
    }
    let sgt = Box::into_raw(Box::new(SgTable {
        sgl: core::ptr::null_mut(),
        nents: 0,
        orig_nents: 0,
    }));
    let size = (nr_pages as c_ulong).saturating_mul(4096);
    if sg_alloc_table_from_pages_segment(sgt, pages, nr_pages, 0, size, 65536, 0) != 0 {
        // SAFETY: `sgt` was just allocated with `Box::into_raw`.
        unsafe { drop(Box::from_raw(sgt)) };
        return core::ptr::null_mut();
    }
    sgt
}

/// Copy page pointers from an `SgTable` into `pages`
/// (Linux `drm_prime_sg_to_page_array`).
#[unsafe(no_mangle)]
pub extern "C" fn drm_prime_sg_to_page_array(
    sgt: *const SgTable,
    pages: *mut *mut c_void,
    max_pages: c_int,
) -> c_int {
    if sgt.is_null() || pages.is_null() || max_pages <= 0 {
        return 0;
    }
    // SAFETY: `sgt` is valid and `sgl` has `orig_nents` entries.
    let (sgl, count) = unsafe { ((*sgt).sgl as *const SgEntry, (*sgt).orig_nents as usize) };
    if sgl.is_null() {
        return 0;
    }
    let n = count.min(max_pages as usize);
    for i in 0..n {
        // SAFETY: bounded by `min(orig_nents, max_pages)`.
        unsafe { *pages.add(i) = (*sgl.add(i)).page };
    }
    0
}

/// Copy DMA addresses from an `SgTable` into `addrs`
/// (Linux `drm_prime_sg_to_dma_addr_array`).
#[unsafe(no_mangle)]
pub extern "C" fn drm_prime_sg_to_dma_addr_array(
    sgt: *const SgTable,
    addrs: *mut u64,
    max_pages: c_int,
) -> c_int {
    if sgt.is_null() || addrs.is_null() || max_pages <= 0 {
        return 0;
    }
    // SAFETY: `sgt` is valid and `sgl` has `nents` entries.
    let (sgl, count) = unsafe { ((*sgt).sgl as *const SgEntry, (*sgt).nents as usize) };
    if sgl.is_null() {
        return 0;
    }
    let n = count.min(max_pages as usize);
    for i in 0..n {
        // SAFETY: bounded by `min(nents, max_pages)`.
        unsafe { *addrs.add(i) = (*sgl.add(i)).dma_addr };
    }
    0
}

/// Validate a DMA-BUF mmap request against its backing `TtmBufferObject`
/// (Linux `dma_buf_mmap`).
#[unsafe(no_mangle)]
pub extern "C" fn dma_buf_mmap(
    dmabuf: *mut c_void,
    vma: *mut c_void,
    pgoff: c_ulong,
) -> c_int {
    if dmabuf.is_null() || vma.is_null() {
        return -EINVAL;
    }
    let bo = dmabuf as *mut TtmBufferObject;
    // SAFETY: `bo` is backed by a live `TtmBufferObject` in this KPI.
    let (backing, backing_size) = unsafe { ((*bo).backing, (*bo).backing_size) };
    if backing.is_null() || backing_size == 0 {
        return -EOPNOTSUPP;
    }
    let byte_off = (pgoff as usize).saturating_mul(4096);
    if byte_off >= backing_size {
        return -EINVAL;
    }
    0
}

/// Mirror of `struct sg_dma_page_iter.base` in `vmwgfx_kpi_ext.h`.
#[repr(C)]
pub struct SgPageIterBase {
    pub sg: *mut c_void,
    pub sg_pgoffset: c_uint,
    pub max_ents: c_uint,
}

/// Mirror of `struct sg_dma_page_iter` in `vmwgfx_kpi_ext.h` (40 bytes).
#[repr(C)]
pub struct SgDmaPageIter {
    pub base: SgPageIterBase,
    pub sg: *mut c_void,
    pub sg_pgoffset: c_uint,
    pub max_ents: c_uint,
    pub dma_address: u64,
}

// SAFETY: plain value struct manipulated by caller's iterator loop.
unsafe impl Send for SgDmaPageIter {}
unsafe impl Sync for SgDmaPageIter {}

const _: () = {
    assert!(core::mem::size_of::<SgPageIterBase>() == 16);
    assert!(core::mem::size_of::<SgDmaPageIter>() == 40);
};

static DMA_MAX_SEG_SIZES: SpinLock<BTreeMap<usize, u32>> =
    SpinLock::named("KPI_DMA_MAX_SEG", BTreeMap::new());

/// Initialise a scatter-gather DMA page iterator
/// (Linux `__sg_page_iter_start`).
#[unsafe(no_mangle)]
pub extern "C" fn __sg_page_iter_start(
    it: *mut SgDmaPageIter,
    sgl: *mut c_void,
    nents: c_uint,
    pgoff: c_ulong,
) {
    if it.is_null() {
        return;
    }
    let off = pgoff as c_uint;
    // SAFETY: caller provides writable `it`.
    unsafe {
        (*it).base.sg = sgl;
        (*it).base.sg_pgoffset = off;
        (*it).base.max_ents = nents;
        (*it).sg = sgl;
        (*it).sg_pgoffset = off;
        (*it).max_ents = nents;
        (*it).dma_address = 0;
    }
}

/// Advance a scatter-gather DMA page iterator to the next entry
/// (Linux `__sg_page_iter_dma_next`).
#[unsafe(no_mangle)]
pub extern "C" fn __sg_page_iter_dma_next(it: *mut SgDmaPageIter) -> bool {
    if it.is_null() {
        return false;
    }
    // SAFETY: `it` is initialized by `__sg_page_iter_start` and `sg` points to
    // an `SgEntry` array of length `max_ents`.
    unsafe {
        let sgl = (*it).sg as *const SgEntry;
        let idx = (*it).sg_pgoffset as usize;
        let max = (*it).max_ents as usize;
        if sgl.is_null() || idx >= max {
            return false;
        }
        (*it).dma_address = (*sgl.add(idx)).dma_addr;
        (*it).sg_pgoffset = (idx + 1) as c_uint;
        (*it).base.sg_pgoffset = (*it).sg_pgoffset;
        true
    }
}

/// Return the current DMA address from `it` (Linux `sg_page_iter_dma_address`).
#[unsafe(no_mangle)]
pub extern "C" fn sg_page_iter_dma_address(it: *const SgDmaPageIter) -> u64 {
    if it.is_null() {
        return 0;
    }
    // SAFETY: caller provides live `it`.
    unsafe { (*it).dma_address }
}

/// Map all entries of `sgt` for DMA (Linux `dma_map_sgtable`).
#[unsafe(no_mangle)]
pub extern "C" fn dma_map_sgtable(
    dev: *mut c_void,
    sgt: *mut SgTable,
    dir: c_int,
    _attrs: c_ulong,
) -> c_int {
    if sgt.is_null() {
        return -EINVAL;
    }
    // SAFETY: `sgt` is valid and `sgl` holds `orig_nents` `SgEntry` items.
    let (sgl, orig_nents) = unsafe { ((*sgt).sgl as *mut SgEntry, (*sgt).orig_nents as usize) };
    if sgl.is_null() || orig_nents == 0 {
        unsafe { (*sgt).nents = 0 };
        return 0;
    }
    for i in 0..orig_nents {
        // SAFETY: bounded by `orig_nents`.
        let entry = unsafe { &mut *sgl.add(i) };
        if !entry.page.is_null() {
            let mapped = crate::linuxkpi::dma::dma_map_page(
                dev,
                entry.page,
                entry.offset as usize,
                entry.length as usize,
                dir,
            );
            if mapped != 0 {
                entry.dma_addr = mapped;
            }
        }
    }
    unsafe { (*sgt).nents = orig_nents as c_uint };
    0
}

/// Unmap all mapped entries of `sgt` (Linux `dma_unmap_sgtable`).
#[unsafe(no_mangle)]
pub extern "C" fn dma_unmap_sgtable(
    dev: *mut c_void,
    sgt: *mut SgTable,
    dir: c_int,
    _attrs: c_ulong,
) {
    if sgt.is_null() {
        return;
    }
    // SAFETY: `sgt` is valid and `sgl` holds `nents` mapped `SgEntry` items.
    let (sgl, nents) = unsafe { ((*sgt).sgl as *const SgEntry, (*sgt).nents as usize) };
    if sgl.is_null() || nents == 0 {
        return;
    }
    for i in 0..nents {
        // SAFETY: bounded by `nents`.
        let entry = unsafe { &*sgl.add(i) };
        if entry.dma_addr != 0 {
            crate::linuxkpi::dma::dma_unmap_page(
                dev,
                entry.dma_addr,
                entry.length as usize,
                dir,
            );
        }
    }
}

/// Record the maximum DMA segment size for `dev` (Linux `dma_set_max_seg_size`).
#[unsafe(no_mangle)]
pub extern "C" fn dma_set_max_seg_size(dev: *mut c_void, size: c_uint) -> c_int {
    if size == 0 {
        return -EINVAL;
    }
    DMA_MAX_SEG_SIZES.lock().insert(dev as usize, size);
    0
}

/// Query the maximum DMA segment size for `dev` (Linux `dma_get_max_seg_size`).
#[unsafe(no_mangle)]
pub extern "C" fn dma_get_max_seg_size(dev: *mut c_void) -> c_uint {
    DMA_MAX_SEG_SIZES
        .lock()
        .get(&(dev as usize))
        .copied()
        .unwrap_or(65536)
}
