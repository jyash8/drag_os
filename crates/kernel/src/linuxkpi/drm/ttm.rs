//! LinuxKPI DRM TTM memory manager (`include/drm/ttm/*.h`).
//!
//! Provides a minimal, real Translation Table Manager (TTM) foundation for
//! 3D DRM drivers (`vmwgfx`, `i915`/`xe`, `nouveau`):
//! - Placement domains (`SYSTEM`, `TT`, `VRAM`, `PRIV`) and `TtmPlacement`.
//! - `TtmDevice` and `TtmResourceManager` backed by a coalescing interval
//!   range allocator (page-granular, power-of-two alignment).
//! - `TtmBufferObject` embedding `DrmGemObject` at offset 0 for GEM interop,
//!   pin/unpin tracking, zeroed backing allocation for `SYSTEM`/`TT`, and
//!   `kmap`/`kunmap` reference tracking.
//!
//! # Lock ordering (`AGENTS.md §1`)
//! `RangeAllocator` locks inside `TtmResourceManager` are leaf `SpinLock`s.
//! Driver callbacks (`TtmDeviceFuncs`) are always invoked outside every lock.

use alloc::alloc::{Layout, alloc_zeroed, dealloc};
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::ffi::{c_int, c_uint, c_void};
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use crate::linuxkpi::drm::dma_fence::{
    DMA_RESV_USAGE_WRITE, DmaResv, dma_resv_fini, dma_resv_init, dma_resv_lock,
    dma_resv_test_signaled, dma_resv_trylock, dma_resv_unlock, dma_resv_wait_timeout,
};
use crate::linuxkpi::drm::gem::{DrmGemObject, drm_gem_object_init, drm_gem_object_put};
use crate::linuxkpi::drm::{EINVAL, ENOMEM, ENOSPC};
use crate::linuxkpi::kref::Kref;
use crate::sync::spinlock::SpinLock;

pub const PAGE_SIZE: usize = 4096;

// Linux `enum ttm_pl_type` memory placement domains (`ttm_placement.h`).
pub const TTM_PL_SYSTEM: u32 = 0;
pub const TTM_PL_TT: u32 = 1;
pub const TTM_PL_VRAM: u32 = 2;
pub const TTM_PL_PRIV: u32 = 3;
pub const TTM_NUM_MEM_TYPES: usize = 8;

// Placement flags.
pub const TTM_PL_FLAG_CONTIGUOUS: u32 = 1 << 0;
pub const TTM_PL_FLAG_TOPDOWN: u32 = 1 << 1;
pub const TTM_PL_FLAG_DESIRED: u32 = 1 << 2;
pub const TTM_PL_FLAG_FALLBACK: u32 = 1 << 3;
pub const TTM_MAX_BO_PRIORITY: u32 = 4;

// Linux `enum ttm_bo_type`.
pub const TTM_BO_TYPE_DEVICE: u32 = 0;
pub const TTM_BO_TYPE_KERNEL: u32 = 1;
pub const TTM_BO_TYPE_SG: u32 = 2;

/// Mirror of `struct ttm_place` (`include/drm/ttm/ttm_placement.h`).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct TtmPlace {
    pub fpfn: u32,
    pub lpfn: u32,
    pub mem_type: u32,
    pub flags: u32,
}

/// Mirror of `struct ttm_placement` (`include/drm/ttm/ttm_placement.h`).
#[repr(C)]
pub struct TtmPlacement {
    pub num_placement: c_uint,
    pub _pad: u32,
    pub placement: *const TtmPlace,
}

/// Mirror of `struct ttm_operation_ctx` (`include/drm/ttm/ttm_bo.h`).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct TtmOperationCtx {
    pub interruptible: bool,
    pub no_wait_gpu: bool,
    pub gfp_retry_mayfail: bool,
    pub allow_res_evict: bool,
    pub force_alloc: bool,
    pub _pad: [u8; 3],
    pub bytes_moved: u64,
    pub resv: *mut DmaResv,
}

/// Coalescing free-list range allocator operating in page units.
struct RangeAllocator {
    total_pages: u64,
    free_ranges: Vec<(u64, u64)>, // sorted, non-overlapping (start_pfn, len_pages)
}

impl RangeAllocator {
    fn new(total_pages: u64) -> Self {
        let mut free_ranges = Vec::new();
        if total_pages > 0 {
            free_ranges.push((0, total_pages));
        }
        Self {
            total_pages,
            free_ranges,
        }
    }

    fn alloc(&mut self, pages: u64, align: u64, fpfn: u64, lpfn: u64) -> Option<u64> {
        if pages == 0 {
            return None;
        }
        let align = align.max(1);
        let limit = if lpfn == 0 || lpfn > self.total_pages {
            self.total_pages
        } else {
            lpfn
        };

        for idx in 0..self.free_ranges.len() {
            let (start, len) = self.free_ranges[idx];
            let end = start.saturating_add(len);
            let lo = start.max(fpfn);
            let rem = lo % align;
            let aligned_start = if rem == 0 { lo } else { lo.saturating_add(align - rem) };
            let hi = end.min(limit);
            if aligned_start.checked_add(pages).is_some_and(|e| e <= hi) {
                let alloc_end = aligned_start + pages;
                // Replace the chosen free range with up to two remainders.
                self.free_ranges.remove(idx);
                if alloc_end < end {
                    self.free_ranges.insert(idx, (alloc_end, end - alloc_end));
                }
                if aligned_start > start {
                    self.free_ranges.insert(idx, (start, aligned_start - start));
                }
                return Some(aligned_start);
            }
        }
        None
    }

    fn free(&mut self, start: u64, pages: u64) {
        if pages == 0 {
            return;
        }
        let end = start.saturating_add(pages);
        let pos = self
            .free_ranges
            .iter()
            .position(|&(s, _)| s > start)
            .unwrap_or(self.free_ranges.len());
        self.free_ranges.insert(pos, (start, pages));

        // Coalesce with next range if adjacent.
        if pos + 1 < self.free_ranges.len() {
            let (ns, nl) = self.free_ranges[pos + 1];
            if end == ns {
                self.free_ranges[pos].1 = self.free_ranges[pos].1.saturating_add(nl);
                self.free_ranges.remove(pos + 1);
            }
        }
        // Coalesce with previous range if adjacent.
        if pos > 0 {
            let (ps, pl) = self.free_ranges[pos - 1];
            let (cs, cl) = self.free_ranges[pos];
            if ps.saturating_add(pl) == cs {
                self.free_ranges[pos - 1].1 = pl.saturating_add(cl);
                self.free_ranges.remove(pos);
            }
        }
    }
}

/// Opaque Rust state backing `TtmResourceManager`.
pub struct TtmRangeManState {
    inner: SpinLock<RangeManInner>,
}

struct RangeManInner {
    alloc: RangeAllocator,
    lru: Vec<*mut TtmBufferObject>,
}

// SAFETY: raw BO pointers in `lru` are guarded by the leaf SpinLock and removed
// when the resource is freed.
unsafe impl Send for RangeManInner {}
unsafe impl Sync for RangeManInner {}

/// Mirror of `struct ttm_resource_manager` (`include/drm/ttm/ttm_resource.h`).
#[repr(C)]
pub struct TtmResourceManager {
    pub use_type: bool,
    pub use_tt: bool,
    pub _pad: [u8; 6],
    pub size: u64,
    pub usage: AtomicU64,
    pub state: *mut TtmRangeManState,
    pub func: *const c_void,
}

// SAFETY: `state` wraps a leaf `SpinLock<RangeAllocator>`; `usage` is atomic.
unsafe impl Send for TtmResourceManager {}
unsafe impl Sync for TtmResourceManager {}

/// Mirror of `struct ttm_bus_placement` (`include/drm/ttm/ttm_resource.h`).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct TtmBusPlacement {
    pub offset: u64,
    pub caching: u32,
    pub is_iomem: bool,
    pub _pad: [u8; 3],
}

/// Mirror of `struct ttm_resource` (`include/drm/ttm/ttm_resource.h`).
#[repr(C)]
pub struct TtmResource {
    pub start: u64,
    pub size: usize,
    pub mem_type: u32,
    pub placement: u32,
    pub bus_addr: u64,
    pub bo: *mut TtmBufferObject,
    pub man: *mut TtmResourceManager,
    pub bus: TtmBusPlacement,
}

/// Mirror of `struct ttm_device_funcs` (`include/drm/ttm/ttm_device.h`).
#[repr(C)]
pub struct TtmDeviceFuncs {
    pub evict_flags: Option<extern "C" fn(*mut TtmBufferObject, *mut TtmPlacement)>,
    pub move_: Option<
        extern "C" fn(
            *mut TtmBufferObject,
            bool,
            *mut TtmOperationCtx,
            *mut TtmResource,
            *mut TtmPlace,
        ) -> c_int,
    >,
    pub delete_mem_notify: Option<extern "C" fn(*mut TtmBufferObject)>,
    pub io_mem_reserve: Option<extern "C" fn(*mut TtmDevice, *mut TtmResource) -> c_int>,
    pub io_mem_free: Option<extern "C" fn(*mut TtmDevice, *mut TtmResource)>,
    pub ttm_tt_populate: Option<extern "C" fn(*mut TtmDevice, *mut c_void, *mut TtmOperationCtx) -> c_int>,
    pub ttm_tt_create: Option<extern "C" fn(*mut TtmBufferObject, u32) -> *mut c_void>,
    pub ttm_tt_unpopulate: Option<extern "C" fn(*mut TtmDevice, *mut c_void)>,
    pub ttm_tt_destroy: Option<extern "C" fn(*mut TtmDevice, *mut c_void)>,
    pub eviction_valuable: Option<extern "C" fn(*mut TtmBufferObject, *const TtmPlace) -> bool>,
    pub swap_notify: Option<extern "C" fn(*mut TtmBufferObject)>,
}

/// Mirror of `struct ttm_device` (`include/drm/ttm/ttm_device.h`).
#[repr(C)]
pub struct TtmDevice {
    pub funcs: *const TtmDeviceFuncs,
    pub dev_mapping: *mut c_void,
    pub vma_manager: *mut c_void,
    pub man_drv: [*mut TtmResourceManager; TTM_NUM_MEM_TYPES],
    pub use_dma_alloc: bool,
    pub use_dma32: bool,
    pub _pad: [u8; 6],
    pub pool: *mut c_void,
}

// SAFETY: driver owns lifetime; resource managers use atomic counters and leaf locks.
unsafe impl Send for TtmDevice {}
unsafe impl Sync for TtmDevice {}

/// Mirror of `struct ttm_buffer_object` (`include/drm/ttm/ttm_bo.h`).
#[repr(C)]
pub struct TtmBufferObject {
    pub base: DrmGemObject,
    pub bdev: *mut TtmDevice,
    pub bo_type: u32,
    pub page_alignment: u32,
    pub resource: *mut TtmResource,
    pub mem_type: u32,
    pub pin_count: AtomicU32,
    pub offset: u64,
    pub backing: *mut u8,
    pub backing_size: usize,
    pub backing_align: usize,
    pub owns_backing: bool,
    pub _pad: [u8; 3],
    pub kmap_ref: AtomicU32,
    pub kmap_addr: *mut c_void,
    pub destroy: Option<extern "C" fn(*mut TtmBufferObject)>,
    pub resv: *mut DmaResv,
    pub owns_resv: bool,
    pub _pad_resv: [u8; 3],
    pub priority: u32,
    pub ttm: *mut c_void,
}

// SAFETY: embedded `DrmGemObject` uses atomic refcounting; pin/kmap counts are atomic.
unsafe impl Send for TtmBufferObject {}
unsafe impl Sync for TtmBufferObject {}

/// Mirror of `struct ttm_bo_kmap_obj` (`include/drm/ttm/ttm_bo.h`).
#[repr(C)]
pub struct TtmBoKmapObj {
    pub bo: *mut TtmBufferObject,
    pub virtual_: *mut c_void,
    pub is_iomem: bool,
    pub _pad: [u8; 7],
}

// Compile-time layout assertions mirrored by `_Static_assert` in C headers.
const _: () = {
    assert!(core::mem::size_of::<TtmPlace>() == 16);
    assert!(core::mem::size_of::<TtmPlacement>() == 16);
    assert!(core::mem::size_of::<TtmOperationCtx>() == 24);
    assert!(core::mem::size_of::<TtmResourceManager>() == 40);
    assert!(core::mem::size_of::<TtmResource>() == 64);
    assert!(core::mem::size_of::<TtmDeviceFuncs>() == 88);
    assert!(core::mem::size_of::<TtmDevice>() == 104);
    assert!(core::mem::offset_of!(TtmBufferObject, base) == 0);
    assert!(core::mem::size_of::<TtmBoKmapObj>() == 24);
};

fn round_up_pages(bytes: usize) -> usize {
    bytes.saturating_add(PAGE_SIZE - 1) / PAGE_SIZE
}

fn allocate_backing(size: usize, page_alignment: u32) -> Result<(*mut u8, usize, usize), c_int> {
    let rounded = size.saturating_add(PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
    let align = if page_alignment > 0 {
        (page_alignment as usize)
            .saturating_mul(PAGE_SIZE)
            .max(PAGE_SIZE)
    } else {
        PAGE_SIZE
    }
    .next_power_of_two();
    let layout = Layout::from_size_align(rounded, align).map_err(|_| -EINVAL)?;
    // SAFETY: `layout` has non-zero size (rounded >= PAGE_SIZE) and power-of-two align.
    let ptr = unsafe { alloc_zeroed(layout) };
    if ptr.is_null() {
        return Err(-ENOMEM);
    }
    Ok((ptr, rounded, align))
}

unsafe fn free_backing(ptr: *mut u8, size: usize, align: usize) {
    if ptr.is_null() || size == 0 || align == 0 {
        return;
    }
    if let Ok(layout) = Layout::from_size_align(size, align) {
        // SAFETY: caller guarantees `ptr` was allocated with this exact `layout`.
        unsafe { dealloc(ptr, layout) };
    }
}

/// Initialise a `TtmDevice`.
#[unsafe(no_mangle)]
pub extern "C" fn ttm_device_init(
    bdev: *mut TtmDevice,
    funcs: *const TtmDeviceFuncs,
    _dev: *mut c_void,
    mapping: *mut c_void,
    vma_manager: *mut c_void,
    use_dma_alloc: bool,
    use_dma32: bool,
) -> c_int {
    if bdev.is_null() {
        return -EINVAL;
    }
    // SAFETY: caller provides a valid writable `TtmDevice`.
    unsafe {
        core::ptr::write(
            bdev,
            TtmDevice {
                funcs,
                dev_mapping: mapping,
                vma_manager,
                man_drv: [core::ptr::null_mut(); TTM_NUM_MEM_TYPES],
                use_dma_alloc,
                use_dma32,
                _pad: [0; 6],
                pool: core::ptr::null_mut(),
            },
        );
    }
    0
}

/// Tear down a `TtmDevice` and any remaining range managers.
#[unsafe(no_mangle)]
pub extern "C" fn ttm_device_fini(bdev: *mut TtmDevice) {
    if bdev.is_null() {
        return;
    }
    for mem_type in 0..TTM_NUM_MEM_TYPES {
        let _ = ttm_range_man_fini(bdev, mem_type as u32);
    }
}

/// Initialise a range-backed `TtmResourceManager` for `mem_type`.
#[unsafe(no_mangle)]
pub extern "C" fn ttm_range_man_init(
    bdev: *mut TtmDevice,
    mem_type: u32,
    use_tt: bool,
    size: u64,
) -> c_int {
    if bdev.is_null() || (mem_type as usize) >= TTM_NUM_MEM_TYPES {
        return -EINVAL;
    }
    let pages = size.saturating_add((PAGE_SIZE as u64) - 1) / (PAGE_SIZE as u64);
    let state = Box::into_raw(Box::new(TtmRangeManState {
        inner: SpinLock::named(
            "KPI_TTM_RANGE_MAN",
            RangeManInner {
                alloc: RangeAllocator::new(pages),
                lru: Vec::new(),
            },
        ),
    }));
    let man = Box::into_raw(Box::new(TtmResourceManager {
        use_type: true,
        use_tt,
        _pad: [0; 6],
        size: pages.saturating_mul(PAGE_SIZE as u64),
        usage: AtomicU64::new(0),
        state,
        func: core::ptr::null(),
    }));
    // SAFETY: `bdev` is valid and `mem_type < TTM_NUM_MEM_TYPES`.
    unsafe {
        let prev = (*bdev).man_drv[mem_type as usize];
        if !prev.is_null() {
            let _ = ttm_range_man_fini(bdev, mem_type);
        }
        (*bdev).man_drv[mem_type as usize] = man;
    }
    0
}

/// Destroy a range-backed `TtmResourceManager`.
#[unsafe(no_mangle)]
pub extern "C" fn ttm_range_man_fini(bdev: *mut TtmDevice, mem_type: u32) -> c_int {
    if bdev.is_null() || (mem_type as usize) >= TTM_NUM_MEM_TYPES {
        return -EINVAL;
    }
    // SAFETY: `bdev` is valid and exclusively tearing down `mem_type`.
    let man = unsafe {
        let m = (*bdev).man_drv[mem_type as usize];
        (*bdev).man_drv[mem_type as usize] = core::ptr::null_mut();
        m
    };
    if man.is_null() {
        return 0;
    }
    // SAFETY: `man` and `man.state` were allocated with `Box::into_raw` in `ttm_range_man_init`.
    unsafe {
        if !(*man).state.is_null() {
            drop(Box::from_raw((*man).state));
        }
        drop(Box::from_raw(man));
    }
    0
}

/// Allocate a `TtmResource` from the manager for `place.mem_type`.
#[unsafe(no_mangle)]
pub extern "C" fn ttm_resource_alloc(
    bo: *mut TtmBufferObject,
    place: *const TtmPlace,
    res_out: *mut *mut TtmResource,
) -> c_int {
    if bo.is_null() || place.is_null() || res_out.is_null() {
        return -EINVAL;
    }
    // SAFETY: caller provides live `bo` and `place`.
    let (bdev, size, align, p) = unsafe {
        (
            (*bo).bdev,
            (*bo).base.size,
            (*bo).page_alignment.max(1) as u64,
            *place,
        )
    };
    if bdev.is_null() || (p.mem_type as usize) >= TTM_NUM_MEM_TYPES {
        return -EINVAL;
    }
    let pages = round_up_pages(size) as u64;
    // SAFETY: `bdev` is live and `p.mem_type` is in bounds.
    let man = unsafe { (*bdev).man_drv[p.mem_type as usize] };
    let start_pfn = if !man.is_null() {
        // SAFETY: `man` is live while attached to `bdev`.
        let state = unsafe { (*man).state };
        if state.is_null() {
            return -EINVAL;
        }
        // SAFETY: `state` wraps a leaf SpinLock.
        let pfn = unsafe {
            let mut g = (*state).inner.lock();
            let pfn = g.alloc.alloc(pages, align, p.fpfn as u64, p.lpfn as u64);
            if pfn.is_some() {
                if !g.lru.contains(&bo) {
                    g.lru.push(bo);
                }
            }
            pfn
        };
        let Some(pfn) = pfn else {
            return -ENOSPC;
        };
        unsafe { (*man).usage.fetch_add(pages.saturating_mul(PAGE_SIZE as u64), Ordering::Relaxed) };
        pfn
    } else {
        // Unmanaged SYSTEM placement: no fixed aperture slot required.
        0
    };

    let res = Box::into_raw(Box::new(TtmResource {
        start: start_pfn,
        size,
        mem_type: p.mem_type,
        placement: p.flags,
        bus_addr: start_pfn.saturating_mul(PAGE_SIZE as u64),
        bo,
        man,
        bus: TtmBusPlacement {
            offset: start_pfn.saturating_mul(PAGE_SIZE as u64),
            caching: 0,
            is_iomem: false,
            _pad: [0; 3],
        },
    }));
    // SAFETY: caller provided writable `res_out`.
    unsafe { *res_out = res };
    0
}

/// Free a `TtmResource` previously returned by `ttm_resource_alloc`.
#[unsafe(no_mangle)]
pub extern "C" fn ttm_resource_free(bo: *mut TtmBufferObject, res_slot: *mut *mut TtmResource) {
    if res_slot.is_null() {
        return;
    }
    // SAFETY: caller owns `res_slot`.
    let res = unsafe {
        let r = *res_slot;
        *res_slot = core::ptr::null_mut();
        r
    };
    if res.is_null() {
        return;
    }
    // SAFETY: `res` was allocated by `ttm_resource_alloc`.
    let (start, size, man) = unsafe { ((*res).start, (*res).size, (*res).man) };
    let pages = round_up_pages(size) as u64;
    if !man.is_null() {
        // SAFETY: `man` outlives resources allocated from it.
        let state = unsafe { (*man).state };
        if !state.is_null() {
            unsafe {
                let mut g = (*state).inner.lock();
                g.alloc.free(start, pages);
                if let Some(pos) = g.lru.iter().position(|&b| b == bo) {
                    g.lru.remove(pos);
                }
            }
        }
        unsafe {
            (*man)
                .usage
                .fetch_sub(pages.saturating_mul(PAGE_SIZE as u64), Ordering::Relaxed);
        }
    }
    let _ = bo;
    // SAFETY: `res` was allocated via `Box::into_raw`.
    unsafe { drop(Box::from_raw(res)) };
}

/// Assign `new_mem` as `bo`'s resource without copying data.
#[unsafe(no_mangle)]
pub extern "C" fn ttm_bo_move_null(bo: *mut TtmBufferObject, new_mem: *mut TtmResource) {
    if bo.is_null() {
        return;
    }
    // SAFETY: caller holds exclusive ownership of `bo` during move.
    unsafe {
        if !(*bo).resource.is_null() && (*bo).resource != new_mem {
            let mut old = (*bo).resource;
            ttm_resource_free(bo, &mut old);
        }
        (*bo).resource = new_mem;
        if !new_mem.is_null() {
            (*bo).mem_type = (*new_mem).mem_type;
            (*bo).offset = (*new_mem).bus_addr;
            (*new_mem).bo = bo;
        }
    }
}

/// Move `bo` to the tail (most-recently-used) of its current manager's LRU list.
#[unsafe(no_mangle)]
pub extern "C" fn ttm_bo_move_to_lru_tail(bo: *mut TtmBufferObject) {
    if bo.is_null() {
        return;
    }
    // SAFETY: caller holds a live `bo`.
    let res = unsafe { (*bo).resource };
    if res.is_null() {
        return;
    }
    let man = unsafe { (*res).man };
    if man.is_null() {
        return;
    }
    let state = unsafe { (*man).state };
    if state.is_null() {
        return;
    }
    unsafe {
        let mut g = (*state).inner.lock();
        if let Some(pos) = g.lru.iter().position(|&b| b == bo) {
            let entry = g.lru.remove(pos);
            g.lru.push(entry);
        } else {
            g.lru.push(bo);
        }
    }
}

/// Attempt to evict the oldest unpinned BO from `man` (skipping `exclude`).
///
/// Drops the manager lock before invoking driver `evict_flags`/`move_` hooks.
fn evict_one_from_man(
    bdev: *mut TtmDevice,
    man: *mut TtmResourceManager,
    exclude: *mut TtmBufferObject,
) -> bool {
    if bdev.is_null() || man.is_null() {
        return false;
    }
    let state = unsafe { (*man).state };
    if state.is_null() {
        return false;
    }
    let victim = unsafe {
        let mut g = (*state).inner.lock();
        let pos = g
            .lru
            .iter()
            .position(|&b| !b.is_null() && b != exclude && (*b).pin_count.load(Ordering::Acquire) == 0);
        pos.map(|idx| g.lru.remove(idx))
    };
    let Some(victim) = victim else {
        return false;
    };

    // Wait for any pending GPU work on the victim before moving its memory.
    let _ = ttm_bo_wait(victim, false, false);

    // Optional driver `evict_flags` + `move_` hooks (always invoked unlocked).
    let (evict_fn, move_fn) = unsafe {
        if !(*bdev).funcs.is_null() {
            ((*(*bdev).funcs).evict_flags, (*(*bdev).funcs).move_)
        } else {
            (None, None)
        }
    };
    let mut evict_place = TtmPlace {
        fpfn: 0,
        lpfn: 0,
        mem_type: TTM_PL_SYSTEM,
        flags: TTM_PL_FLAG_FALLBACK,
    };
    let mut evict_placement = TtmPlacement {
        num_placement: 1,
        _pad: 0,
        placement: &evict_place,
    };
    if let Some(ev) = evict_fn {
        ev(victim, &mut evict_placement);
    }
    // Allocate a fallback resource (usually SYSTEM) and commit the move.
    let mut dst_res: *mut TtmResource = core::ptr::null_mut();
    let target_place = unsafe {
        if evict_placement.num_placement > 0 && !evict_placement.placement.is_null() {
            *evict_placement.placement
        } else {
            evict_place
        }
    };
    evict_place = target_place;
    let rc = ttm_resource_alloc(victim, &evict_place, &mut dst_res);
    if rc == 0 {
        if let Some(move_cb) = move_fn {
            let mut ctx = TtmOperationCtx {
                interruptible: false,
                no_wait_gpu: false,
                gfp_retry_mayfail: false,
                allow_res_evict: false,
                force_alloc: false,
                _pad: [0; 3],
                bytes_moved: 0,
                resv: core::ptr::null_mut(),
            };
            let mrc = move_cb(victim, true, &mut ctx, dst_res, &mut evict_place);
            if mrc != 0 {
                ttm_resource_free(victim, &mut dst_res);
                return false;
            }
        }
        if unsafe { (*victim).resource } != dst_res {
            ttm_bo_move_null(victim, dst_res);
        }
        true
    } else {
        // Fallback: release the evicted resource cleanly so space is reclaimed.
        let mut old = unsafe { (*victim).resource };
        unsafe { (*victim).resource = core::ptr::null_mut() };
        ttm_resource_free(victim, &mut old);
        unsafe { (*victim).mem_type = TTM_PL_SYSTEM };
        true
    }
}

/// Evict all unpinned buffer objects currently residing in `mem_type`.
#[unsafe(no_mangle)]
pub extern "C" fn ttm_resource_manager_evict_all(bdev: *mut TtmDevice, mem_type: u32) -> c_int {
    if bdev.is_null() || (mem_type as usize) >= TTM_NUM_MEM_TYPES {
        return -EINVAL;
    }
    let man = unsafe { (*bdev).man_drv[mem_type as usize] };
    if man.is_null() {
        return 0;
    }
    let mut evicted = 0usize;
    while evict_one_from_man(bdev, man, core::ptr::null_mut()) {
        evicted += 1;
        if evicted > 4096 {
            break;
        }
    }
    0
}

/// Validate `bo` against `placement`, allocating a matching resource if needed.
///
/// On `-ENOSPC`, attempts LRU eviction of unpinned BOs from the target manager
/// before failing.
#[unsafe(no_mangle)]
pub extern "C" fn ttm_bo_validate(
    bo: *mut TtmBufferObject,
    placement: *mut TtmPlacement,
    ctx: *mut TtmOperationCtx,
) -> c_int {
    if bo.is_null() || placement.is_null() {
        return -EINVAL;
    }
    // SAFETY: caller passes live `bo` and `placement`.
    let (count, ptr) = unsafe { ((*placement).num_placement as usize, (*placement).placement) };
    if count == 0 || ptr.is_null() {
        return -EINVAL;
    }
    // SAFETY: caller guarantees `ptr` points to `count` valid `TtmPlace` entries.
    let places = unsafe { core::slice::from_raw_parts(ptr, count) };

    // Fast path: already placed in an accepted memory type.
    let current = unsafe { (*bo).resource };
    if !current.is_null() {
        let cur_type = unsafe { (*current).mem_type };
        if places.iter().any(|p| p.mem_type == cur_type) {
            ttm_bo_move_to_lru_tail(bo);
            return 0;
        }
    }

    let allow_evict = if !ctx.is_null() {
        unsafe { (*ctx).allow_res_evict }
    } else {
        true
    };
    let bdev = unsafe { (*bo).bdev };

    let mut last_err = -ENOSPC;
    for place in places {
        let mut new_res: *mut TtmResource = core::ptr::null_mut();
        let mut rc = ttm_resource_alloc(bo, place, &mut new_res);
        if rc == -ENOSPC && allow_evict && !bdev.is_null() && (place.mem_type as usize) < TTM_NUM_MEM_TYPES {
            let man = unsafe { (*bdev).man_drv[place.mem_type as usize] };
            for _ in 0..16 {
                if !evict_one_from_man(bdev, man, bo) {
                    break;
                }
                rc = ttm_resource_alloc(bo, place, &mut new_res);
                if rc == 0 {
                    break;
                }
            }
        }
        if rc != 0 {
            last_err = rc;
            continue;
        }
        // Check optional driver `move_` hook (always invoked outside locks).
        let move_fn = unsafe {
            if !bdev.is_null() && !(*bdev).funcs.is_null() {
                (*(*bdev).funcs).move_
            } else {
                None
            }
        };
        if let Some(move_cb) = move_fn {
            let mut default_ctx = TtmOperationCtx {
                interruptible: false,
                no_wait_gpu: false,
                gfp_retry_mayfail: false,
                allow_res_evict: false,
                force_alloc: false,
                _pad: [0; 3],
                bytes_moved: 0,
                resv: core::ptr::null_mut(),
            };
            let ctx_ptr = if ctx.is_null() {
                &mut default_ctx as *mut TtmOperationCtx
            } else {
                ctx
            };
            let mrc = move_cb(bo, false, ctx_ptr, new_res, place as *const TtmPlace as *mut TtmPlace);
            if mrc != 0 {
                ttm_resource_free(bo, &mut new_res);
                return mrc;
            }
            // If driver did not attach `new_res` itself, commit with null move.
            if unsafe { (*bo).resource } != new_res {
                ttm_bo_move_null(bo, new_res);
            }
        } else {
            ttm_bo_move_null(bo, new_res);
        }
        ttm_bo_move_to_lru_tail(bo);
        return 0;
    }
    last_err
}

/// Initialise and validate a caller-allocated `TtmBufferObject`.
#[unsafe(no_mangle)]
pub extern "C" fn ttm_bo_init_validate(
    bdev: *mut TtmDevice,
    bo: *mut TtmBufferObject,
    bo_type: u32,
    placement: *mut TtmPlacement,
    alignment: u32,
    ctx: *mut TtmOperationCtx,
    destroy: Option<extern "C" fn(*mut TtmBufferObject)>,
) -> c_int {
    if bdev.is_null() || bo.is_null() || placement.is_null() {
        return -EINVAL;
    }
    // SAFETY: `bo` is caller-allocated and `bo.base.size` holds requested size.
    let req_size = unsafe { (*bo).base.size };
    let req_dev = unsafe { (*bo).base.dev };
    if req_size == 0 {
        return -EINVAL;
    }
    let (backing, bsize, balign) = match allocate_backing(req_size, alignment) {
        Ok(v) => v,
        Err(e) => return e,
    };

    // SAFETY: caller owns `bo` exclusively during init.
    unsafe {
        (*bo).bdev = bdev;
        (*bo).bo_type = bo_type;
        (*bo).page_alignment = alignment.max(1);
        (*bo).resource = core::ptr::null_mut();
        (*bo).mem_type = TTM_PL_SYSTEM;
        (*bo).pin_count = AtomicU32::new(0);
        (*bo).offset = 0;
        (*bo).backing = backing;
        (*bo).backing_size = bsize;
        (*bo).backing_align = balign;
        (*bo).owns_backing = true;
        (*bo)._pad = [0; 3];
        (*bo).kmap_ref = AtomicU32::new(0);
        (*bo).kmap_addr = backing as *mut c_void;
        (*bo).destroy = destroy;
        if (*bo).resv.is_null() {
            let resv = Box::into_raw(Box::new(DmaResv {
                seq: AtomicU64::new(0),
                state: core::ptr::null_mut(),
            }));
            dma_resv_init(resv);
            (*bo).resv = resv;
            (*bo).owns_resv = true;
        } else {
            (*bo).owns_resv = false;
        }
        (*bo)._pad_resv = [0; 3];
        (*bo).priority = 0;
        (*bo).ttm = core::ptr::null_mut();
        if (*bo).base.refcount.refcount.load(Ordering::Relaxed) == 0 && !req_dev.is_null() {
            let _ = drm_gem_object_init(req_dev, &mut (*bo).base, bsize);
        } else {
            (*bo).base.size = bsize;
            if (*bo).base.refcount.refcount.load(Ordering::Relaxed) == 0 {
                (*bo).base.refcount = Kref {
                    refcount: AtomicU32::new(1),
                };
            }
        }
    }

    let rc = ttm_bo_validate(bo, placement, ctx);
    if rc != 0 {
        // SAFETY: init failed before publishing `bo`.
        unsafe {
            free_backing(backing, bsize, balign);
            (*bo).backing = core::ptr::null_mut();
            (*bo).kmap_addr = core::ptr::null_mut();
            (*bo).owns_backing = false;
        }
        return rc;
    }
    0
}

/// Drop a reference on `bo`, freeing its resource and backing memory on final release.
#[unsafe(no_mangle)]
pub extern "C" fn ttm_bo_put(bo: *mut TtmBufferObject) {
    if bo.is_null() {
        return;
    }
    // SAFETY: `bo` is live with refcount >= 1.
    let prev = unsafe { (*bo).base.refcount.refcount.load(Ordering::Acquire) };
    if prev > 1 {
        unsafe { drm_gem_object_put(&mut (*bo).base) };
        return;
    }
    // Final ref: run driver delete_mem_notify, release resource and backing memory.
    let (delete_notify, destroy_cb) = unsafe {
        let dn = if !(*bo).bdev.is_null() && !(*(*bo).bdev).funcs.is_null() {
            (*(*(*bo).bdev).funcs).delete_mem_notify
        } else {
            None
        };
        (dn, (*bo).destroy)
    };
    if let Some(cb) = delete_notify {
        cb(bo);
    }
    // SAFETY: no other live references remain.
    unsafe {
        if !(*bo).resource.is_null() {
            let mut r = (*bo).resource;
            (*bo).resource = core::ptr::null_mut();
            ttm_resource_free(bo, &mut r);
        }
        if (*bo).owns_backing && !(*bo).backing.is_null() {
            free_backing((*bo).backing, (*bo).backing_size, (*bo).backing_align);
            (*bo).backing = core::ptr::null_mut();
            (*bo).kmap_addr = core::ptr::null_mut();
            (*bo).owns_backing = false;
        }
        if (*bo).owns_resv && !(*bo).resv.is_null() {
            let r = (*bo).resv;
            (*bo).resv = core::ptr::null_mut();
            (*bo).owns_resv = false;
            dma_resv_fini(r);
            drop(Box::from_raw(r));
        }
    }
    if let Some(d) = destroy_cb {
        d(bo);
    } else {
        unsafe { drm_gem_object_put(&mut (*bo).base) };
    }
}

/// Pin `bo` in its current placement.
#[unsafe(no_mangle)]
pub extern "C" fn ttm_bo_pin(bo: *mut TtmBufferObject) {
    if bo.is_null() {
        return;
    }
    // SAFETY: `bo` is live per caller contract.
    unsafe { (*bo).pin_count.fetch_add(1, Ordering::AcqRel) };
}

/// Unpin `bo` and bump it to the LRU tail when pin count drops to 0.
#[unsafe(no_mangle)]
pub extern "C" fn ttm_bo_unpin(bo: *mut TtmBufferObject) {
    if bo.is_null() {
        return;
    }
    // SAFETY: `bo` is live per caller contract.
    let became_unpinned = unsafe {
        (*bo)
            .pin_count
            .try_update(Ordering::AcqRel, Ordering::Acquire, |c| {
                if c > 0 { Some(c - 1) } else { None }
            })
            .is_ok_and(|prev| prev == 1)
    };
    if became_unpinned {
        ttm_bo_move_to_lru_tail(bo);
    }
}

/// Map `num_pages` starting at `start_page` of `bo` into kernel virtual space.
#[unsafe(no_mangle)]
pub extern "C" fn ttm_bo_kmap(
    bo: *mut TtmBufferObject,
    start_page: usize,
    num_pages: usize,
    map: *mut TtmBoKmapObj,
) -> c_int {
    if bo.is_null() || map.is_null() || num_pages == 0 {
        return -EINVAL;
    }
    // SAFETY: caller provides live `bo` and writable `map`.
    let (base_addr, size, mem_type) = unsafe {
        ((*bo).kmap_addr as *mut u8, (*bo).base.size, (*bo).mem_type)
    };
    let byte_off = start_page.saturating_mul(PAGE_SIZE);
    let byte_len = num_pages.saturating_mul(PAGE_SIZE);
    if base_addr.is_null() || byte_off.saturating_add(byte_len) > size {
        return -EINVAL;
    }
    unsafe {
        (*bo).kmap_ref.fetch_add(1, Ordering::AcqRel);
        (*map).bo = bo;
        (*map).virtual_ = base_addr.add(byte_off) as *mut c_void;
        (*map).is_iomem = mem_type == TTM_PL_VRAM;
        (*map)._pad = [0; 7];
    }
    0
}

/// Unmap a previously created `TtmBoKmapObj`.
#[unsafe(no_mangle)]
pub extern "C" fn ttm_bo_kunmap(map: *mut TtmBoKmapObj) {
    if map.is_null() {
        return;
    }
    // SAFETY: caller owns `map`.
    let bo = unsafe {
        let b = (*map).bo;
        (*map).bo = core::ptr::null_mut();
        (*map).virtual_ = core::ptr::null_mut();
        (*map).is_iomem = false;
        b
    };
    if !bo.is_null() {
        unsafe {
            let _ = (*bo)
                .kmap_ref
                .try_update(Ordering::AcqRel, Ordering::Acquire, |c| {
                    if c > 0 { Some(c - 1) } else { None }
                });
        }
    }
}

/// Wait for pending GPU work recorded in `bo->resv`.
///
/// When `no_wait` is true, returns `-EBUSY` (`-16`) if any write/kernel fence
/// is still unsignaled; otherwise waits via `dma_resv_wait_timeout`.
#[unsafe(no_mangle)]
pub extern "C" fn ttm_bo_wait(
    bo: *mut TtmBufferObject,
    interruptible: bool,
    no_wait: bool,
) -> c_int {
    if bo.is_null() {
        return -EINVAL;
    }
    // SAFETY: `bo` is live per caller contract.
    let resv = unsafe { (*bo).resv };
    if resv.is_null() {
        return 0;
    }
    if no_wait {
        if !dma_resv_test_signaled(resv, DMA_RESV_USAGE_WRITE) {
            return -16; // -EBUSY
        }
        return 0;
    }
    let rem = dma_resv_wait_timeout(resv, DMA_RESV_USAGE_WRITE, interruptible, 100_000);
    if rem <= 0 { -16 } else { 0 }
}

/// Increment reference count on `bo` (Linux v6.12 `ttm_bo_get`).
#[unsafe(no_mangle)]
pub extern "C" fn ttm_bo_get(bo: *mut TtmBufferObject) -> *mut TtmBufferObject {
    if bo.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: `base` is at offset 0 of `TtmBufferObject`.
    unsafe { crate::linuxkpi::drm::gem::drm_gem_object_get(&mut (*bo).base) };
    bo
}

/// Wait for pending GPU work on `bo` honoring `ctx` flags (Linux v6.12 `ttm_bo_wait_ctx`).
#[unsafe(no_mangle)]
pub extern "C" fn ttm_bo_wait_ctx(
    bo: *mut TtmBufferObject,
    ctx: *mut TtmOperationCtx,
) -> c_int {
    let (intr, no_wait) = if !ctx.is_null() {
        // SAFETY: caller provides live `ctx`.
        unsafe { ((*ctx).interruptible, (*ctx).no_wait_gpu) }
    } else {
        (false, false)
    };
    ttm_bo_wait(bo, intr, no_wait)
}

/// Reserve `bo`'s underlying `DmaResv` lock (Linux v6.12 `ttm_bo_reserve`).
#[unsafe(no_mangle)]
pub extern "C" fn ttm_bo_reserve(
    bo: *mut TtmBufferObject,
    _interruptible: bool,
    no_wait: bool,
    ticket: *mut c_void,
) -> c_int {
    if bo.is_null() {
        return -EINVAL;
    }
    // SAFETY: `bo` is live per caller contract.
    let resv = unsafe { (*bo).resv };
    if resv.is_null() {
        return 0;
    }
    if no_wait {
        if dma_resv_trylock(resv) { 0 } else { -16 } // -EBUSY
    } else {
        dma_resv_lock(resv, ticket)
    }
}

/// Release `bo`'s underlying `DmaResv` lock (Linux v6.12 `ttm_bo_unreserve`).
#[unsafe(no_mangle)]
pub extern "C" fn ttm_bo_unreserve(bo: *mut TtmBufferObject) {
    if bo.is_null() {
        return;
    }
    // SAFETY: `bo` is live per caller contract.
    let resv = unsafe { (*bo).resv };
    if !resv.is_null() {
        dma_resv_unlock(resv);
    }
}
