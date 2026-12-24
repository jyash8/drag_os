//! Architecture-neutral page-table operations trait (`PageTableOps`).
//!
//! # Architecture seam notes (aarch64 M5)
//!
//! The concrete types currently reused by this trait still carry x86_64
//! assumptions that will be split per-arch in M5:
//! - [`PageTableFlags`]: bit positions match x86_64 4-level PTEs (bits 0..=8
//!   architectural, bit 63 NX, bits 9..=11 and 52..=54 OS software markers).
//!   An aarch64 M5 implementation translates these flags into Stage-1
//!   descriptor bits (`AF`, `AP[2:1]`, `SH`, `AttrIndx` via `MAIR_EL1`,
//!   `PXN`/`UXN`) rather than storing them verbatim.
//! - [`crate::memory::page::PageTable`] and [`crate::memory::page::PageTableEntry`]:
//!   represent x86_64 512-entry, 4-level PML4/PDPT/PD/PT tables.
//! - [`VirtAddr::indices`](crate::memory::address::VirtAddr::indices):
//!   extracts x86_64 4-level 9-bit table indices (48-bit canonical VA).
//! - [`AllocError`]: neutral error type (`OutOfMemory`, `AlreadyMapped`, etc.);
//!   no x86_64-specific variants.

use crate::memory::{
    address::{PhysAddr, VirtAddr},
    allocator::FrameAllocator,
    error::AllocError,
    flags::PageTableFlags,
};

/// Architecture-neutral operations over a single address space's page tables.
///
/// The x86_64 4-level [`Mapper`](crate::memory::mapper::Mapper) implements this
/// trait. Future architectures (e.g. aarch64 Stage-1 TTBR0/TTBR1 in M5) provide
/// their own implementation behind the same surface.
pub trait PageTableOps {
    /// Map a single base-granule page (`PAGE_SIZE`, 4 KiB) from `virt` to
    /// `phys` with `flags`.
    ///
    /// On x86_64, mapping over a pre-existing huge leaf returns
    /// `Err(AllocError::AlreadyMapped)` rather than walking the leaf as a
    /// table. Mapping the same `phys` frame updates flags idempotently.
    fn map_page<A: FrameAllocator>(
        &mut self,
        allocator: &mut A,
        virt: VirtAddr,
        phys: PhysAddr,
        flags: PageTableFlags,
    ) -> Result<(), AllocError>;

    /// Unmap the single base-granule page (`PAGE_SIZE`, 4 KiB) at `virt`.
    ///
    /// Unmapping an absent page (or an unsplit huge leaf) is a no-op
    /// returning `Ok(())`.
    fn unmap_page(&mut self, virt: VirtAddr) -> Result<(), AllocError>;

    /// Translate `virt` to its mapped physical address, including the in-page
    /// offset. Returns `None` if unmapped or non-present (e.g., a demand-paged
    /// placeholder entry).
    fn translate(&self, virt: VirtAddr) -> Option<PhysAddr>;

    /// Update protection flags on an existing base-granule page at `virt`.
    ///
    /// Absent pages are a no-op returning `Ok(())`. Implementations must
    /// preserve copy-on-write state when `WRITABLE` is requested on a page
    /// currently marked `COW`.
    fn update_flags(&mut self, virt: VirtAddr, flags: PageTableFlags) -> Result<(), AllocError>;

    /// Physical address of the root translation table.
    ///
    /// Corresponds to `CR3` (PML4 physical base) on x86_64, or
    /// `TTBR0_EL1`/`TTBR1_EL1` base on aarch64.
    fn root_phys(&self) -> PhysAddr;
}
