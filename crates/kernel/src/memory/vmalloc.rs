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
//! Recycling: every allocation's data frames are tracked and returned
//! to the buddy on `vfree` (exact per-page reversal of the per-page
//! allocation below), and VA ranges return to a coalescing free list
//! for reuse. Each allocation carries one unmapped guard page after
//! its data (Ferrite shape).

use alloc::collections::BTreeMap;

use shared::memory::address::{PhysAddr, VirtAddr, PAGE_SIZE};
use shared::memory::allocator::FrameAllocator;
use shared::memory::flags::PageTableFlags;

use crate::arch::sync::spinlock::SpinLock;

pub const BASE: u64 = 0xffff_ffff_c000_0000;
pub const END: u64 = 0xffff_ffff_e000_0000;

struct Space {
    next: u64,
    /// va -> (requested data pages, data frames in allocation order)
    live: BTreeMap<u64, (u64, alloc::vec::Vec<PhysAddr>)>,
    /// Free VA ranges: va -> total pages (data + guard), coalesced.
    free: BTreeMap<u64, u64>,
}

static SPACE: SpinLock<Space> = SpinLock::named(
    "VMALLOC",
    Space {
        next: BASE,
        live: BTreeMap::new(),
        free: BTreeMap::new(),
    },
);

pub fn is_vmalloc(va: u64) -> bool {
    (BASE..END).contains(&va)
}

/// Take a VA range of `n` data pages + 1 guard page: first fit from
/// the free list (splitting the remainder back), else bump `next`.
fn take_va(s: &mut Space, n: u64) -> Option<u64> {
    let need = n + 1;
    let mut hit: Option<(u64, u64)> = None;
    for (&va, &len) in s.free.iter() {
        if len >= need {
            hit = Some((va, len));
            break;
        }
    }
    if let Some((va, len)) = hit {
        s.free.remove(&va);
        if len > need {
            s.free.insert(va + need * PAGE_SIZE, len - need);
        }
        return Some(va);
    }
    let va = s.next;
    if va + need * PAGE_SIZE > END {
        return None;
    }
    s.next += need * PAGE_SIZE;
    Some(va)
}

/// Return a VA range (data pages + guard) to the free list, merging
/// with adjacent ranges on both sides.
fn release_va(s: &mut Space, va: u64, n: u64) {
    let mut start = va;
    let mut end = va + (n + 1) * PAGE_SIZE;
    if let Some(&next_len) = s.free.get(&end) {
        s.free.remove(&end);
        end += next_len * PAGE_SIZE;
    }
    if let Some((&pva, &plen)) = s.free.range(..va).next_back() {
        if pva + plen * PAGE_SIZE == va {
            s.free.remove(&pva);
            start = pva;
        }
    }
    s.free.insert(start, (end - start) / PAGE_SIZE);
}

/// Allocate `len` bytes of zeroed, page-backed, writable kernel memory
/// with a guard page after the run. Returns null on exhaustion/OOM.
pub fn vmalloc(len: usize) -> Option<*mut u8> {
    let n = len.div_ceil(PAGE_SIZE as usize) as u64;
    if n == 0 {
        return None;
    }
    let va = {
        let mut s = SPACE.lock();
        let va = take_va(&mut s, n)?;
        s.live.insert(va, (n, alloc::vec::Vec::new()));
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
        // Record before mapping so a mid-alloc failure frees it too.
        {
            let mut s = SPACE.lock();
            if let Some((_, frames)) = s.live.get_mut(&va) {
                frames.push(phys);
            }
        }
        let mut mapper = crate::memory::space::mapper_for(crate::arch::x86_64::cpu::read_cr3());
        let mut alloc = crate::memory::LockedFrameAllocator;
        if mapper
            .map_range(
                &mut alloc,
                VirtAddr(va + i * PAGE_SIZE),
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

/// Free a `vmalloc` allocation (foreign pointers are ignored):
/// unmaps the VA range, returns its frames to the buddy, and returns
/// the VA range (with guard page) to the coalescing free list.
pub fn vfree(p: *mut u8) {
    let va = p as u64;
    let Some((n, frames)) = SPACE.lock().live.remove(&va) else {
        return;
    };
    {
        let mut s = SPACE.lock();
        release_va(&mut s, va, n);
    }
    let mut mapper = crate::memory::space::mapper_for(crate::arch::x86_64::cpu::read_cr3());
    // Unmap by VA (frames recorded in allocation order == VA order).
    for i in 0..frames.len() as u64 {
        let a = va + i * PAGE_SIZE;
        let _ = mapper.unmap_4k(VirtAddr(a));
        // SAFETY: invlpg on a kernel VA just excludes this CPU's entry.
        unsafe {
            core::arch::asm!("invlpg [{}]", in(reg) a, options(nostack, preserves_flags));
        }
    }
    // Return frames to the buddy (exact reversal of the per-page allocs).
    for &phys in &frames {
        let mut alloc = crate::memory::LockedFrameAllocator;
        alloc.dealloc_pages(phys, 1);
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
