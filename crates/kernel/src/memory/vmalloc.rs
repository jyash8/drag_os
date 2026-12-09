//! Virtually-contiguous kernel memory from individual frames
//! (Ferrite `mm/vmalloc.rs` adaptation).
//!
//! VA window `0xffffffffc0000000..0xffffffffe0000000` (512MiB): inside
//! the kernel half (so kernel mappings stay valid in every address
//! space via the shared high-half PML4 entries), clear of the kernel
//! image (~0xffffffff80000000..0xffffffff81000000), the loadable-module
//! window (0xffffffffa0000000), HHDM (0xffff800000000000) and the heap
//! (0xFFFF9000_0000_0000).
//!
//! Frame recycling note: DragOS's `BootInfoFrameAllocator` is bump-only,
//! so `vfree` unmaps PTEs but frames are not returned to a free list
//! (unlike Ferrite's `frame::put`). Acceptable for the large/rare
//! allocations this serves; a recycling allocator would plug in here.

use alloc::collections::BTreeMap;

use shared::memory::address::{PhysAddr, VirtAddr, PAGE_SIZE};
use shared::memory::allocator::FrameAllocator;
use shared::memory::flags::PageTableFlags;

use crate::arch::sync::spinlock::SpinLock;

pub const BASE: u64 = 0xffff_ffff_c000_0000;
pub const END: u64 = 0xffff_ffff_e000_0000;

struct Space {
    next: u64,
    live: BTreeMap<u64, u64>, // va -> page count
}

static SPACE: SpinLock<Space> = SpinLock::named(
    "VMALLOC",
    Space {
        next: BASE,
        live: BTreeMap::new(),
    },
);

pub fn is_vmalloc(va: u64) -> bool {
    (BASE..END).contains(&va)
}

/// Allocate `len` bytes of zeroed, page-backed, writable kernel memory
/// with a guard page after the run. Returns null on exhaustion/OOM.
pub fn vmalloc(len: usize) -> Option<*mut u8> {
    let n = len.div_ceil(PAGE_SIZE as usize) as u64;
    let va = {
        let mut s = SPACE.lock();
        let va = s.next;
        if va + (n + 1) * 4096 > END {
            return None;
        }
        s.next += (n + 1) * 4096; // one guard page
        s.live.insert(va, n);
        va
    };
    let flags = PageTableFlags::PRESENT
        | PageTableFlags::WRITABLE
        | PageTableFlags::GLOBAL
        | PageTableFlags::NO_EXECUTE;
    for i in 0..n {
        let phys = {
            let mut alloc = crate::memory::LockedFrameAllocator;
            match alloc.alloc_pages(1, PAGE_SIZE) {
                Ok(p) => p,
                Err(_) => {
                    vfree(va as *mut u8);
                    return None;
                }
            }
        };
        // SAFETY: phys is a freshly allocated frame; HHDM maps all phys
        // (AGENTS §16.5), so the zeroing pointer is valid.
        unsafe {
            core::ptr::write_bytes(
                (phys.0 + shared::boot::boot_info::HHDM_BASE.0) as *mut u8,
                0,
                PAGE_SIZE as usize,
            );
        }
        let mut mapper = crate::memory::space::mapper_for(crate::arch::x86_64::cpu::read_cr3());
        let mut alloc = crate::memory::LockedFrameAllocator;
        if mapper
            .map_range(
                &mut alloc,
                VirtAddr(va + i * 4096),
                phys,
                PAGE_SIZE as usize,
                flags,
            )
            .is_err()
        {
            vfree(va as *mut u8);
            return None;
        }
    }
    Some(va as *mut u8)
}

/// Free a `vmalloc` allocation (foreign pointers are ignored).
pub fn vfree(p: *mut u8) {
    let va = p as u64;
    let Some(n) = SPACE.lock().live.remove(&va) else {
        return;
    };
    let mut mapper = crate::memory::space::mapper_for(crate::arch::x86_64::cpu::read_cr3());
    for i in 0..n {
        let a = va + i * 4096;
        let _ = mapper.unmap_4k(VirtAddr(a));
        // SAFETY: invlpg on a kernel VA just excludes this CPU's entry.
        unsafe {
            core::arch::asm!("invlpg [{}]", in(reg) a, options(nostack, preserves_flags));
        }
    }
}

/// Boot selftest: alloc/write/read/free roundtrip.
pub fn selftest() {
    let Some(p) = vmalloc(8192) else {
        crate::dprintln!("[vmalloc] SELFTEST FAIL alloc");
        return;
    };
    if !is_vmalloc(p as u64) {
        crate::dprintln!("[vmalloc] SELFTEST FAIL range");
        vfree(p);
        return;
    }
    // SAFETY: p is a fresh zeroed 2-page vmalloc block.
    unsafe {
        *p = 0xAB;
        *p.add(4096) = 0xCD;
        let ok = *p == 0xAB && *p.add(4096) == 0xCD && *p.add(1) == 0;
        vfree(p);
        crate::dprintln!("[vmalloc] selftest {}", if ok { "OK" } else { "FAIL data" });
    }
}
