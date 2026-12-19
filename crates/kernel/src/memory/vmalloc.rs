//! Virtually-contiguous kernel memory from individual frames
//! (Ferrite `mm/vmalloc.rs` adaptation), eagerly mapped.
//!
//! VA window `0xffffffffc0000000..0xfffffffff8000000` (896MiB; sized
//! so two whole-executable loader buffers can overlap a teardown):
//! inside
//! the kernel half (so kernel mappings stay valid in every address
//! space via the shared high-half PML4 entries), clear of the kernel
//! image (~0xffffffff80000000..0xffffffff81000000), the loadable-module
//! window (0xffffffffa0000000) and HHDM (0xffff800000000000).
//!
//! Eager: `vmalloc` reserves VA, allocates one frame per data page,
//! zeroes it and installs the mapping immediately (PRESENT |
//! WRITABLE | GLOBAL | NO_EXECUTE). A failed allocation unwinds
//! every frame and the VA range and returns NULL -- OOM is a clean
//! failure at the call site instead of a kernel-mode page fault
//! later (PANIC class). There is no demand-fill fault path.
//!
//! The side-table registry (`Space::live`, va -> data pages) is
//! kept for range-length recovery in `vfree` and for the
//! `diag_live_pages` OOM snapshot.
//!
//! Lock order: `SPACE` is a leaf side-table lock. It is held only
//! for brief lookup/insert/remove/coalesce, never across frame or
//! page-table allocation, mm-lock acquisition, or TLB shootdowns --
//! so it cannot invert mm -> ptl -> FRAME_ALLOCATOR (see the ptl
//! lock-order note in `space.rs`). Frame ownership of an installed
//! page is its PTE refcount (the buddy owner ref at alloc IS the one
//! PTE ref, AGENTS.md §16.10), and `vfree` recovers present frames
//! from the PTEs via `space::unmap_user_range`. `vfree` holds mm
//! WRITE (when a process context exists) across that call per its
//! contract; kernel ranges live in the shared high-half tables, so
//! cross-mm exclusion is registry removal -- a touch concurrent with
//! `vfree` is caller UB, as in Linux.
//!
//! Recycling: VA ranges return to a coalescing free list for reuse
//! on `vfree`, released only after the range is unmapped and its
//! frames flushed/freed, so a reused VA can never alias pages still
//! being torn down. Each allocation carries one unmapped guard page
//! after its data (Ferrite shape) — retained: the guard page is
//! never mapped, so touching it faults unresolvably.

use alloc::collections::BTreeMap;

use shared::memory::address::{VirtAddr, PAGE_SIZE};
use shared::memory::allocator::FrameAllocator;
use shared::memory::flags::PageTableFlags;

use crate::arch::sync::spinlock::SpinLock;

pub const BASE: u64 = 0xffff_ffff_c000_0000;
pub const END: u64 = 0xffff_ffff_f800_0000;

struct Space {
    next: u64,
    /// va -> requested data pages. Side-table registry: the
    /// discriminator between a vmalloc demand placeholder and an
    /// anon demand placeholder (see header).
    live: BTreeMap<u64, u64>,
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

/// TEMP-DIAG (T6 OOM snapshot): live vmalloc data pages and range
/// count, or None when the space lock is held. Never blocks: this runs
/// on the [buddy-empty] path. Delete after the FF audit.
pub fn diag_live_pages() -> Option<(u64, usize)> {
    SPACE.try_lock().map(|s| {
        (
            s.live.values().copied().sum::<u64>(),
            s.live.len(),
        )
    })
}

fn n_pages_hint(va: u64) -> bool {
    is_vmalloc(va)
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

/// Reserve `len` bytes of virtually-contiguous, writable kernel
/// memory with a guard page after the run, backed eagerly by
/// individually-allocated, zeroed frames. Returns null on VA
/// exhaustion, frame OOM, or if a mapping cannot be installed; a
/// failed call rolls back every frame and the VA range (nothing is
/// left mapped and no later fault can be blamed for it).
pub fn vmalloc(len: usize) -> Option<*mut u8> {
    let n = len.div_ceil(PAGE_SIZE as usize) as u64;
    if n == 0 {
        return None;
    }
    let va = {
        let mut s = SPACE.lock();
        let va = match take_va(&mut s, n) {
            Some(v) => v,
            None => {
                // TEMP-DIAG (chromium 2nd-exec 343MB rescue fail):
                // dump window state at VA exhaustion.
                crate::dprintln!(
                    "[vmalloc-fail] take_va len={} next={:#x} live={:?} free={:?}",
                    n, s.next, s.live, s.free
                );
                return None;
            }
        };
        s.live.insert(va, n);
        va
    };
    let phys_offset = shared::boot::boot_info::HHDM_BASE.0;
    let flags = PageTableFlags::PRESENT
        | PageTableFlags::WRITABLE
        | PageTableFlags::GLOBAL
        | PageTableFlags::NO_EXECUTE;
    let mut alloc = crate::memory::LockedFrameAllocator;
    let mut mapper =
        crate::memory::space::mapper_for(crate::arch::x86_64::cpu::read_cr3());
    let mut mapped: u64 = 0;
    while mapped < n {
        let page = va + mapped * PAGE_SIZE;
        let Ok(frame) = alloc.alloc_pages(1, PAGE_SIZE) else {
            break;
        };
        // SAFETY: `frame` is freshly allocated and HHDM-mapped
        // (AGENTS.md §16.5); it is unpublished until `map_4k`
        // below, so zeroing cannot race any accessor.
        unsafe {
            core::ptr::write_bytes(
                (frame.0 + phys_offset) as *mut u8,
                0,
                PAGE_SIZE as usize,
            );
        }
        if mapper
            .map_4k(&mut alloc, VirtAddr(page), frame, flags)
            .is_err()
        {
            alloc.dealloc_pages(frame, 1);
            break;
        }
        mapped += 1;
    }
    if mapped != n {
        // TEMP-DIAG: eager mapping failed mid-range.
        crate::dprintln!(
            "[vmalloc-fail] eager va={:#x} len={} mapped={}",
            va, n, mapped
        );
        // Roll back: the VA was never handed out, so no fault or
        // access can race this teardown; local invlpg is the only
        // flush needed (no other core ever saw the mapping).
        for i in 0..mapped {
            let page = va + i * PAGE_SIZE;
            if let Some(entry) =
                crate::memory::space::leaf_entry_current(VirtAddr(page), phys_offset)
            {
                let frame = entry.address();
                entry.clear();
                crate::memory::space::invlpg(page);
                alloc.dealloc_pages(frame, 1);
            }
        }
        let mut s = SPACE.lock();
        s.live.remove(&va);
        release_va(&mut s, va, n);
        return None;
    }
    Some(va as *mut u8)
}

/// Free a `vmalloc` allocation (foreign pointers are ignored):
/// unmaps the data range (present pages are collected by
/// `unmap_user_range` from their PTEs), flushes TLBs on all cores,
/// frees the collected frames, and returns the VA range (with guard
/// page) to the coalescing free list — last, so reuse cannot alias
/// the teardown.
pub fn vfree(p: *mut u8) {
    let va = p as u64;
    // Claim the range first: registry removal means a concurrent
    // touch of this VA is caller UB (as in Linux) from here on.
    let Some(n) = SPACE.lock().live.remove(&va) else {
        // TEMP-DIAG: foreign/double vfree of a large VA would strand
        // its window range; name it.
        if n_pages_hint(va) {
            crate::dprintln!("[vmalloc-free-NOOP] va={:#x}", va);
        }
        return;
    };
    if n >= 1024 {
        static NVF: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
        if NVF.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 30 {
            crate::dprintln!("[vmalloc-free] va={:#x} pages={}", va, n);
        }
    }
    let phys_offset = shared::boot::boot_info::HHDM_BASE.0;
    let end = va + n * PAGE_SIZE;
    // Pages that are present right now need a cross-core TLB flush
    // Pages that are present right now need a cross-core TLB flush
    // before their frames are freed. A concurrent touch of this VA
    // during `vfree` is caller UB (as in Linux); the registry claim
    // above is what makes that contract enforceable.
    let mut present_vas: alloc::vec::Vec<u64> = alloc::vec::Vec::new();
    for page in (va..end).step_by(PAGE_SIZE as usize) {
        if crate::memory::space::leaf_entry_current(VirtAddr(page), phys_offset)
            .map_or(false, |e| e.is_present())
        {
            present_vas.push(page);
        }
    }
    // mm WRITE across the unmap, per `unmap_user_range`'s contract
    // (same pattern as `destroy_address_space_with_vmas`); absent
    // in boot/kernel context, where there is no per-process mm to
    // exclude. No FRAME_ALLOCATOR/`process.lock()` is held here
    // (AGENTS.md §1 mm corollary). The guard is dropped before the
    // shootdowns below so fault handlers are not stalled on them.
    let to_free = {
        let mm_arc = crate::memory::space::fault_mm_lock_arc();
        let _mm_guard = mm_arc.as_ref().map(|l| l.write());
        crate::memory::space::unmap_user_range(va, end, phys_offset)
    };
    // Flush-before-free on all cores: these are GLOBAL kernel
    // entries, which survive CR3-reload flushes, hence the per-page
    // invlpg shootdown (`unmap_user_range` already invlpg'd the
    // local CPU).
    let mut flush_ok = true;
    for &page in &present_vas {
        flush_ok &= crate::smp::flush_tlb_page(page);
    }
    if !flush_ok {
        // Frozen target may retain a stale GLOBAL entry (survives
        // CR3 reloads): leak the frames and never release the VA
        // instead of freeing under it (audit H4).
        crate::dprintln!(
            "[vmalloc-free] flush incomplete va={:#x}: leaking {} frame(s)",
            va,
            to_free.len()
        );
        return;
    }
    crate::memory::space::free_frame_batch(&to_free);
    // VA back to the coalescing free list LAST (see header).
    {
        let mut s = SPACE.lock();
        release_va(&mut s, va, n);
    }
}

/// Boot selftest: alloc/write/read/free roundtrip. The writes land
/// in already-mapped pages (eager install); the reads verify both
/// the written bytes and the zero fill of the untouched offset.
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
