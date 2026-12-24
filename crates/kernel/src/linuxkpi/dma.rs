//! Kernel-side definitions for `include/linux/dma-mapping.h`:
//! coherent allocation plus the streaming map/unmap/sync calls,
//! under the header's documented v1 model (x86_64, no IOMMU,
//! identity mapping).
//!
//! # Mapping model (identity, HHDM-based — stated, not assumed)
//!
//! - `dma_alloc_coherent` allocates physically contiguous frames
//!   from `crate::memory::FRAME_ALLOCATOR` (`alloc_pages`), zeroes
//!   them, and returns the HHDM CPU address (`HHDM_BASE + phys`,
//!   AGENTS.md §16.5: all physical memory is HHDM-mapped); the
//!   device-visible DMA address is the physical address. The
//!   pre-existing `crate::memory::dma::dma_alloc_coherent` helper
//!   does the same frame allocation (phys-only return); this file
//!   calls `FRAME_ALLOCATOR` directly so alloc/free stay visibly
//!   paired and checked in one place.
//! - `dma_map_single` translates the buffer's kernel virtual address
//!   to its physical address by walking the **current** address
//!   space's page tables (`Mapper::translate` over `read_cr3()`): the
//!   kernel half of every address space is shared, so this resolves
//!   the HHDM direct map, slab/heap blocks, the vmalloc window,
//!   module text and device MMIO alike. It validates that the whole
//!   `[ptr, ptr + size)` range is mapped and physically **contiguous**
//!   (the identity model hands the device one bus address for the
//!   range, so a range spanning non-adjacent frames would make the
//!   device read/write the wrong memory) and returns the physical
//!   base address. Any failure returns `DMA_MAPPING_ERROR`. The old
//!   `ptr - HHDM_BASE` shortcut was only correct for the direct map and
//!   silently mis-mapped every other kernel VA (heap blocks included,
//!   since the slab hands out HHDM aliases of buddy frames); the walk
//!   is the general translation and takes no locks.
//! - Streaming syncs validate their arguments (overflow, bogus
//!   direction, `DMA_MAPPING_ERROR` handle) and are then true
//!   no-ops: x86 DMA is cache-coherent and the mapping is identity,
//!   so there is no cache maintenance to perform (the header
//!   anticipates exactly this). One compiler fence keeps the
//!   ordering explicit. Validation failures panic — the void
//!   return has no error channel, and silently accepting a bad
//!   unmap/sync would hide a driver bug.
//!
//! # Contracts pinned here
//!
//! - `dma_alloc_coherent` with a NULL `dma_handle` panics (Linux
//!   would dereference it). Allocation failure (including size 0
//!   and size overflow) returns NULL and stores
//!   `DMA_MAPPING_ERROR` in `*dma_handle` (the header leaves the
//!   out-param undefined on failure; setting it is a compatible
//!   superset).
//! - `dma_free_coherent` pairs by the same `size`; it cross-checks
//!   `cpu_addr == HHDM_BASE + dma_handle` and panics on mismatch
//!   (freeing the wrong frames corrupts the allocator). A NULL
//!   `cpu_addr` is a no-op (size is then ignored, matching the
//!   usual free-NULL tolerance documented here).
//! - `struct device *dev` is ignored by all six entry points: the
//!   device model does not exist yet (header: forward-declared
//!   only), and the single no-IOMMU machine-wide model has no
//!   per-device translation to consult. `gfp` is likewise accepted
//!   and ignored — the DragOS global allocator never parks, the
//!   same documented divergence as the `slab.h` placeholder bits.
//! - Callers must not hold `FRAME_ALLOCATOR` (alloc/free take it
//!   briefly, leaf-style, AGENTS.md §1) or `mm_lock` across these
//!   calls, and must pair map/unmap and alloc/free exactly as
//!   Linux requires (ownership rules are the driver's, per the
//!   header).

use core::ffi::{c_int, c_void};
use core::sync::atomic::Ordering;

use shared::memory::address::{PhysAddr, VirtAddr, PAGE_SIZE};
use shared::memory::allocator::FrameAllocator;

/// Mirror of `dma_addr_t` (types.h): a physical (bus) address here.
pub type DmaAddr = u64;

/// `DMA_MAPPING_ERROR` (dma-mapping.h).
pub const DMA_MAPPING_ERROR: DmaAddr = u64::MAX;

/// Direction values from `enum dma_data_direction` (dma-mapping.h),
/// validated on every streaming call.
const DMA_BIDIRECTIONAL: c_int = 0;
const DMA_TO_DEVICE: c_int = 1;
const DMA_FROM_DEVICE: c_int = 2;
const DMA_NONE: c_int = 3;

fn valid_direction(direction: c_int) -> bool {
    matches!(
        direction,
        DMA_BIDIRECTIONAL | DMA_TO_DEVICE | DMA_FROM_DEVICE | DMA_NONE
    )
}

/// Page count for `size` bytes under the alloc/free pairing
/// contract; `None` on overflow (caller fails the allocation).
fn pages_for(size: usize) -> Option<usize> {
    let pages = size.div_ceil(PAGE_SIZE as usize);
    if pages.checked_mul(PAGE_SIZE as usize).is_some() {
        Some(pages)
    } else {
        None
    }
}

fn hhdm() -> u64 {
    shared::boot::boot_info::HHDM_BASE.0
}

/// Physical address backing kernel virtual address `virt`, from the
/// current address space's page tables. The kernel half of the PML4 is
/// shared by every address space (AGENTS.md §16.5), so this is valid in
/// process context as well as on a kernel thread. Returns `None` for an
/// unmapped address (or a NULL page-table entry anywhere on the walk).
///
/// No lock is taken: page-table walks are plain reads under the mapper
/// contract; the caller owns the buffer being translated, so its
/// mapping cannot be torn down concurrently.
fn phys_of(virt: u64) -> Option<u64> {
    if virt == 0 {
        return None;
    }
    let cr3 = <crate::arch::Current as crate::arch::Arch>::root();
    let mapper = crate::memory::space::mapper_for(cr3);
    mapper.translate(VirtAddr(virt)).map(|p| p.as_u64())
}

/// Translate `[ptr, ptr + size)` for the identity DMA model: every page
/// of the range must be mapped and the physical frames must be
/// contiguous, in order. Returns the bus address (the physical address
/// of `ptr`) or `None` when any page is unmapped or the range is not
/// physically contiguous. `None` is what makes the device-visible
/// address honest: a multi-page mapping over non-adjacent frames would
/// hand the device an address that names the wrong memory past the
/// first page.
fn dma_addr_for(ptr: *mut c_void, size: usize) -> Option<DmaAddr> {
    if ptr.is_null() || size == 0 {
        return None;
    }
    let virt = ptr as usize as u64;
    let end = virt.checked_add(size as u64)?;
    let base = phys_of(virt)?;
    let mut expected = base;
    let mut va = virt;
    let page_size = PAGE_SIZE;
    while va < end {
        let page_rem = page_size - (va & (page_size - 1));
        let chunk = core::cmp::min(page_rem, end - va);
        let phys = phys_of(va)?;
        if phys != expected {
            return None;
        }
        expected = expected.checked_add(chunk)?;
        va += chunk;
    }
    Some(base)
}

/// `void *dma_alloc_coherent(struct device *dev, size_t size,
/// dma_addr_t *dma_handle, gfp_t gfp)` (dma-mapping.h) — see the
/// module docs for the model and pinned failure contract.
///
/// # Safety (caller contract, per the header)
/// `dma_handle` must address writable `dma_addr_t` storage; on
/// success the returned range is exclusively the caller's until
/// `dma_free_coherent` with the same `size`.
#[unsafe(no_mangle)]
pub extern "C" fn dma_alloc_coherent(
    _dev: *mut c_void,
    size: usize,
    dma_handle: *mut DmaAddr,
    _gfp: u32,
) -> *mut c_void {
    if dma_handle.is_null() {
        panic!("linuxkpi: dma_alloc_coherent with NULL dma_handle");
    }
    // Failure paths below store DMA_MAPPING_ERROR before returning
    // NULL; do it up front so every failure is covered uniformly.
    // SAFETY: per the caller contract above, `dma_handle` addresses
    // writable dma_addr_t storage for the call duration.
    unsafe {
        dma_handle.write(DMA_MAPPING_ERROR);
    }
    if size == 0 {
        return core::ptr::null_mut();
    }
    let Some(pages) = pages_for(size) else {
        return core::ptr::null_mut();
    };
    let phys = {
        let mut alloc = crate::memory::FRAME_ALLOCATOR.lock();
        alloc.alloc_pages(pages, PAGE_SIZE)
    };
    let phys = match phys {
        Ok(p) => p,
        Err(_) => return core::ptr::null_mut(),
    };
    let cpu = hhdm() + phys.as_u64();
    // SAFETY: `phys` is a fresh, exclusively-owned frame range from
    // `alloc_pages`; HHDM maps all physical memory (AGENTS.md
    // §16.5), so `cpu[..pages * PAGE_SIZE]` is writable for the
    // duration of this zero-fill.
    unsafe {
        core::ptr::write_bytes(cpu as *mut u8, 0, pages * PAGE_SIZE as usize);
        dma_handle.write(phys.as_u64());
    }
    cpu as *mut c_void
}

/// `void dma_free_coherent(struct device *dev, size_t size,
/// void *cpu_addr, dma_addr_t dma_handle)` (dma-mapping.h) — pair
/// of `dma_alloc_coherent` with the same size. See module docs for
/// the cross-check and NULL contract.
///
/// # Safety (caller contract, per the header)
/// Non-NULL `cpu_addr`/`dma_handle` must be exactly the pair an
/// allocation returned for this `size`, not yet freed.
#[unsafe(no_mangle)]
pub extern "C" fn dma_free_coherent(
    _dev: *mut c_void,
    size: usize,
    cpu_addr: *mut c_void,
    dma_handle: DmaAddr,
) {
    if cpu_addr.is_null() {
        return;
    }
    let expected = hhdm().checked_add(dma_handle);
    if expected != Some(cpu_addr as usize as u64) {
        panic!(
            "linuxkpi: dma_free_coherent mismatch cpu_addr={cpu_addr:p} \
             dma_handle={dma_handle:#x} size={size} (not a coherent pair)"
        );
    }
    let Some(pages) = pages_for(size) else {
        panic!("linuxkpi: dma_free_coherent size {size} overflows page count");
    };
    if size == 0 {
        panic!("linuxkpi: dma_free_coherent with non-NULL cpu_addr and size 0");
    }
    let mut alloc = crate::memory::FRAME_ALLOCATOR.lock();
    alloc.dealloc_pages(PhysAddr(dma_handle), pages);
}

/// `dma_addr_t dma_map_single(struct device *dev, void *ptr,
/// size_t size, enum dma_data_direction direction)`
/// (dma-mapping.h) — identity-map a kernel buffer for the device.
/// Returns `DMA_MAPPING_ERROR` on NULL `ptr`, zero `size`, invalid
/// direction, an unmapped page, address-range overflow, or a range
/// whose frames are not physically contiguous (see module docs).
///
/// # Safety (caller contract, per the header)
/// A successful mapping must be released with `dma_unmap_single`
/// using the same size/direction, and CPU/device ownership rules
/// are the driver's responsibility.
#[unsafe(no_mangle)]
pub extern "C" fn dma_map_single(
    _dev: *mut c_void,
    ptr: *mut c_void,
    size: usize,
    direction: c_int,
) -> DmaAddr {
    if !valid_direction(direction) {
        return DMA_MAPPING_ERROR;
    }
    match dma_addr_for(ptr, size) {
        Some(phys) => phys,
        None => DMA_MAPPING_ERROR,
    }
}

/// Shared argument validation for the void streaming calls (no
/// error channel exists, so misuse panics — see module docs).
fn validate_streaming(who: &str, dma_addr: DmaAddr, size: usize, direction: c_int) {
    if !valid_direction(direction) {
        panic!("linuxkpi: {who} with invalid direction {direction}");
    }
    if dma_addr == DMA_MAPPING_ERROR {
        panic!("linuxkpi: {who} called with DMA_MAPPING_ERROR handle");
    }
    if dma_addr.checked_add(size as u64).is_none() {
        panic!("linuxkpi: {who} range overflow dma={dma_addr:#x} size={size}");
    }
}

/// `void dma_unmap_single(struct device *dev, dma_addr_t dma_addr,
/// size_t size, enum dma_data_direction direction)` (dma-mapping.h)
/// — release a `dma_map_single` mapping. Under the identity model
/// there is nothing to tear down beyond validation (module docs).
///
/// # Safety (caller contract, per the header)
/// `dma_addr`/`size`/`direction` must match the successful
/// `dma_map_single` call being released.
#[unsafe(no_mangle)]
pub extern "C" fn dma_unmap_single(
    _dev: *mut c_void,
    dma_addr: DmaAddr,
    size: usize,
    direction: c_int,
) {
    validate_streaming("dma_unmap_single", dma_addr, size, direction);
}

/// `void dma_sync_single_for_cpu(...)` (dma-mapping.h) — CPU is
/// about to access the buffer after device access. Validated
/// no-op under the identity/coherent model (module docs), plus a
/// compiler fence so CPU accesses cannot be reordered before it.
///
/// # Safety (caller contract, per the header)
/// As `dma_unmap_single`, for a live mapping.
#[unsafe(no_mangle)]
pub extern "C" fn dma_sync_single_for_cpu(
    _dev: *mut c_void,
    dma_addr: DmaAddr,
    size: usize,
    direction: c_int,
) {
    validate_streaming("dma_sync_single_for_cpu", dma_addr, size, direction);
    core::sync::atomic::fence(Ordering::SeqCst);
}

/// `void dma_sync_single_for_device(...)` (dma-mapping.h) — device
/// is about to access the buffer after CPU writes. Validated
/// no-op under the identity/coherent model (module docs), plus a
/// compiler fence so device-visible writes are ordered after it.
///
/// # Safety (caller contract, per the header)
/// As `dma_unmap_single`, for a live mapping.
#[unsafe(no_mangle)]
pub extern "C" fn dma_sync_single_for_device(
    _dev: *mut c_void,
    dma_addr: DmaAddr,
    size: usize,
    direction: c_int,
) {
    validate_streaming("dma_sync_single_for_device", dma_addr, size, direction);
    core::sync::atomic::fence(Ordering::SeqCst);
}

/// `dma_addr_t dma_map_page(struct device *dev, struct page *page,
/// size_t offset, size_t size, enum dma_data_direction direction)`
/// (dma-mapping.h) - map a page range: `page_address(page) + offset`
/// through [`dma_map_single`] (identity model, HHDM-only - see module
/// docs). Returns `DMA_MAPPING_ERROR` for a NULL page or when the
/// underlying map rejects the range.
///
/// # Safety (caller contract, per the header)
/// `page` must be a live page; a successful mapping is released with
/// [`dma_unmap_page`] using the same size/direction.
#[unsafe(no_mangle)]
pub extern "C" fn dma_map_page(
    dev: *mut c_void,
    page: *mut c_void,
    offset: usize,
    size: usize,
    direction: c_int,
) -> DmaAddr {
    if page.is_null() {
        return DMA_MAPPING_ERROR;
    }
    let virt = super::mm::page_address(page as *const super::mm::Page) as usize;
    if virt == 0 {
        return DMA_MAPPING_ERROR;
    }
    let Some(offset_virt) = virt.checked_add(offset) else {
        return DMA_MAPPING_ERROR;
    };
    dma_map_single(dev, offset_virt as *mut c_void, size, direction)
}

/// `void dma_unmap_page(struct device *dev, dma_addr_t dma_address,
/// size_t size, enum dma_data_direction direction)` (dma-mapping.h) -
/// release a [`dma_map_page`] mapping. Identity model: validated no-op,
/// exactly like `dma_unmap_single`.
///
/// # Safety (caller contract, per the header)
/// `dma_address`/`size`/`direction` must match a successful
/// `dma_map_page` mapping.
#[unsafe(no_mangle)]
pub extern "C" fn dma_unmap_page(
    dev: *mut c_void,
    dma_address: DmaAddr,
    size: usize,
    direction: c_int,
) {
    dma_unmap_single(dev, dma_address, size, direction);
}

/// `int dma_mapping_error(struct device *dev, dma_addr_t dma_addr)`
/// (dma-mapping.h) - nonzero when `dma_addr` is [`DMA_MAPPING_ERROR`].
#[unsafe(no_mangle)]
pub extern "C" fn dma_mapping_error(_dev: *mut c_void, dma_addr: DmaAddr) -> c_int {
    (dma_addr == DMA_MAPPING_ERROR) as c_int
}

/// `int dma_set_mask_and_coherent(struct device *dev, u64 mask)`
/// (dma-mapping.h) - set both streaming and coherent DMA masks.
/// Identity mapping with no IOMMU has no mask register to program;
/// the only supported question is whether every DMA address fits the
/// mask. Frames come from below the RAM top (< 4 GiB on this machine
/// model), so a mask of at least 32 bits is satisfiable and 0 is
/// `-EINVAL`; anything narrower fails with `-EIO` rather than silently
/// bouncing (there are no bounce buffers).
#[unsafe(no_mangle)]
pub extern "C" fn dma_set_mask_and_coherent(_dev: *mut c_void, mask: u64) -> c_int {
    const EINVAL: c_int = 22;
    const EIO: c_int = 5;
    /// Smallest mask the identity mapping can honour: 32-bit addresses.
    const MIN_SUPPORTED: u64 = u32::MAX as u64;
    if mask == 0 {
        return -EINVAL;
    }
    if mask < MIN_SUPPORTED {
        return -EIO;
    }
    0
}
