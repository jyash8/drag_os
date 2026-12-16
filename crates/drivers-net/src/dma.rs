//! Physically-contiguous DMA buffers for the NIC drivers.
//!
//! This is `drivers-net`'s copy of the kernel's
//! `drivers::virtio::DmaBuf` surface reduced to what these NICs need:
//! every allocation is at most one 4 KiB page (descriptor rings are
//! 512/128 bytes, packet buffers 2 KiB), so a single
//! `kernel_hal::alloc_page` frame is contiguous by construction.
//!
//! `kernel-hal` exposes no multi-page or below-4 GiB DMA allocator.
//! Requests above one page return `None`; the e1000 driver keeps its own
//! below-4 GiB check on the returned physical address (on a host with RAM
//! above 4 GiB a frame outside the 32-bit DMA window makes the probe
//! decline instead of truncating an address -- a range-constrained HAL
//! allocator would be needed to do better).
//!
//! Like the kernel's `DmaBuf`, there is no `Drop`: buffers live for the
//! device's lifetime (each driver keeps them in its static device).

use kernel_hal::{alloc_page, phys_to_virt};

const PAGE_SIZE: usize = 4096;

/// Physically-contiguous DMA buffer reached through the HHDM mapping.
pub struct DmaBuf {
    phys: u64,
    virt: u64,
    len: usize,
}

impl DmaBuf {
    /// Allocate a zeroed DMA buffer of at least `bytes` (at most a page).
    pub fn new(bytes: usize) -> Option<Self> {
        if bytes == 0 || bytes > PAGE_SIZE {
            return None;
        }
        let phys = alloc_page()?;
        let virt = phys_to_virt(phys);
        // `alloc_page` returns a zeroed frame; the ring code relies on
        // virgin memory (avail/used indices start at 0).
        Some(Self {
            phys,
            virt,
            len: PAGE_SIZE,
        })
    }

    pub fn phys(&self) -> u64 {
        self.phys
    }

    pub fn as_mut_ptr(&self) -> *mut u8 {
        self.virt as *mut u8
    }

    pub fn len(&self) -> usize {
        self.len
    }
}
