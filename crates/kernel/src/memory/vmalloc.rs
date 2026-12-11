//! Virtually-contiguous kernel memory from individual frames
//! (Ferrite `mm/vmalloc.rs` adaptation), demand-filled (Linux
//! `vmalloc` shape: `vmalloc_fault` in the page-fault handler).
//!
//! VA window `0xffffffffc0000000..0xffffffffe0000000` (512MiB): inside
//! the kernel half (so kernel mappings stay valid in every address
//! space via the shared high-half PML4 entries), clear of the kernel
//! image (~0xffffffff80000000..0xffffffff81000000), the loadable-module
//! window (0xffffffffa0000000), HHDM (0xffff800000000000) and the heap
//! (0xFFFF9000_0000_0000).
//!
//! Laziness: `vmalloc` reserves VA and installs `DEMAND_PAGING`
//! placeholders only — no frames. The first touch of a page faults in
//! the kernel page-fault handler, which calls [`vmalloc_fault`] to
//! allocate + zero a frame and CAS-install it (the demand-leaf shape
//! in `space::demand_paging_fault_with_source`). Pages never touched
//! never consume frames.
//!
//! Demand discrimination is the side-table registry (`Space::live`,
//! va -> data pages), not a PTE flag bit: placeholders carry
//! `DEMAND_PAGING` exactly like anon demand pages, and no spare
//! distinguishing SW bit is clearly free — bits 9-11 are
//! COW/DEMAND_PAGING/FILE_CACHE, bits 53/54 are the
//! hardware-surviving SHARED/COUNTED_SHARED markers, and bits
//! 52/55-62 are stripped from every hardware PTE write by
//! `PageTableEntry::RESERVED_BITS` (`crates/shared/src/memory/page.rs`),
//! so a new marker would mean changing the shared PTE encoding and
//! the Verus `paging.rs` pins. The PF handler consults the registry
//! only for not-present faults inside the vmalloc window, before
//! file/anon dispatch (user-mode faults never take this path).
//!
//! Lock order: `SPACE` is a leaf side-table lock. It is held only
//! for brief lookup/insert/remove/coalesce, never across frame or
//! page-table allocation, mm-lock acquisition, or TLB shootdowns —
//! so it cannot invert mm -> PT-install -> FRAME_ALLOCATOR (see
//! `space::PAGE_TABLE_INSTALL_LOCK`). Fault installs do not record
//! frames back into the registry: ownership of an installed frame
//! is its PTE refcount (the buddy owner ref at alloc IS the one PTE
//! ref, AGENTS.md §16.10 demand-install shape), and `vfree` recovers
//! present frames from the PTEs via `space::unmap_user_range`.
//! `vmalloc_fault` holds mm READ (likewise the anon demand path) to
//! exclude same-mm `vfree` teardown; `vfree` holds mm WRITE (when a
//! process context exists) across `unmap_user_range` per its
//! contract. Kernel ranges live in the shared high-half tables, so
//! cross-mm exclusion is registry removal + the DEMAND-CAS
//! classification — a touch concurrent with `vfree` is caller UB,
//! as in Linux.
//!
//! Recycling: VA ranges return to a coalescing free list for reuse
//! on `vfree`, released only after the range is unmapped and its
//! frames flushed/freed, so a reused VA can never alias pages still
//! being torn down. Each allocation carries one unmapped guard page
//! after its data (Ferrite shape) — retained: the guard page is
//! never placeholder- or frame-mapped, so touching it faults
//! unresolvably.

use alloc::collections::BTreeMap;

use shared::memory::address::{VirtAddr, PAGE_SIZE};
use shared::memory::allocator::FrameAllocator;
use shared::memory::flags::PageTableFlags;
use shared::memory::page::PageTableEntry;

use crate::arch::sync::spinlock::SpinLock;

pub const BASE: u64 = 0xffff_ffff_c000_0000;
pub const END: u64 = 0xffff_ffff_e000_0000;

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
/// memory with a guard page after the run, demand-filling frames on
/// first touch (see [`vmalloc_fault`]). Returns null on VA
/// exhaustion or if the demand placeholders cannot be installed.
/// The returned pages read as zeros (frames are zeroed at fault-in).
pub fn vmalloc(len: usize) -> Option<*mut u8> {
    let n = len.div_ceil(PAGE_SIZE as usize) as u64;
    if n == 0 {
        return None;
    }
    let va = {
        let mut s = SPACE.lock();
        let va = take_va(&mut s, n)?;
        s.live.insert(va, n);
        va
    };
    // Demand placeholders over the data pages only (guard page after
    // the run stays unmapped). `map_demand_4k` strips PRESENT and
    // adds DEMAND_PAGING; WRITABLE/GLOBAL/NO_EXECUTE survive into
    // the placeholder and are kept by the fault-in CAS.
    let flags = PageTableFlags::WRITABLE
        | PageTableFlags::GLOBAL
        | PageTableFlags::NO_EXECUTE;
    let mut alloc = crate::memory::LockedFrameAllocator;
    crate::memory::space::map_demand_range(
        crate::arch::x86_64::cpu::read_cr3(),
        va,
        va + n * PAGE_SIZE,
        flags,
        &mut alloc,
    );
    // Verify the placeholders landed: a PT-alloc failure here must
    // fail the allocation (as the old eager `map_range` failure
    // did), not hand out a pointer whose first touch faults
    // unresolvably.
    let phys_offset = shared::boot::boot_info::HHDM_BASE.0;
    let ok = (0..n).all(|i| {
        crate::memory::space::leaf_entry_current(VirtAddr(va + i * PAGE_SIZE), phys_offset)
            .map_or(false, |e| {
                !e.is_present() && e.flags().contains(PageTableFlags::DEMAND_PAGING)
            })
    });
    if !ok {
        vfree(va as *mut u8);
        return None;
    }
    Some(va as *mut u8)
}

/// Demand-fill one page of a live vmalloc range (page-fault entry
/// point, called from `interrupts::page_fault_handler` for
/// not-present kernel faults in the vmalloc window, before
/// file/anon dispatch). Returns false when `cr2` is in no
/// registered range (guard page, freed range, wild access) so the
/// caller falls through to the usual unresolvable-fault path.
pub fn vmalloc_fault(cr2: u64, phys_offset: u64) -> bool {
    let page = cr2 & !(PAGE_SIZE - 1);
    // mm READ held across lookup + install, like the anon demand
    // path: excludes same-mm `vfree` unmap (which takes mm WRITE)
    // for the duration. In boot/kernel context there is no mm and
    // the guard is simply absent.
    let mm_arc = crate::memory::space::fault_mm_lock_arc();
    let _mm_guard = mm_arc.as_ref().map(|l| l.read());
    // Registry hit? Leaf lock: lookup only, released before any
    // frame allocation (see header lock order).
    let hit = {
        let s = SPACE.lock();
        match s.live.range(..=page).next_back() {
            Some((&va, &n)) => page < va + n * PAGE_SIZE,
            None => false,
        }
    };
    if !hit {
        return false;
    }
    // Fast path: a racer on another CPU already installed this page.
    match crate::memory::space::leaf_entry_current(VirtAddr(page), phys_offset) {
        Some(e) if e.is_present() => return true,
        Some(e) if e.flags().contains(PageTableFlags::DEMAND_PAGING) => {}
        // Empty/other slot (guard page, or `vfree` cleared the leaf
        // between the registry lookup and here): not ours to fill.
        _ => return false,
    }
    // Allocate + zero OUTSIDE any registry/PT lock.
    let mut alloc = crate::memory::LockedFrameAllocator;
    let Ok(frame) = alloc.alloc_pages(1, PAGE_SIZE) else {
        return false;
    };
    // SAFETY: `frame` is a freshly allocated frame; HHDM maps all
    // phys (AGENTS.md §16.5), so the zeroing pointer is valid. The
    // frame is unpublished until the CAS below, so zeroing it here
    // cannot race any accessor.
    unsafe {
        core::ptr::write_bytes(
            (frame.0 + phys_offset) as *mut u8,
            0,
            PAGE_SIZE as usize,
        );
    }
    let Some(entry) =
        crate::memory::space::leaf_entry_current(VirtAddr(page), phys_offset)
    else {
        alloc.dealloc_pages(frame, 1);
        return false;
    };
    // CAS-install (demand-leaf shape, mirrors
    // `space::demand_paging_fault_with_source`): classify on every
    // retry and never overwrite a present entry — the loser frees
    // its speculative frame and reports handled. No USER bit: these
    // are kernel pages. On success the alloc refcount (1, buddy
    // owner) IS the PTE ref (§16.10), so no `page_ref_add` is owed.
    // SAFETY: leaf slot via HHDM walk, repr(transparent) u64 (same
    // cast as the anon demand CAS); mm READ (above) keeps the slot
    // valid against same-mm teardown, and a racing cross-mm `vfree`
    // clearing it is classified below (the cleared word carries no
    // DEMAND bit, so we free our frame and fail the fault).
    let slot: &core::sync::atomic::AtomicU64 = unsafe {
        &*(core::ptr::addr_of_mut!(*entry) as *const core::sync::atomic::AtomicU64)
    };
    let present = PageTableFlags::PRESENT.bits();
    let demand = PageTableFlags::DEMAND_PAGING.bits();
    let set_bits = PageTableFlags::PRESENT.bits() & PageTableEntry::VALID_HARDWARE_BITS;
    let addr_mask = PageTableEntry::ADDRESS_MASK;
    let want_addr = frame.0 & addr_mask;
    const MAX_ATTEMPTS: u32 = 4096;
    for _ in 0..MAX_ATTEMPTS {
        let obs = slot.load(core::sync::atomic::Ordering::Acquire);
        if obs & present != 0 {
            // Racer installed first: resident frame is correct.
            alloc.dealloc_pages(frame, 1);
            return true;
        }
        if obs & demand == 0 {
            // Cleared under us (racing `vfree`) or never a demand
            // placeholder: free our frame and fail the fault.
            alloc.dealloc_pages(frame, 1);
            return false;
        }
        // Demand placeholder -> present: keep the placeholder prot
        // bits (WRITABLE|GLOBAL|NX), set the address, clear DEMAND,
        // set PRESENT. RESERVED_BITS are cleared as in the anon CAS.
        let mut new = obs;
        new &= !(addr_mask | PageTableEntry::RESERVED_BITS);
        new |= want_addr;
        new &= !demand;
        new |= set_bits;
        if slot
            .compare_exchange(
                obs,
                new,
                core::sync::atomic::Ordering::AcqRel,
                core::sync::atomic::Ordering::Acquire,
            )
            .is_ok()
        {
            crate::memory::space::invlpg(page);
            return true;
        }
        core::hint::spin_loop();
    }
    alloc.dealloc_pages(frame, 1);
    slot.load(core::sync::atomic::Ordering::Acquire) & present != 0
}

/// Free a `vmalloc` allocation (foreign pointers are ignored):
/// unmaps the data range (demand-only pages have no frame to free;
/// present pages are collected by `unmap_user_range` from their
/// PTEs), flushes TLBs on all cores, frees the collected frames,
/// and returns the VA range (with guard page) to the coalescing
/// free list — last, so reuse cannot alias the teardown.
pub fn vfree(p: *mut u8) {
    let va = p as u64;
    // Claim the range first: registry removal stops new faults from
    // being claimed. An installer already past the lookup either
    // lands before the unmap below (its frame is then collected
    // from the PTE like any other) or classifies the cleared leaf
    // and fails cleanly.
    let Some(n) = SPACE.lock().live.remove(&va) else {
        return;
    };
    let phys_offset = shared::boot::boot_info::HHDM_BASE.0;
    let end = va + n * PAGE_SIZE;
    // Pages that are present right now need a cross-core TLB flush
    // before their frames are freed (demand-only pages have no TLB
    // entry anywhere: not-present entries are never cached). A page
    // faulted in by a racing installer after this scan is still
    // collected by the unmap below; only its flush can be missed,
    // and that interleaving is access-concurrent-with-`vfree`
    // (caller UB). Same-mm installers cannot race at all: they hold
    // mm READ against the mm WRITE taken for the unmap.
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
    // local CPU). Demand-only pages are skipped (no TLB entry).
    for &page in &present_vas {
        crate::smp::flush_tlb_page(page);
    }
    crate::memory::space::free_frame_batch(&to_free);
    // VA back to the coalescing free list LAST (see header).
    {
        let mut s = SPACE.lock();
        release_va(&mut s, va, n);
    }
}

/// Boot selftest: alloc/write/read/free roundtrip. The writes are
/// the first touch of each page, so they exercise `vmalloc_fault`
/// demand-fill; the reads then hit the installed frames.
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
