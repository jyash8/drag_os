//! Kernel-side definitions for the page-allocator subset of
//! `include/linux/mm.h`/`pagemap.h` and the `vmalloc` family
//! (`include/linux/vmalloc.h`) that C drivers link.
//!
//! # Page model
//!
//! `struct page` is opaque to C (mm_types.h forward-declares it), so the
//! representation is kernel-owned: a record carrying the physical frame
//! address and a reference count.
//!
//! - [`alloc_page`] takes one frame from `FRAME_ALLOCATOR` (AGENTS.md §1:
//!   the lock is taken briefly and never held across another lock) and
//!   returns a record with refcount 1.
//! - [`page_address`] is `HHDM_BASE + phys` (§16.5: every physical frame is
//!   mapped), [`page_to_phys`] the physical address itself.
//! - [`put_page`] drops one reference; at zero the frame goes back to the
//!   allocator and the record is freed. A put on a zero refcount panics -
//!   double frees are loud, same convention as the netdev/skb registries.
//!
//! # vmalloc
//!
//! No separate virtual-address window exists, so [`vzalloc`] is a
//! page-aligned zeroed heap allocation and [`vfree`] - which receives no
//! size, exactly like Linux - looks the size up in a side table (the same
//! "size lives beside the pointer" shape the kmalloc family uses in
//! `crates/linuxkpi`). Both are leaf-locked and safe from process
//! context; vfree from IRQ context is safe too (the table lock is
//! irqsave-style).

use core::ffi::c_void;
use core::sync::atomic::{AtomicU32, Ordering};

use shared::memory::address::{PAGE_SIZE, PhysAddr};
use shared::memory::allocator::FrameAllocator;

use crate::arch::sync::spinlock::SpinLock;

/// Kernel-owned `struct page` record (opaque to C).
#[repr(C)]
pub struct Page {
    phys: u64,
    refcount: AtomicU32,
}

const _: () = {
    assert!(core::mem::size_of::<Page>() == 16);
    assert!(core::mem::align_of::<Page>() == 8);
    assert!(core::mem::offset_of!(Page, phys) == 0);
    assert!(core::mem::offset_of!(Page, refcount) == 8);
};

fn hhdm() -> u64 {
    shared::boot::boot_info::HHDM_BASE.0
}

/// `struct page *alloc_page(gfp_t gfp_mask)` (mm.h) - allocate one page
/// frame and return its record. `gfp_mask` is accepted and ignored (the
/// global frame allocator never parks; same documented divergence as the
/// slab flags). NULL when the allocator is exhausted.
#[unsafe(no_mangle)]
pub extern "C" fn alloc_page(_gfp_mask: u32) -> *mut Page {
    let phys = {
        let mut alloc = crate::memory::FRAME_ALLOCATOR.lock();
        alloc.alloc_pages(1, PAGE_SIZE)
    };
    let Ok(phys) = phys else {
        return core::ptr::null_mut();
    };
    // Like Linux's alloc_page (no __GFP_ZERO): contents are undefined.
    alloc::boxed::Box::into_raw(alloc::boxed::Box::new(Page {
        phys: phys.as_u64(),
        refcount: AtomicU32::new(1),
    }))
}

/// `void *page_address(const struct page *page)` (pagemap.h) - the CPU
/// (HHDM) address of the frame. NULL for a NULL page.
///
/// # Safety (caller contract, per the header)
/// `page` is NULL or a live record from [`alloc_page`].
#[unsafe(no_mangle)]
pub extern "C" fn page_address(page: *const Page) -> *mut c_void {
    if page.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: live page per the contract; scalar field read.
    let phys = unsafe { core::ptr::addr_of!((*page).phys).read() };
    match hhdm().checked_add(phys) {
        Some(virt) => virt as *mut c_void,
        None => core::ptr::null_mut(),
    }
}

/// `phys_addr_t page_to_phys(struct page *page)` (mm.h) - the physical
/// address of the frame. 0 for a NULL page.
///
/// # Safety (caller contract, per the header)
/// `page` is NULL or a live record from [`alloc_page`].
#[unsafe(no_mangle)]
pub extern "C" fn page_to_phys(page: *mut Page) -> u64 {
    if page.is_null() {
        return 0;
    }
    // SAFETY: live page per the contract; scalar field read.
    unsafe { core::ptr::addr_of!((*page).phys).read() }
}

/// `void put_page(struct page *page)` (mm.h) - drop one reference to the
/// page, freeing frame + record at zero. NULL is a no-op (Linux's
/// `put_page` on NULL would fault; the lenient form matches this KPI's
/// free-NULL tolerance elsewhere). Panics when the refcount is already
/// zero (double put).
///
/// # Safety (caller contract, per the header)
/// `page` must carry a reference the caller owns, and must not be used
/// after the call that drops the last one.
#[unsafe(no_mangle)]
pub extern "C" fn put_page(page: *mut Page) {
    if page.is_null() {
        return;
    }
    // SAFETY: live page per the contract; the refcount word is only
    // mutated atomically.
    let refcount = unsafe { &*core::ptr::addr_of!((*page).refcount) };
    let previous = refcount.fetch_sub(1, Ordering::AcqRel);
    if previous == 0 {
        panic!("linuxkpi: put_page on already-freed struct page {page:p}");
    }
    if previous == 1 {
        // SAFETY: the last reference is gone, so no other caller can hold
        // this record or the frame; scalar field read then exclusive
        // teardown of both.
        let phys = unsafe { core::ptr::addr_of!((*page).phys).read() };
        crate::memory::FRAME_ALLOCATOR
            .lock()
            .dealloc_pages(PhysAddr(phys), 1);
        // SAFETY: the record was made by Box::into_raw in alloc_page and
        // the refcount reaching zero proves exclusivity.
        drop(unsafe { alloc::boxed::Box::from_raw(page) });
    }
}

/// Live `vzalloc` allocations as `(address, size)`: the size `vfree`
/// needs and its caller cannot supply.
static VMALLOCS: SpinLock<alloc::vec::Vec<(usize, usize)>> =
    SpinLock::named("KPI_VMALLOC", alloc::vec::Vec::new());

/// `void *vzalloc(unsigned long size)` (vmalloc.h) - zeroed allocation,
/// page-aligned, released by [`vfree`]. NULL for size 0 or allocation
/// failure (Linux returns ZERO_SIZE_PTR for 0; NULL is this KPI's pinned
/// zero-size convention, see slab.h).
#[unsafe(no_mangle)]
pub extern "C" fn vzalloc(size: usize) -> *mut c_void {
    if size == 0 {
        return core::ptr::null_mut();
    }
    let Ok(layout) = alloc::alloc::Layout::from_size_align(size, PAGE_SIZE as usize) else {
        return core::ptr::null_mut();
    };
    // SAFETY: layout is valid by construction (checked above).
    let base = unsafe { alloc::alloc::alloc_zeroed(layout) };
    if base.is_null() {
        return core::ptr::null_mut();
    }
    VMALLOCS.lock().push((base as usize, size));
    base as *mut c_void
}

/// `void vfree(const void *addr)` (vmalloc.h) - release a [`vzalloc`]
/// allocation. NULL is a no-op; a foreign or double-freed pointer panics
/// (void return, no error channel - loud is the only honest option).
#[unsafe(no_mangle)]
pub extern "C" fn vfree(addr: *const c_void) {
    if addr.is_null() {
        return;
    }
    let size = {
        let mut table = VMALLOCS.lock();
        match table.iter().position(|(p, _)| *p == addr as usize) {
            Some(index) => table.remove(index).1,
            None => panic!("linuxkpi: vfree on foreign/double-freed pointer {addr:p}"),
        }
    };
    let layout = alloc::alloc::Layout::from_size_align(size, PAGE_SIZE as usize)
        .expect("linuxkpi: corrupt vmalloc table entry");
    // SAFETY: the entry was inserted by vzalloc with exactly this layout,
    // has just been removed from the table (exclusive), and is not freed
    // again by vfree's double-free check above.
    unsafe { alloc::alloc::dealloc(addr as *mut u8, layout) };
}
