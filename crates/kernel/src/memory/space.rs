use core::ptr::write_bytes;
use core::sync::atomic::{AtomicU64, Ordering};

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use shared::boot::boot_info::HHDM_BASE;
use shared::memory::address::{PAGE_SIZE, PhysAddr, VirtAddr, align_down};
use shared::memory::allocator::FrameAllocator;
use shared::memory::error::AllocError;
use shared::memory::flags::PageTableFlags;
use shared::memory::mapper::Mapper;
use shared::memory::page::{PageTable, PageTableEntry};

use crate::sync::spinlock::{SpinLock, SpinLockGuard};
use crate::arch::{Arch, Current};

#[inline(always)]
fn read_cr3() -> PhysAddr {
    Current::root()
}

use crate::memory::FRAME_ALLOCATOR;

/// Increment one fork/exit diag counter (see `tasks::fork_diag`).
macro_rules! diag_add {
    ($name:ident, $n:expr) => {
        crate::tasks::diag_add(&crate::tasks::fork_diag::$name, $n)
    };
}

pub fn mapper_for(cr3: PhysAddr) -> Mapper<'static> {
    Mapper::new_with_offset(
        unsafe { &mut *(cr3 + HHDM_BASE.0).as_mut_ptr::<PageTable>() },
        HHDM_BASE.0,
    )
}

/// CONTRACT: caller holds the mm lock WRITE, or exclusively owns
/// `cr3` (elf loader building a fresh address space before siblings
/// can fault it). The huge-split below relies on that exclusion —
/// every mem/filemmap caller holds mm-write across this call — and
/// deliberately takes NO page-table lock: callers pass a held
/// FRAME_ALLOCATOR guard, so PT (FRAME->PT) would invert the
/// documented mm->PT->FRAME order.
pub fn map_demand_range(
    cr3: PhysAddr,
    start: u64,
    end: u64,
    flags: PageTableFlags,
    allocator: &mut impl FrameAllocator,
) {
    let mut mapper = mapper_for(cr3);
    // Mapper::ensure_table refuses a present-HUGE intermediate entry
    // (shared/mapper.rs), so a 4K install over a 2MiB PMD would fail
    // rather than corrupt the huge block. Split any huge PMD
    // overlapping the range first so the chunk's pages install normally
    // instead of being skipped: plain split under the caller's
    // mm-write / exclusive-CR3 exclusion (fork-split precedent in
    // fork_address_space_with_vmas), with the caller's allocator;
    // if the split fails (PT-frame OOM) skip the chunk's pages
    // instead of corrupting the block: they stay covered by the
    // huge PMD.
    let mut cur_chunk = u64::MAX;
    let mut skip_until = 0u64;
    for page in (start..end).step_by(PAGE_SIZE as usize) {
        let chunk = page & !(HUGE_SIZE - 1);
        if chunk != cur_chunk {
            cur_chunk = chunk;
            if huge_pmd_cr3(cr3, page).is_some() {
                if let Some(pmd) = pmd_entry_cr3(cr3, VirtAddr(page)) {
                    split_pmd_huge_entry(pmd, HHDM_BASE.0, allocator);
                }
                if huge_pmd_cr3(cr3, page).is_some() {
                    skip_until = chunk.saturating_add(HUGE_SIZE);
                }
            }
        }
        if page < skip_until {
            continue;
        }
        let _ = mapper.map_demand_4k(allocator, VirtAddr(page), flags);
    }
}

/// Drop one PTE reference to a frame (unified PageMeta refcount,
/// Linux put_page shape). Returns true iff it was the last ref
/// (caller deallocs after TLB flush). The global zero frame is
/// never freed (permanent owner ref from get_or_init_zero_frame).
fn cow_put_page(frame_pfn: u64) -> bool {
    let is_zero = GLOBAL_ZERO_FRAME
        .lock()
        .map_or(false, |zf| (zf.0 >> 12) == frame_pfn);
    if is_zero {
        crate::memory::frame::page_ref_sub(frame_pfn);
        return false;
    }
    crate::memory::frame::put_page(frame_pfn)
}

#[allow(dead_code)]
fn cow_oob(frame: u64, len: usize) -> bool {
    if (frame as usize) < len {
        return false;
    }
    static N: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
    if N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 4 {
        crate::dprintln!("[fork] cow SKIP frame={:#x} table_len={}", frame, len);
    }
    true
}

pub fn create_address_space(
    allocator: &mut impl FrameAllocator,
    phys_offset: u64,
) -> Result<PhysAddr, AllocError> {
    let pml4_phys = allocator.alloc_pages(1, PAGE_SIZE)?;
    let new = unsafe { &mut *(pml4_phys + phys_offset).as_mut_ptr::<PageTable>() };
    new.zero();

    let cur_phys = read_cr3();
    let cur = unsafe { &mut *(cur_phys + phys_offset).as_mut_ptr::<PageTable>() };

    for i in 256..512 {
        *new.entry_mut(i) = *cur.entry(i);
    }

    AS_CREATED.fetch_add(1, Ordering::Relaxed);
    diag_add!(AS_TABLES_ALLOC, 1); // the PML4 itself
    Ok(pml4_phys)
}

fn is_device_vaddr(vmas: Option<&crate::memory::vma::VmaList>, vaddr: u64) -> bool {
    if let Some(list) = vmas {
        if let Some(vma) = list.find(vaddr) {
            return matches!(vma.kind, crate::memory::vma::VmaKind::Device { .. });
        }
    }
    false
}

/// True when `t` holds at least one present entry the fork copy would
/// propagate. Non-present demand placeholders are NOT counted: a PT full of
/// them is not duplicated, the child re-faults those pages on first access,
/// saving one frame per empty PT -- the dominant page-table cost on
/// Chromium-sized sparse address spaces forked under memory pressure.
/// Skipping an empty subtree is semantically free (a later fault installs
/// the table through the demand path).
#[inline]
fn table_has_copyable_entries(t: &PageTable) -> bool {
    (0..512).any(|i| {
        let e = t.entry(i);
        e.is_present() || e.flags().contains(PageTableFlags::SWAP)
    })
}

#[allow(unused_assignments)]
pub fn fork_address_space_with_vmas(
    parent_pml4: PhysAddr,
    phys_offset: u64,
    vmas: Option<&crate::memory::vma::VmaList>,
) -> Result<PhysAddr, AllocError> {
    // Per-call frame allocation (LockedFrameAllocator locks
    // FRAME_ALLOCATOR per table): holding FRAME_ALLOCATOR across the
    // whole copy (the old caller pattern) convoys every other fault
    // for seconds on large address spaces (RAW SPIN DEADLOCK panics).
    let mut allocator = crate::memory::LockedFrameAllocator;
    let child_pml4 = create_address_space(&mut allocator, phys_offset)?;

    let parent = unsafe { &mut *(parent_pml4 + phys_offset).as_mut_ptr::<PageTable>() };
    let child = unsafe { &mut *(child_pml4 + phys_offset).as_mut_ptr::<PageTable>() };

    for pml4i in 0..256 {
        let pml4e = *parent.entry(pml4i);
        if !pml4e.is_present() {
            continue;
        }
        let pdpt = unsafe { &mut *(pml4e.address() + phys_offset).as_mut_ptr::<PageTable>() };
        // R1 (artifacts/heap-oom-rca §5): do not duplicate an empty subtree.
        if !table_has_copyable_entries(pdpt) {
            continue;
        }
        let child_pdpt_d = match allocator.alloc_pages(1, PAGE_SIZE) {
            Ok(f) => f,
            Err(e) => {
                destroy_address_space_inner(child_pml4, vmas, false, false);
                return Err(e);
            }
        };
        let child_pdpt = unsafe { &mut *(child_pdpt_d + phys_offset).as_mut_ptr::<PageTable>() };
        child_pdpt.zero();
        let mut pdpt_had_child = false;
        diag_add!(AS_TABLES_ALLOC, 1);
        child.entry_mut(pml4i).set_address(child_pdpt_d);
        child
            .entry_mut(pml4i)
            .set_flags(PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::USER);

        for pdpti in 0..512 {
            let pdpte = *pdpt.entry(pdpti);
            if !pdpte.is_present() {
                continue;
            }
            if pdpte.flags().contains(PageTableFlags::HUGE_PAGE) {
                // 1G leaf (large aligned device mapping via
                // `Mapper::map_range`): copy the entry verbatim like
                // a 4K device leaf below (no ref taken -- the device
                // owns the frames). Walking `pdpte.address()` as a
                // PD table would read device memory as PTEs.
                *child_pdpt.entry_mut(pdpti) = pdpte;
                crate::memory::frame::mark_device_owned_range(
                    pdpte.address().as_u64() >> 12,
                    (1u64 << 30) / PAGE_SIZE as u64,
                );
                pdpt_had_child = true;
                continue;
            }
            let pd = unsafe { &mut *(pdpte.address() + phys_offset).as_mut_ptr::<PageTable>() };
            // R1: skip PDs with no present entries.
            if !table_has_copyable_entries(pd) {
                continue;
            }
            let child_pd_p = match allocator.alloc_pages(1, PAGE_SIZE) {
                Ok(f) => f,
                Err(e) => {
                    destroy_address_space_inner(child_pml4, vmas, false, false);
                    return Err(e);
                }
            };
            let child_pd = unsafe { &mut *(child_pd_p + phys_offset).as_mut_ptr::<PageTable>() };
            child_pd.zero();
            let mut pd_had_child = false;
            diag_add!(AS_TABLES_ALLOC, 1);
            child_pdpt.entry_mut(pdpti).set_address(child_pd_p);
            child_pdpt.entry_mut(pdpti).set_flags(
                PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::USER,
            );
            pdpt_had_child = true;

            for pdi in 0..512 {
                let pde = *pd.entry(pdi);
                if !pde.is_present() {
                    continue;
                }
                if pde.flags().contains(PageTableFlags::HUGE_PAGE) {
                    // Split the parent's huge PMD in place (identical
                    // frames, 512 PTEs) so the copy below runs the
                    // normal per-page COW marking on both sides and
                    // the child never sees a PMD huge entry. Caller
                    // holds mm WRITE (proc.rs fork/clone sites),
                    // excluding fault-side installers, so no ptl
                    // is taken here; parent semantics are unchanged
                    // and the caller's post-copy TLB flush (inside
                    // mm WRITE) covers the COW markings on parent.
                    if !split_pmd_huge_entry(pd.entry_mut(pdi), phys_offset, &mut allocator) {
                        destroy_address_space_inner(child_pml4, vmas, false, false);
                        return Err(AllocError::OutOfMemory);
                    }
                }
                let pde = *pd.entry(pdi);
                let pt = unsafe { &mut *(pde.address() + phys_offset).as_mut_ptr::<PageTable>() };
                // R1: skip PTs holding no present leaves. Demand-only PTs
                // (placeholders for pages never touched by the parent) are
                // NOT duplicated: the child re-faults them on first access.
                // This saves one frame per empty PT -- the dominant page-table
                // cost on Chromium-sized sparse address spaces forked under
                // memory pressure (browser OOM).
                if !table_has_copyable_entries(pt) {
                    continue;
                }
                let child_pt_p = match allocator.alloc_pages(1, PAGE_SIZE) {
                    Ok(f) => f,
                    Err(e) => {
                        destroy_address_space_inner(child_pml4, vmas, false, false);
                        return Err(e);
                    }
                };
                let child_pt =
                    unsafe { &mut *(child_pt_p + phys_offset).as_mut_ptr::<PageTable>() };
                child_pt.zero();
                diag_add!(AS_TABLES_ALLOC, 1);
                child_pd.entry_mut(pdi).set_address(child_pt_p);
                child_pd.entry_mut(pdi).set_flags(
                    PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::USER,
                );
                pd_had_child = true;

                for pti in 0..512 {
                    let pte = *pt.entry(pti);
                    let vaddr = ((pml4i as u64) << 39)
                        | ((pdpti as u64) << 30)
                        | ((pdi as u64) << 21)
                        | ((pti as u64) << 12);
                    if pte.flags().contains(PageTableFlags::MMIO) || is_device_vaddr(vmas, vaddr) {
                        // Device-owned frame: its PTE holds no
                        // PageMeta ref (the device layer owns it and
                        // frees it at buffer release), so the child's
                        // copy takes none either. Mark it so a later
                        // exec teardown -- which walks with NO VMA
                        // list and cannot recognise this leaf --
                        // does not put the owner's sole ref and free
                        // a live device frame (see frame.rs
                        // META_DEVICE_OWNED). Present-only: a
                        // !present placeholder's address field is
                        // not a frame.
                        if pte.is_present() {
                            crate::memory::frame::mark_device_owned(pte.address().as_u64() >> 12);
                        }
                        *child_pt.entry_mut(pti) = pte;
                        continue;
                    }
                    if crate::vdso::is_vdso_range(vaddr) {
                        // Shared vDSO/vvar frames: copy verbatim, never
                        // COW-accounted (kernel-owned for its lifetime;
                        // freeing them on any process exit corrupts
                        // every other address space mapping them).
                        *child_pt.entry_mut(pti) = pte;
                        continue;
                    }
                    // MAP_SHARED mappings stay shared across fork: copy
                    // the PTE verbatim (writable stays writable in both).
                    // FILE_CACHE frames are dsocache-refcounted; anon
                    // frames get one PageMeta ref per child PTE (unified
                    // refcount -- the old COW_COUNTS/COUNTED_SHARED
                    // scheme is gone; COUNTED_SHARED is a legacy PTE bit
                    // nothing sets any more).
                    let found_vma = vmas.and_then(|list| list.find(vaddr));
                    let is_shared_vma = found_vma
                        .map(|v| v.flags & crate::memory::vma::MAP_SHARED != 0)
                        .unwrap_or(false);
                    let is_shm_vma = found_vma
                        .map(|v| {
                            matches!(v.kind, crate::memory::vma::VmaKind::Shm { .. })
                        })
                        .unwrap_or(false);
                    if is_shm_vma && pte.is_present() {
                        // SysV segment frames are owned by the segment
                        // (lifetime via nattch/IPC_RMID), never per-PTE:
                        // copy verbatim with the SHARED bit intact.
                        // The child's attachment records are cloned in
                        // Process::fork_from, which bumps nattch.
                        *child_pt.entry_mut(pti) = pte;
                        continue;
                    }
                    if is_shared_vma && pte.is_present() {
                        let frame = pte.address().as_u64() >> 12;
                        if pte.flags().contains(PageTableFlags::FILE_CACHE) {
                            *child_pt.entry_mut(pti) = pte;
                            crate::memory::dsocache::retain_from_frame(frame);
                        } else {
                            // Unified refcount: parent PTE ref pre-exists
                            // (counted at install); child copy adds one.
                            // Writable stays writable in both (MAP_SHARED).
                            *child_pt.entry_mut(pti) = pte;
                            crate::memory::frame::page_ref_add(frame, 1);
                        }
                        continue;
                    }
                    if pte.flags().contains(PageTableFlags::FILE_CACHE) {
                        // A forked process must not retain write access to a cached
                        // library page. Copy the parent PTE; if it is writable,
                        // clear WRITABLE and set COW on BOTH parent and child so
                        // the first write consumes one clean private page instead
                        // of modifying the shared DSO frame. `cow_write_fault`
                        // clears COW + FILE_CACHE on a private copy. FILE_CACHE
                        // frames carry no separate COW-table count (unified
                        // PageMeta refcount: this child PTE takes its own ref
                        // via `retain_from_frame` below, and every removal --
                        // `free_leaf`, the deferred teardown puts,
                        // `cow_write_fault`'s copy -- drops exactly one), so
                        // no `cow_add` here.
                        //
                        // The previous form (a) computed `frame` from `child_pt`,
                        // which is not populated yet in this iteration (-> 0,
                        // then a no-op `let _ = frame;`), and (b) overwrote the
                        // child with `*child_pt = pte;`, undoing the conversion
                        // and leaving the child WRITABLE into the shared DSO
                        // frame. See docs/TODO.md. (provable defect, no repro.)
                        let frame = pte.address().as_u64() >> 12;
                        let mut child_pte = pte;
                        if pte.flags().contains(PageTableFlags::WRITABLE) {
                            pt.entry_mut(pti).clear_flags(PageTableFlags::WRITABLE);
                            pt.entry_mut(pti).set_flags(PageTableFlags::COW);
                            child_pte.clear_flags(PageTableFlags::WRITABLE);
                            child_pte.set_flags(PageTableFlags::COW);
                        }
                        *child_pt.entry_mut(pti) = child_pte;
                        crate::memory::dsocache::retain_from_frame(frame);
                        continue;
                    }
                    if !pte.is_present() {
                        if pte.flags().contains(PageTableFlags::SWAP) {
                            // Swap entries have no frame refcount: duplicate the
                            // backing slot so parent and child fault in
                            // independently.
                            let old_slot = pte.address().as_u64() >> 12;
                            match crate::memory::swap::duplicate_slot(old_slot) {
                                Some(new_slot) => {
                                    let mut child_pte = pte;
                                    child_pte.set_address(PhysAddr(new_slot << 12));
                                    *child_pt.entry_mut(pti) = child_pte;
                                }
                                None => {
                                    destroy_address_space_inner(child_pml4, vmas, false, false);
                                    return Err(AllocError::OutOfMemory);
                                }
                            }
                        } else if pte.flags().contains(PageTableFlags::DEMAND_PAGING) {
                            // Copy demand paging entry directly (no frame to refcount)
                            *child_pt.entry_mut(pti) = pte;
                        }
                        continue;
                    }
                    let mut shared = pte;
                    let frame = pte.address().as_u64() >> 12;
                    if pte.flags().contains(PageTableFlags::COW) {
                        crate::memory::frame::page_ref_add(frame, 1);
                    } else {
                        shared.clear_flags(PageTableFlags::WRITABLE);
                        shared.set_flags(PageTableFlags::COW);
                        pt.entry_mut(pti).clear_flags(PageTableFlags::WRITABLE);
                        pt.entry_mut(pti).set_flags(PageTableFlags::COW);
                        crate::memory::frame::page_ref_add(frame, 1);
                    }
                    *child_pt.entry_mut(pti) = shared;
                }
                // Free an empty child PD: no PT in it held a present leaf
                // (all were demand-only placeholders, skipped above), so it
                // would be a wasted frame. Clear the PDPT pointer so the
                // child never references a freed table.
                if !pd_had_child {
                    allocator.dealloc_pages(child_pd_p, 1);
                    child_pdpt.entry_mut(pdpti).clear();
                }
            }
            if !pdpt_had_child {
                allocator.dealloc_pages(child_pdpt_d, 1);
                child.entry_mut(pml4i).clear();
            }
        }
    }
    // Drop stale writable TLB entries for the parent's COW-marked pages on
    // THIS CPU. The cross-core shootdown is deliberately NOT issued here: the
    // fork/clone callers hold FRAME_ALLOCATOR + process.lock across this copy,
    // and a target core spinning on either lock has IF=0 (SpinLock cli), so it
    // could never take the TLB IPI -- the initiator would burn its full spin
    // timeout on every fork. Callers flush right after dropping those locks
    // (`flush_tlb_all_mm`, still under mm WRITE, so no stale writable entry
    // survives into userspace).
    //
    // The former `write_cr3(parent_pml4)` loaded CR3 with the PCID field
    // zeroed: with CR4.PCIDE enabled that invalidates the kernel PCID-0
    // context, NOT the parent's PCID-tagged entries -- and the later NOFLUSH
    // switch back to the parent's PCID (`smp::switch_mm_locked`, whose
    // generation slot the shootdown updates without flushing locally) may
    // retain them, so a sibling COW-break could still read a stale writable
    // entry. Reloading CR3 with its current PCID tag and bit 63 clear
    // invalidates exactly the running context (SDM 4.10.4.1: a MOV to CR3
    // invalidates entries for the PCID in the new CR3), and is the old full
    // flush on non-PCID CPUs (raw CR3 has no low bits there).
    debug_assert_eq!(Current::root().0, parent_pml4.0);
    // `flush_all` reloads CR3 with its current PCID tag and bit 63 clear,
    // invalidating all non-global entries for the running context.
    Current::flush_all();
    Ok(child_pml4)
}

pub static GLOBAL_ZERO_FRAME: SpinLock<Option<PhysAddr>> = SpinLock::new(None);

pub fn get_or_init_zero_frame(allocator: &mut impl FrameAllocator) -> Option<PhysAddr> {
    let mut guard = GLOBAL_ZERO_FRAME.lock();
    if let Some(frame) = *guard {
        return Some(frame);
    }
    let frame = allocator.alloc_pages(1, PAGE_SIZE).ok()?;
    let dst = (frame.0 + HHDM_BASE.0) as *mut u8;
    unsafe {
        core::ptr::write_bytes(dst, 0, PAGE_SIZE as usize);
    }
    *guard = Some(frame);
    Some(frame)
}

trait FreeSink {
    /// Queue one frame for release. Returns false when the frame was
    /// rejected (corrupt batch / control block).
    fn emit(&mut self, frame: PhysAddr) -> bool;
}

impl FreeSink for alloc::vec::Vec<PhysAddr> {
    fn emit(&mut self, frame: PhysAddr) -> bool {
        let before = self.len();
        to_free_push(self, frame);
        self.len() > before
    }
}

fn free_leaf<S: FreeSink>(entry: PageTableEntry, sink: &mut S) -> bool {
    if !entry.is_present() {
        if entry.flags().contains(PageTableFlags::SWAP) {
            crate::memory::swap::free_slot_by_slot(entry.address().as_u64() >> 12);
        }
        return false;
    }
    if entry.flags().contains(PageTableFlags::MMIO) {
        return false;
    }
    // System V shared-memory frames are owned by the shm segment, not by any
    // single process. `destroy_address_space` / `unmap_user_range` clear the
    // PTE but must not return the frame to the allocator — another process may
    // still be attached. The segment frees its own frames on IPC_RMID once the
    // attach count reaches zero.
    if entry.flags().contains(PageTableFlags::SHARED) {
        return false;
    }
    // Unified put_page (Linux): every installed PTE holds one
    // PageMeta refcount (anon, COW, shared-anon, FILE_CACHE alike --
    // counted at install/fork; DSO residency is its own +1). Drop
    // this PTE's ref; collect iff it was the last (caller frees
    // after TLB flush). Non-buddy frames (state != ALLOC) are
    // skipped inside put_page -- a garbage PTE can never poison the
    // free list this way.
    let frame_pfn = entry.address().as_u64() >> 12;
    if cow_put_page(frame_pfn) {
        sink.emit(PhysAddr(frame_pfn << 12))
    } else {
        false
    }
}

/// Teardown put for one page-table level (a PDPT/PD/PT page or the
/// PML4 root): count the level as reached, then put its allocator ref.
/// A table page is never PTE-mapped, so it holds exactly one ref; a put
/// that does not retire the page is a leaked ref (or a put skipped by
/// `free_leaf`'s MMIO/SHARED early returns), recorded as AS_TABLES_HELD.
fn free_table_level<S: FreeSink>(
    entry: PageTableEntry,
    sink: &mut S,
    pending: &mut u64,
) {
    if !entry.is_present() {
        return;
    }
    diag_add!(AS_TABLES_SEEN, 1);
    if free_leaf(entry, sink) {
        *pending += 1;
    } else {
        diag_add!(AS_TABLES_HELD, 1);
    }
}

pub fn destroy_address_space(pml4_phys: PhysAddr) {
    destroy_address_space_with_vmas(pml4_phys, None);
}

// ---- Address-space sharing (CLONE_VM|CLONE_VFORK fast path) ----
//
// A vfork/posix_spawn child runs in its parent's address space until it
// execs or exits, so `sys_clone`/`sys_fork` (syscalls/proc.rs) install the
// parent's PML4, `Mm` and `MmLock` on the child `Process` instead of
// copying the whole table skeleton. Two Processes then name one PML4, so
// the root needs an owner count: without one the first `Process::drop`
// would tear the tables down under the second, and the second would
// double-free them.
//
// An entry exists only while the root is shared:
//   * absent     -> exactly one owner (the common, unshared case): a
//                   claim returns true and the caller destroys as before,
//   * shares n>1 -> n owners: a claim decrements and returns false,
//   * shares 0   is never stored: the last claim removes the entry.
//
// Every owner claims exactly once: `Process::drop` (directly through
// `destroy_address_space_with_vmas`, or through
// `defer_address_space_destroy` which claims eagerly and carries the
// decision on the queue entry) and the exec tail in syscalls/proc.rs
// before the pre-exec image is released. `share_address_space` runs under
// the shared address space's mm WRITE (the fork copy's lock), and the
// exec-tail claim runs under the same mm WRITE
// (`claim_address_space_locked`), so a fork can never install a share
// after the last owner claimed.
const AS_SHARE_SLOTS: usize = 64;

#[derive(Clone, Copy)]
struct AsShare {
    pml4: u64,
    shares: u32,
}

static AS_SHARES: SpinLock<[AsShare; AS_SHARE_SLOTS]> =
    SpinLock::new([AsShare { pml4: 0, shares: 0 }; AS_SHARE_SLOTS]);

/// Register one more Process owner of the address space rooted at
/// `pml4`. False when the registry is full or the root is already being
/// torn down; the caller then falls back to the normal table copy
/// (always safe).
pub fn share_address_space(pml4: u64) -> bool {
    if pml4 == 0 {
        return false;
    }
    let mut t = AS_SHARES.lock();
    for e in t.iter_mut() {
        if e.pml4 == pml4 {
            if e.shares == 0 {
                return false;
            }
            e.shares += 1;
            return true;
        }
    }
    for e in t.iter_mut() {
        if e.pml4 == 0 {
            e.pml4 = pml4;
            e.shares = 2; // the existing owner + the new borrower
            return true;
        }
    }
    false
}

/// Release one Process owner of the address space rooted at `pml4`.
/// True iff this was the last owner: the caller is then the single
/// destroyer and runs the teardown.
pub fn claim_address_space(pml4: u64) -> bool {
    let mut t = AS_SHARES.lock();
    for e in t.iter_mut() {
        if e.pml4 == pml4 {
            if e.shares == 0 {
                return false;
            }
            if e.shares > 1 {
                e.shares -= 1;
                return false;
            }
            *e = AsShare { pml4: 0, shares: 0 };
            return true;
        }
    }
    true
}

/// `claim_address_space` under the current thread's mm WRITE, so it
/// serialises with the fork share path (which shares under the same
/// lock). Nesting inside the flushed destroy's own mm write is fine:
/// `MmLock` allows same-thread write re-entry.
pub fn claim_address_space_locked(pml4: u64) -> bool {
    let mm_arc = fault_mm_lock_arc();
    let _g = mm_arc.as_ref().map(|l| l.write());
    claim_address_space(pml4)
}

/// TLB metadata for ONE address space, shared by every `Process` that
/// names the same PML4.
///
/// A `CLONE_VM`/vfork child runs in its parent's address space until it
/// execs or exits, so both Processes name one PML4 (`Process.cr3`) and
/// share one VMA table (`Process.mm`). This type is the third thing they
/// must share: the PCID, the TLB generation and the set of CPUs currently
/// running the space. Before it, those lived on `Process`, so two
/// Processes in one address space had two active-CPU masks and two PCIDs:
/// a mapping change by one side shot down only its own CPUs and left the
/// other side's PCID-tagged translations stale
/// (artifacts/oom-fixes/FORK-COST.md §2 gate 2; the multithreaded fix is
/// artifacts/oom-fixes/VFORK-MT.md).
///
/// Rules:
/// * `pcid` is allocated once per address space and freed by this type's
///   `Drop` -- exactly once, when the last Process owner drops its `Arc`.
///   Never free it from a Process.
/// * `active_cpus` is maintained by `smp::switch_mm_locked` /
///   `smp::clear_active_mm` through the per-CPU `CpuLocal.active_as`
///   registration: one bit per CPU currently running the space.
/// * `tlb_gen` is bumped by `smp::shootdown_others`; each CPU's
///   `pcid_gen` slot compares against it to decide a NOFLUSH switch.
pub struct AsTlb {
    pub pcid: u16,
    pub tlb_gen: AtomicU64,
    pub active_cpus: AtomicU64,
}

impl AsTlb {
    /// Fresh metadata for a new address space: a PCID (0 when
    /// unsupported), a unique generation base and an empty CPU mask.
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            pcid: alloc_pcid(),
            tlb_gen: AtomicU64::new(next_mm_gen()),
            active_cpus: AtomicU64::new(0),
        })
    }
}

impl Drop for AsTlb {
    fn drop(&mut self) {
        free_pcid(self.pcid);
    }
}

/// Invalidate this CPU's TLB entries for the running address space.
///
/// The vfork/CLONE_VM parent calls this right after `park_vfork_done`
/// returns (syscalls/proc.rs). While parked its CPU left the space
/// (`active_mm_cr3` cleared), so a child mapping change -- or a
/// shootdown the child issued under the shared PCID -- could not target
/// it; the child's generation bumps make the resume switch flush in
/// most cases, and this reload closes the rest (it reloads CR3 with the
/// current PCID tag, invalidating exactly the running context). Entries
/// on other CPUs are safe: a CPU not currently running this address
/// space always takes a flushing CR3 load on its next switch to it
/// (`active_mm_cr3` is cleared when a CPU leaves). Runs with the
/// parent's address space loaded; harmless if it was just reloaded.
pub fn flush_current_tlb_all() {
    Current::flush_all();
}

/// Address spaces whose last `Process` reference dropped while the
/// dropping thread held the mm lock for READ (e.g. inside a fault path
/// that killed the process). Destroying them there would be a
/// READ->WRITE upgrade - the self-deadlock `MmLock` panics on - so the
/// work is queued and drained by the idle loop, which holds no mm lock,
/// and by the exit funnel's post-switch hook once the exiting thread's
/// mm hold is gone (`drain_deferred_destroy_on_exit`).
///
/// The third field is the ownership claim taken when the entry was
/// queued: `true` means this Process was the last owner, so the drain
/// destroys; `false` means another owner still names the root and will
/// destroy it, so the drain only discards the entry. Claiming at drain
/// time instead would be a stale claim that could destroy a root
/// recycled for a different address space.
static DEFERRED_DESTROY: crate::sync::spinlock::SpinLock<
    Vec<(PhysAddr, Option<crate::memory::vma::VmaList>, bool)>,
> = crate::sync::spinlock::SpinLock::new(Vec::new());

pub fn defer_address_space_destroy(
    pml4_phys: PhysAddr,
    vmas: Option<crate::memory::vma::VmaList>,
) {
    let owns_destroy = claim_address_space(pml4_phys.0);
    DEFERRED_DESTROY
        .lock()
        .push((pml4_phys, vmas, owns_destroy));
}

/// Drain `DEFERRED_DESTROY`. Must run with no mm lock held (idle loop).
pub fn drain_deferred_address_space_destroy() {
    loop {
        let item = DEFERRED_DESTROY.lock().pop();
        match item {
            Some((pml4, vmas, owns_destroy)) => {
                if owns_destroy {
                    destroy_address_space_impl(pml4, vmas.as_ref(), false)
                }
            }
            None => break,
        }
    }
    // Writebacks queued by the teardowns above (and by earlier unmaps):
    // this loop holds no mm lock, which is the whole point (see
    // DEFERRED_WRITEBACK).
    drain_deferred_writebacks(WRITEBACKS_PER_IDLE_PASS);
    // Address spaces retired by an exec sibling-barrier timeout: destroyed
    // (flushed) once their last sibling has left, so a timeout cannot leak
    // a whole image permanently.
    drain_retired_address_spaces();
    #[cfg(feature = "diag")]
    as_loss_summary();
}

/// Exit-path drain of `DEFERRED_DESTROY` (R2, artifacts/heap-oom-rca):
/// address spaces whose last `Process` reference dropped while a fault
/// path held the mm lock for READ, queued by `Process::drop` and
/// otherwise drained only by the idle loop -- so a machine where every
/// CPU stays runnable keeps whole address spaces live until OOM.
///
/// Called from `smp::finish_switch` after the exit funnel's dying-thread
/// handle drops, i.e. off the victim's stack, on a live stack, with no
/// locks held, and long after the exit funnel released the victim's mm
/// read hold (`MmLock::release_read_hold_of`). It never takes mm_lock:
/// a queued address space is quiescent by construction (its last
/// `Process` reference is gone, so no thread can run in it), which is
/// exactly the idle drain's shape when it runs with no current thread.
/// `destroy_address_space_inner` is used directly instead of the public
/// wrapper because the wrapper takes the CURRENT thread's mm write --
/// an unrelated mm here.
///
/// Only the address-space queue: the writeback drain can block in disk
/// I/O and the exit funnel cannot park, and the retire watch is idle
/// cadence work with its own flush policy.
pub fn drain_deferred_destroy_on_exit() {
    // Interrupts are masked across the drain for the same reason as
    // `drain_retired_address_spaces`: this can run on the idle stack at
    // idle entry, which `cpu_idle_loop` resets on re-entry, so a timer
    // preemption mid-destroy would abandon the address space already
    // popped off the queue (leaked half-torn-down). The flushed destroy
    // manages its own IRQ window internally (`shootdown_common`).
    let flags = Current::irq_save();
    loop {
        // Statement-scoped guard (AGENTS.md §16.12): released before the
        // destroy takes any lock of its own.
        let item = DEFERRED_DESTROY.lock().pop();
        match item {
            // `owns_destroy` was decided when the entry was queued (see
            // DEFERRED_DESTROY): a non-owner entry has nothing left to
            // tear down -- the other owner's claim will.
            Some((pml4, vmas, owns_destroy)) => {
                if owns_destroy {
                    destroy_address_space_inner(pml4, vmas.as_ref(), true, true)
                }
            }
            None => break,
        }
    }
    Current::irq_restore(flags);
}

/// Deferred FILE_CACHE writebacks, one `(frame pfn, dirty)` per page.
///
/// `writeback_file_page` can block in the backing node's write path
/// (journal / block I/O), and its two remaining mm-locked callers cannot
/// drop the mm lock: `destroy_address_space_inner` runs under the mm
/// WRITE of `destroy_address_space_with_vmas` (or of a fork-error
/// caller), and `unmap_user_range`'s contract makes its caller hold mm
/// WRITE (AGENTS.md §16.16: never a sleeping function in a locked
/// context). So the mapping walks do not write the page where they find
/// it: they queue it here while they hold the mm lock, and the idle loop
/// -- which holds no mm lock at all -- performs the write.
///
/// Each queued entry owns ONE frame reference: `defer_file_writeback`
/// takes it (`page_ref_add`), the drain drops it (`page_ref_sub`) after
/// the write. That reference keeps the frame -- and with it the
/// DSO-cache entry, which eviction can only remove at refcount == 1 --
/// alive and holding the file's bytes until the write completes. The
/// PTE's own reference is still dropped exactly once by the walk's
/// `cow_put_page`; the queued +1/-1 pair is separate and never a second
/// put of the PTE's (AGENTS.md §16.10).
///
/// Lock order: a walk takes this leaf lock under mm
/// (`mm -> DEFERRED_WRITEBACK`); the drain takes it alone and drops it
/// before the writeback's DSO/BLK locks, so no cycle exists.
static DEFERRED_WRITEBACK: SpinLock<Vec<(u64, bool)>> = SpinLock::new(Vec::new());

/// Bound on writebacks per idle pass: one pass may spin on disk (idle has
/// no parkable thread, so virtio-blk's `blk_wait_parkable` keeps it on the
/// bounded spin path), and dispatch must not be starved by a huge backlog.
const WRITEBACKS_PER_IDLE_PASS: usize = 16;

/// Queue a FILE_CACHE page for writeback outside the mm lock. The caller
/// holds the mm lock and has not dropped the PTE reference yet.
fn defer_file_writeback(frame_pfn: u64, dirty: bool) {
    crate::memory::frame::page_ref_add(frame_pfn, 1);
    DEFERRED_WRITEBACK.lock().push((frame_pfn, dirty));
}

/// Drop one FILE_CACHE PTE reference, queueing the writeback first when
/// the page is dirty. Returns the frame to free when this was the last
/// reference; a queued writeback always leaves its own reference behind,
/// so a queued frame is never returned for freeing.
fn put_file_cache_page(frame_pfn: u64, dirty: bool) -> Option<PhysAddr> {
    if dirty {
        defer_file_writeback(frame_pfn, true);
    }
    if cow_put_page(frame_pfn) {
        if dirty {
            // Unreachable: the queued reference above keeps the count
            // above zero. Never hand a queued frame to the
            // flush-then-free path (double free / write-after-free).
            crate::dprintln!(
                "[writeback] queued frame {:#x} still hit zero on PTE put",
                frame_pfn
            );
            return None;
        }
        return Some(PhysAddr(frame_pfn << 12));
    }
    None
}

/// Write queued pages back and drop their references. Runs with no mm
/// lock held (idle loop).
fn drain_deferred_writebacks(max: usize) {
    for _ in 0..max {
        // Statement-scoped guard (AGENTS.md §16.12): never a scrutinee.
        let item = DEFERRED_WRITEBACK.lock().pop();
        let Some((frame_pfn, dirty)) = item else {
            break;
        };
        crate::memory::filemmap::writeback_file_page(frame_pfn, dirty);
        if crate::memory::frame::page_ref_sub(frame_pfn) {
            // Unreachable: a present FILE_CACHE PTE pins its cache entry,
            // so the residency reference survives this drop. Do NOT
            // dealloc here -- no remote TLB flush for this frame happened
            // after its PTE was cleared (flush-before-free), and leaking
            // one frame beats handing a stale translation a live one.
            crate::dprintln!(
                "[writeback] queued frame {:#x} dropped to zero (leaked)",
                frame_pfn
            );
        }
    }
}

/// Write back and dequeue every deferred FILE_CACHE page belonging to
/// `cache_id` (the per-file fdatasync/fsync path): a page queued by unmap
/// must be durable before fdatasync returns, not merely before the next
/// idle drain. Runs with no mm lock held (syscall context); each queued
/// entry owns one frame reference, dropped here exactly as
/// [`drain_deferred_writebacks`] drops it.
///
/// Lock order: DEFERRED_WRITEBACK -> FRAME_TO_KEY (nested, read-only).
/// No path takes DEFERRED_WRITEBACK while holding FRAME_TO_KEY or
/// DSO_CACHE (queue pushers hold only the mm lock; the idle drain holds
/// nothing), so this cannot close a cycle. A queued frame carries its
/// queue reference, so its DSO entry cannot be evicted — and its
/// FRAME_TO_KEY entry removed — while it is queued: the key match is
/// reliable. An entry processed here is removed from the queue before its
/// writeback, so each entry is written exactly once even if a concurrent
/// per-file drain races (worst case: this drain writes an entry whose key
/// matched a different inode — still correct, `writeback_file_page`
/// resolves the node from the entry's own key).
pub fn drain_deferred_writebacks_for(cache_id: u64) {
    loop {
        let idx = {
            let q = DEFERRED_WRITEBACK.lock();
            (0..q.len()).find(|&i| {
                crate::memory::dsocache::FRAME_TO_KEY
                    .lock()
                    .get(&q[i].0)
                    .map_or(false, |(ino, _)| *ino == cache_id)
            })
        };
        let Some(i) = idx else { break };
        let (pfn, dirty) = {
            let mut q = DEFERRED_WRITEBACK.lock();
            if i < q.len() {
                q.swap_remove(i)
            } else {
                continue;
            }
        };
        crate::memory::filemmap::writeback_file_page(pfn, dirty);
        if crate::memory::frame::page_ref_sub(pfn) {
            // Same unreachable branch as drain_deferred_writebacks: the
            // residency reference should survive this drop.
            crate::dprintln!(
                "[writeback] per-file queued frame {:#x} dropped to zero (leaked)",
                pfn
            );
        }
    }
}

/// Deferred FILE_CACHE PTE puts, one `(as_id, frame pfn, dirty)` per
/// page (coherence audit F4; PML4-ABA fix: artifacts/oom-fixes/PML4-KEY-FIX.md).
///
/// `unmap_user_range` clears a FILE_CACHE leaf and drops its PTE
/// reference BEFORE its caller's `flush_then_free` performs the remote
/// shootdown. With only the DSO-cache residency reference left the
/// frame sits at refcount 1, which is exactly the condition
/// `dsocache::evict_lru` frees on -- while remote stale translations
/// still map it (REPORT.md F4: wild write into a reallocated frame).
/// The put is therefore queued here, still holding the PTE reference,
/// and only run inside `flush_then_free` (or `destroy_address_space_inner`)
/// after the covering shootdown succeeds.
///
/// ABA ARGUMENT (before vs after):
///   * Before: entries were tagged with the raw physical PML4 address
///     (`mm_pml4 = read_cr3().0` / `pml4_phys.0`). If Process A timed out
///     in `flush_then_free` (leaving `(pml4_A, fpfn, dirty)` queued) and
///     `pml4_A` was later recycled to Process B, B's `flush_then_free` or
///     `destroy_address_space_flushed` would match `pml4_A` and drop A's
///     FILE_CACHE references on the strength of B's TLB flush -- which
///     never invalidated A's stale translations. `count_deferred_cache_puts`
///     would also misattribute A's stranded entries to B.
///   * After: entries are tagged with a monotonic, never-reused `as_id`
///     (`NEXT_AS_ID`, starting at 1; 0 = sentinel / unkeyed). `AS_IDS`
///     maps each live `pml4_phys` to its current `as_id`.
///     `destroy_address_space_inner` removes `pml4_phys` from `AS_IDS`
///     BEFORE freeing the PML4 frame, so a recycled physical PML4 always
///     receives a strictly greater `as_id` on its next owner (and B's
///     `flush_then_free` sees `None` until B defers its own puts).
///     Process B can therefore never match, drain, or count Process A's
///     pending puts.
///
/// Multi-owner note: a FILE_CACHE frame mapped by both A and B holds one
/// PageMeta refcount per PTE plus one DSO-cache residency ref. Flushing
/// A's address space only authorizes dropping A's own PTE ref; B's PTE
/// ref keeps the frame live. Keying by monotonic `as_id` ensures only
/// A's own flush can drop A's deferred ref.
///
/// A timed-out shootdown leaves its entries queued forever: the frame
/// stays referenced (leaked) rather than being handed to the allocator
/// under a possibly-stale entry (same H4 policy as `flush_then_free`'s
/// leaked frames).
///
/// Lock order: `AS_IDS` and `DEFERRED_CACHE_PUTS` are pure leaf locks
/// (never nested with each other, never taken under `FRAME_ALLOCATOR`).
/// A push/lookup happens under mm (`mm -> AS_IDS`, `mm -> DEFERRED_CACHE_PUTS`,
/// mirroring `mm -> DEFERRED_WRITEBACK`); the drain pops entries under
/// `DEFERRED_CACHE_PUTS` alone and releases it before `put_file_cache_page`
/// takes `GLOBAL_ZERO_FRAME` / `DEFERRED_WRITEBACK` or the caller frees
/// frames under `FRAME_ALLOCATOR`.
static NEXT_AS_ID: AtomicU64 = AtomicU64::new(1);
static AS_IDS: SpinLock<alloc::collections::BTreeMap<u64, u64>> =
    SpinLock::new(alloc::collections::BTreeMap::new());
static DEFERRED_CACHE_PUTS: SpinLock<Vec<(u64, u64, bool)>> = SpinLock::new(Vec::new());

fn next_as_id() -> u64 {
    NEXT_AS_ID.fetch_add(1, Ordering::Relaxed)
}

/// Return the live monotonic `as_id` for `mm_pml4`, assigning one lazily
/// if absent. Safe outside `FRAME_ALLOCATOR`.
fn as_id_or_assign(mm_pml4: u64) -> u64 {
    let mut map = AS_IDS.lock();
    if let Some(&id) = map.get(&mm_pml4) {
        return id;
    }
    let id = next_as_id();
    map.insert(mm_pml4, id);
    id
}

/// Look up the live monotonic `as_id` for `mm_pml4` without allocating.
fn as_id_get(mm_pml4: u64) -> Option<u64> {
    AS_IDS.lock().get(&mm_pml4).copied()
}

/// Remove and return the `as_id` for `mm_pml4` at address-space teardown,
/// retiring it permanently before `mm_pml4` can be recycled.
fn as_id_take(mm_pml4: u64) -> Option<u64> {
    AS_IDS.lock().remove(&mm_pml4)
}

/// Queue one FILE_CACHE PTE put for monotonic `as_id`. The caller holds
/// the mm lock; the PTE reference stays owned by the queue entry until
/// the drain.
fn defer_cache_put(as_id: u64, frame_pfn: u64, dirty: bool) {
    DEFERRED_CACHE_PUTS
        .lock()
        .push((as_id, frame_pfn, dirty));
}

/// Pop one queued put belonging to monotonic `as_id`. Statement-scoped
/// guard (AGENTS.md §16.12): the lock is released before the caller's put
/// takes any other lock.
fn pop_deferred_cache_put(as_id: u64) -> Option<(u64, bool)> {
    let mut q = DEFERRED_CACHE_PUTS.lock();
    let i = q.iter().position(|e| e.0 == as_id)?;
    let (_, frame_pfn, dirty) = q.swap_remove(i);
    Some((frame_pfn, dirty))
}

/// Release the queued puts of monotonic `as_id` whose covering shootdown
/// has completed, appending frames that reached zero to `freed` (the
/// caller frees them after the flush). `freed` must only receive frames
/// once a remote flush for `as_id` succeeded.
fn drain_deferred_cache_puts(as_id: u64, freed: &mut alloc::vec::Vec<PhysAddr>) {
    while let Some((frame_pfn, dirty)) = pop_deferred_cache_put(as_id) {
        if let Some(frame) = put_file_cache_page(frame_pfn, dirty) {
            freed.push(frame);
        }
    }
}

// ── [as-loss] whole-address-space loss accounting ─────────────────────
//
// A whole-AS loss is an address space orphaned without being torn down:
// the exec tail skips the destroy (shared CR3, or a sibling barrier
// timeout) or the teardown's TLB shootdown never completes (H4). Per-leaf
// missed puts are a different class (the [oom-snap-owners] put stamps);
// these events strand an entire image, so each is attributed to the PML4
// that was lost.
//
// Event line (one per event):
//   [as-loss] kind=<kind> pml4=<phys> pages=<n> total=<n> <detail>
//
// `pages` is exact only where the AS is provably quiescent (flush-timeout:
// the collected batch plus the puts still queued for this PML4). For a
// skip it is 0 = uncounted: walking an AS that a live sibling may still
// execute in is exactly what the skip exists to avoid.
//
// Kinds:
//   cr3-shared              exec tail: another Process names the old CR3,
//                           so that Process's drop owns the destroy
//   sibling-barrier-timeout exec tail: a purged sibling did not leave the
//                           old AS in time; the AS is handed to the idle
//                           loop and destroyed once it does (reported as
//                           `retired` in the summary)
//   flush-timeout           teardown: shootdown incomplete, batch leaked
//
// Counters are always compiled in (the events are rare); the periodic
// summary is a diag-build line drained by the idle loop. `as_created` /
// `as_destroyed` make a spawn-N slope self-attributing: a nonzero
// `as_live` growth after every child is reaped is an AS whose Process
// never dropped (or a skipped destroy), independent of the rc histogram.

static AS_LOSS_EVENTS: AtomicU64 = AtomicU64::new(0);
static AS_LOSS_PAGES: AtomicU64 = AtomicU64::new(0);
static AS_LOSS_CR3_SHARED: AtomicU64 = AtomicU64::new(0);
static AS_LOSS_SIBLING_TIMEOUT: AtomicU64 = AtomicU64::new(0);
static AS_LOSS_FLUSH_TIMEOUT: AtomicU64 = AtomicU64::new(0);
static AS_LOSS_RETIRED: AtomicU64 = AtomicU64::new(0);
static AS_CREATED: AtomicU64 = AtomicU64::new(0);
static AS_DESTROYED: AtomicU64 = AtomicU64::new(0);

/// Record one whole-AS loss (or skip) event: bump its kind counter and
/// the cumulative page total, then print the attributed line. `detail`
/// is appended verbatim (empty = no extra fields).
pub fn as_loss_event(kind: &str, pml4: u64, pages: u64, detail: &str) {
    match kind {
        "cr3-shared" => {
            AS_LOSS_CR3_SHARED.fetch_add(1, Ordering::Relaxed);
        }
        "sibling-barrier-timeout" => {
            AS_LOSS_SIBLING_TIMEOUT.fetch_add(1, Ordering::Relaxed);
        }
        "flush-timeout" => {
            AS_LOSS_FLUSH_TIMEOUT.fetch_add(1, Ordering::Relaxed);
        }
        _ => {}
    }
    AS_LOSS_EVENTS.fetch_add(1, Ordering::Relaxed);
    let total = AS_LOSS_PAGES.fetch_add(pages, Ordering::Relaxed) + pages;
    if detail.is_empty() {
        crate::dprintln!(
            "[as-loss] kind={} pml4={:#x} pages={} total={}",
            kind,
            pml4,
            pages,
            total
        );
    } else {
        crate::dprintln!(
            "[as-loss] kind={} pml4={:#x} pages={} total={} {}",
            kind,
            pml4,
            pages,
            total,
            detail
        );
    }
}

/// Number of FILE_CACHE puts still queued for monotonic `as_id` (their PTE
/// references are stranded if the shootdown never completes).
fn count_deferred_cache_puts(as_id: u64) -> usize {
    DEFERRED_CACHE_PUTS
        .lock()
        .iter()
        .filter(|e| e.0 == as_id)
        .count()
}

/// `(as_created, as_destroyed, as_loss_events, as_loss_pages, cr3_shared,
/// sibling_timeout, flush_timeout)` -- for the `[oom-snap]` dump in
/// `frame.rs` (RCA §5.1) or any other diag line. `as_created -
/// as_destroyed` is the number of address spaces not yet torn down; at
/// OOM a large positive delta with no live Process proves a whole-AS leak.
pub fn as_loss_snapshot() -> (u64, u64, u64, u64, u64, u64, u64) {
    (
        AS_CREATED.load(Ordering::Relaxed),
        AS_DESTROYED.load(Ordering::Relaxed),
        AS_LOSS_EVENTS.load(Ordering::Relaxed),
        AS_LOSS_PAGES.load(Ordering::Relaxed),
        AS_LOSS_CR3_SHARED.load(Ordering::Relaxed),
        AS_LOSS_SIBLING_TIMEOUT.load(Ordering::Relaxed),
        AS_LOSS_FLUSH_TIMEOUT.load(Ordering::Relaxed),
    )
}

/// Queue lengths for the `[oom-snap-owners]` line:
/// `(deferred_destroy, deferred_writeback, deferred_cache_puts,
/// retire_watch)`, each `None` when its `try_lock` failed.
///
/// `try_lock` only: the caller runs with `FRAME_ALLOCATOR` held
/// (`oom_snapshot`), and a queue holder may itself be waiting on a
/// frame -- exactly how an un-drained queue stays non-empty -- so a
/// blocking lock here could deadlock. Never allocates; the guards are
/// statement-scoped temporaries.
pub fn deferred_lengths() -> (Option<usize>, Option<usize>, Option<usize>, Option<usize>) {
    (
        DEFERRED_DESTROY.try_lock().map(|g| g.len()),
        DEFERRED_WRITEBACK.try_lock().map(|g| g.len()),
        DEFERRED_CACHE_PUTS.try_lock().map(|g| g.len()),
        RETIRE_WATCH.try_lock().map(|g| g.len()),
    )
}

/// `(as_created, as_destroyed)` for the `[oom-snap-owners]` line: the
/// difference is the number of address spaces not yet torn down (a
/// positive delta at OOM with no live Process = whole-AS leak or an
/// un-drained deferred queue). Lock-free.
pub fn as_created_destroyed() -> (u64, u64) {
    (
        AS_CREATED.load(Ordering::Relaxed),
        AS_DESTROYED.load(Ordering::Relaxed),
    )
}

/// Address space handed to the idle loop by the exec tail after the
/// sibling barrier timed out: it cannot be freed while a purged sibling
/// may still execute in it, but it must not be leaked either.
struct AsRetireEntry {
    pml4: PhysAddr,
    /// The old image's VMA snapshot (device leaves must be classified).
    vmas: Option<crate::memory::vma::VmaList>,
    /// The barrier set, held WEAKLY: the watcher must not pin a Thread
    /// (and, through it, the Process) that would otherwise drop. A failed
    /// upgrade means the Thread is gone and can never run again.
    handles: Vec<WeakThread>,
}

type WeakThread = alloc::sync::Weak<crate::sync::spinlock::SpinLock<crate::tasks::Thread>>;

static RETIRE_WATCH: SpinLock<Vec<AsRetireEntry>> = SpinLock::new(Vec::new());

/// Hand the old address space to the idle loop for a flushed destroy once
/// every purged sibling has left it. The exec tail calls this instead of
/// destroying when the barrier timed out: `purge_done` is the same gate
/// the barrier spins on, so the destroy keeps the H3 safety policy (never
/// free under a possibly-stale sibling) while removing the permanent leak.
pub fn retire_address_space_after_siblings(
    pml4: PhysAddr,
    vmas: Option<crate::memory::vma::VmaList>,
    handles: &[crate::tasks::ThreadHandle],
) {
    RETIRE_WATCH.lock().push(AsRetireEntry {
        pml4,
        vmas,
        handles: handles
            .iter()
            .map(|h| alloc::sync::Arc::downgrade(h))
            .collect(),
    });
}

/// Idle-only: destroy retired address spaces whose siblings are all
/// purge-done. Runs with no mm lock held (the old AS has no users left),
/// so the flushed destroy here is the same H3/H4 shape as the exec path.
///
/// Interrupts are masked across the whole drain: this runs on the per-CPU
/// idle stack, which `cpu_idle_loop` resets on re-entry, so a timer
/// preemption here would abandon the remaining entries (their Weak handles
/// and VMA snapshots would never drop, and the retired AS would never be
/// destroyed). The flushed destroy manages its own IRQ window internally
/// (`shootdown_common`, no_preempt).
fn drain_retired_address_spaces() {
    let flags = Current::irq_save();
    let entries = {
        let mut g = RETIRE_WATCH.lock();
        if g.is_empty() {
            Current::irq_restore(flags);
            return;
        }
        core::mem::take(&mut *g)
    };
    let mut keep = Vec::new();
    for e in entries {
        let ready = e.handles.iter().all(|w| match w.upgrade() {
            Some(h) => h.lock().purge_done.load(Ordering::Acquire),
            // The Thread is gone: it can never execute in the old AS.
            None => true,
        });
        if ready {
            let before = AS_LOSS_FLUSH_TIMEOUT.load(Ordering::Relaxed);
            destroy_address_space_flushed(e.pml4, e.vmas.as_ref());
            if AS_LOSS_FLUSH_TIMEOUT.load(Ordering::Relaxed) == before {
                // No H4 leak during this destroy: the retired image is
                // really gone (a concurrent flush-timeout elsewhere can
                // only undercount this diagnostic).
                AS_LOSS_RETIRED.fetch_add(1, Ordering::Relaxed);
            }
            drop(e.handles);
        } else {
            keep.push(e);
        }
    }
    if !keep.is_empty() {
        RETIRE_WATCH.lock().extend(keep);
    }
    Current::irq_restore(flags);
}

/// Periodic [as-loss] summary (diag builds, idle cadence), followed by
/// the change-gated [fork-diag] lifetime line.
#[cfg(feature = "diag")]
fn as_loss_summary() {
    let forced = as_loss_summary_slow();
    fork_diag_summary(forced);
}

/// The 16384-tick [as-loss] block. Returns true when it printed, so the
/// [fork-diag] line mirrors that cadence as well as printing on change.
#[cfg(feature = "diag")]
fn as_loss_summary_slow() -> bool {
    static LAST: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
    let now = crate::time::TICKS.load(Ordering::Relaxed) as usize;
    let last = LAST.load(Ordering::Relaxed);
    if now < last + 16384 {
        return false;
    }
    LAST.store(now, Ordering::Relaxed);
    let created = AS_CREATED.load(Ordering::Relaxed);
    let destroyed = AS_DESTROYED.load(Ordering::Relaxed);
    // One lock at a time (statement-scoped guards): no path holds two of
    // these queues together, so the summary must not either (AGENTS.md §1).
    let retire_pending = { RETIRE_WATCH.lock().len() as u64 };
    let deferred_destroy = { DEFERRED_DESTROY.lock().len() as u64 };
    let deferred_cache_puts = { DEFERRED_CACHE_PUTS.lock().len() as u64 };
    crate::dprintln!(
        "[as-loss] summary events={} pages={} cr3_shared={} sibling_timeout={} flush_timeout={} retired={} as_created={} as_destroyed={} as_live={} retire_pending={} deferred_destroy={} deferred_cache_puts={}",
        AS_LOSS_EVENTS.load(Ordering::Relaxed),
        AS_LOSS_PAGES.load(Ordering::Relaxed),
        AS_LOSS_CR3_SHARED.load(Ordering::Relaxed),
        AS_LOSS_SIBLING_TIMEOUT.load(Ordering::Relaxed),
        AS_LOSS_FLUSH_TIMEOUT.load(Ordering::Relaxed),
        AS_LOSS_RETIRED.load(Ordering::Relaxed),
        created,
        destroyed,
        created.saturating_sub(destroyed),
        retire_pending,
        deferred_destroy,
        deferred_cache_puts,
    );
    true
}

/// Fork/exit lifetime attribution (artifacts/memory/FORK-EXIT-LEAK.md).
/// Every pair's delta is the number of that object still alive, so a
/// spawn-N slope names the leaking lifetime directly:
///   proc_delta   >0 and growing  => Process retained after reap
///   thread_delta >0 and growing  => Thread retained (pins Process+AS)
///   kstack_unowned growing      => stack abandoned by a divergent path
///                                  (exec morph, see the report)
///   as_tables_held >0            => teardown could not retire a table
///   heap_used growing           => live kernel-heap bytes (stacks and
///                                  Process/Thread/VMA/fd objects)
///
/// Printed at the [as-loss] cadence and, between those, whenever any
/// value changed (floor 256 ticks ~= 2.5 s at the 100 Hz tick) so a short
/// leak run still yields a slope. Idle context only, no locks held.
#[cfg(feature = "diag")]
fn fork_diag_summary(forced: bool) {
    static LAST_TICKS: AtomicU64 = AtomicU64::new(0);
    static LAST_SIG: AtomicU64 = AtomicU64::new(0);
    let now = crate::time::TICKS.load(Ordering::Relaxed) as u64;
    let last = LAST_TICKS.load(Ordering::Relaxed);
    if !forced && now < last.saturating_add(256) {
        return;
    }
    let (fork_created, exit_destroyed, threads_alloc, threads_free, kstack_alloc, kstack_free, kstack_skip) =
        crate::tasks::fork_diag_values();
    use crate::tasks::fork_diag;
    let (as_alloc, as_seen, as_free, as_held) = (
        fork_diag::AS_TABLES_ALLOC.load(Ordering::Relaxed),
        fork_diag::AS_TABLES_SEEN.load(Ordering::Relaxed),
        fork_diag::AS_TABLES_FREE.load(Ordering::Relaxed),
        fork_diag::AS_TABLES_HELD.load(Ordering::Relaxed),
    );
    // Tables detached by the unmap reclaim (separate ledger, see
    // AS_TABLES_RECLAIMED): a nonzero value here with as_tables_alloc
    // flat proves munmap is returning tables, not just leaves.
    let as_reclaimed = AS_TABLES_RECLAIMED.load(Ordering::Relaxed);
    // Change detector for the print gate: a fold, not an identity --
    // a collision only skips one diag line.
    let sig = fork_created
        ^ exit_destroyed.rotate_left(7)
        ^ threads_alloc.rotate_left(13)
        ^ threads_free.rotate_left(19)
        ^ kstack_alloc.rotate_left(25)
        ^ kstack_free.rotate_left(31)
        ^ kstack_skip.rotate_left(37)
        ^ as_alloc.rotate_left(41)
        ^ as_seen.rotate_left(43)
        ^ as_free.rotate_left(47)
        ^ as_held.rotate_left(53)
        ^ as_reclaimed.rotate_left(59);
    if !forced && sig == LAST_SIG.load(Ordering::Relaxed) {
        return;
    }
    LAST_TICKS.store(now, Ordering::Relaxed);
    LAST_SIG.store(sig, Ordering::Relaxed);
    let threads_live = threads_alloc.saturating_sub(threads_free);
    // Stacks allocated but owned by no live Thread: per-CPU idle/NMI
    // stacks (constant) plus any stack a divergent path abandoned.
    let kstack_unowned = kstack_alloc
        .saturating_sub(kstack_free)
        .saturating_sub(threads_live);
    let proc_table = { crate::tasks::PROCESS_TABLE.lock().len() as u64 };
    crate::dprintln!(
        "[fork-diag] fork_created={} exit_destroyed={} proc_delta={} proc_table={} threads_alloc={} threads_free={} thread_delta={} kstack_alloc={} kstack_free={} kstack_skip={} kstack_unowned={} heap_used={} as_tables_alloc={} as_tables_seen={} as_tables_free={} as_tables_held={} as_tables_reclaimed={}",
        fork_created,
        exit_destroyed,
        fork_created as i64 - exit_destroyed as i64,
        proc_table,
        threads_alloc,
        threads_free,
        threads_alloc as i64 - threads_free as i64,
        kstack_alloc,
        kstack_free,
        kstack_skip,
        kstack_unowned,
        crate::memory::slab::heap_used(),
        as_alloc,
        as_seen,
        as_free,
        as_held,
        as_reclaimed,
    );
}

pub fn destroy_address_space_with_vmas(
    pml4_phys: PhysAddr,
    vmas: Option<&crate::memory::vma::VmaList>,
) {
    // One Process owner at a time: a CLONE_VM|CLONE_VFORK child shares
    // the root with its parent (AS_SHARES), and only the last owner may
    // tear it down. No entry = sole owner = destroy, the common case.
    if !claim_address_space(pml4_phys.0) {
        return;
    }
    destroy_address_space_impl(pml4_phys, vmas, false);
}

/// Like `destroy_address_space_with_vmas`, but flushes every other
/// online CPU's TLB after the teardown walk and BEFORE any frame is
/// freed (audit H3, exec path). Residue from the old image can sit
/// on CPUs that ran siblings of the dying image; freeing first would
/// let a stale entry write into frames the new image reuses. If the
/// flush cannot complete (frozen target) the whole batch leaks
/// instead (audit H4). The caller must already have stopped every
/// thread that can execute in the old AS (exec's sibling barrier):
/// this orders residue removal before the free, it cannot stop a
/// live sibling re-walking the tables.
pub fn destroy_address_space_flushed(
    pml4_phys: PhysAddr,
    vmas: Option<&crate::memory::vma::VmaList>,
) {
    destroy_address_space_impl(pml4_phys, vmas, true);
}

/// A frame the teardown may dereference as a page table: covered by
/// `PageMeta` (inside RAM the buddy hands out) and live (nonzero
/// refcount). A table holds its allocator reference for the whole
/// walk, so a zero refcount means the page was already returned --
/// a double destroy or an early free, never a table this walk owns.
fn live_ram_frame(pfn: u64) -> bool {
    crate::memory::frame::meta_of(pfn as usize)
        .map_or(false, |m| m.refcount.load(Ordering::Relaxed) != 0)
}

/// Push onto the teardown batch only after re-validating the Vec's
/// control block. `to_free` lives on the kernel stack; a corrupted
/// walk can free and recycle that stack page, after which the next
/// push would store through a garbage pointer -- exactly the wild
/// write this file's guards exist to stop. A corrupted batch is
/// reported and the frame is leaked: writing through the pointer
/// would corrupt an unrelated frame.
fn to_free_push(to_free: &mut alloc::vec::Vec<PhysAddr>, frame: PhysAddr) {
    let ptr = to_free.as_ptr() as u64;
    let cap = to_free.capacity();
    let len = to_free.len();
    // Vec invariant: capacity 0 keeps the alignment dangling pointer;
    // a real buffer is either an HHDM alias of buddy memory or in the
    // vmalloc window (the only two heap sources).
    let ptr_ok = if cap == 0 {
        ptr == core::mem::align_of::<PhysAddr>() as u64
    } else {
        ptr >= HHDM_BASE.0 || crate::memory::vmalloc::is_vmalloc(ptr)
    };
    if len > cap || !ptr_ok {
        static N: AtomicU64 = AtomicU64::new(0);
        if N.fetch_add(1, Ordering::Relaxed) < 8 {
            crate::dprintln!(
                "[destroy] to_free control block corrupted: ptr={:#x} cap={} len={} -- dropping frame {:#x} (leaked)",
                ptr,
                cap,
                len,
                frame.0
            );
        }
        return;
    }
    to_free.push(frame);
}

/// Teardown collector. The flushed walk (exec) batches every frame in a Vec
/// so the global TLB flush can run before any free. The unflushed walk
/// (Process::drop / OOM victim teardown) must not grow a Vec: at OOM the
/// victim still holds the last free RAM, so a 64 KiB Vec growth panics and
/// pins the whole address space. In that mode frames stream through a fixed
/// stack buffer and are freed in small chunks during the walk.
struct DestroyFreeSink {
    to_free: alloc::vec::Vec<PhysAddr>,
    stream: [PhysAddr; 64],
    stream_len: usize,
    immediate: bool,
}

impl DestroyFreeSink {
    fn new(immediate: bool) -> Self {
        Self {
            to_free: alloc::vec::Vec::new(),
            stream: [PhysAddr(0); 64],
            stream_len: 0,
            immediate,
        }
    }

    fn flush_stream(&mut self) {
        if self.stream_len == 0 {
            return;
        }
        free_frame_batch(&self.stream[..self.stream_len]);
        self.stream_len = 0;
    }
}

impl FreeSink for DestroyFreeSink {
    fn emit(&mut self, frame: PhysAddr) -> bool {
        if !self.immediate {
            let before = self.to_free.len();
            to_free_push(&mut self.to_free, frame);
            return self.to_free.len() > before;
        }
        if self.stream_len == self.stream.len() {
            self.flush_stream();
        }
        self.stream[self.stream_len] = frame;
        self.stream_len += 1;
        true
    }
}

/// Gate for dereferencing a present NON-LEAF entry as a page table.
///
/// Every walk in this file trusts `entry.address()`; nothing checks
/// it. A corrupted entry -- or a table page that an earlier double
/// destroy/early free returned to the buddy and something else now
/// owns -- makes the teardown read a foreign object as PTEs and then
/// put frames this address space does not own (a kernel stack or the
/// `to_free` buffer among them). That is the wild-write class this
/// guard exists for: the fault surfaces far from the corruption.
/// Requirements: the frame is live RAM, and the entry carries none of
/// the leaf-only ownership bits (a device/SysV/file-cache page is
/// never a table). On failure: loud diag, count the table as held,
/// and let the caller skip the whole subtree -- leak it, never put it.
fn table_entry_deref_ok(entry: PageTableEntry, level: &'static str) -> bool {
    let pfn = entry.address().as_u64() >> 12;
    let flags = entry.flags();
    let leaf_only = flags.contains(PageTableFlags::MMIO)
        || flags.contains(PageTableFlags::SHARED)
        || flags.contains(PageTableFlags::COUNTED_SHARED)
        || flags.contains(PageTableFlags::FILE_CACHE);
    let frame_live = live_ram_frame(pfn);
    if !leaf_only && frame_live {
        return true;
    }
    static BOGUS: AtomicU64 = AtomicU64::new(0);
    let n = BOGUS.fetch_add(1, Ordering::Relaxed);
    diag_add!(AS_TABLES_HELD, 1);
    if n < 8 {
        crate::dprintln!(
            "[destroy] bogus table entry: level={} addr={:#x} flags={:#x} pfn={:#x} leaf_only={} frame_live={} -- subtree skipped (leaked)",
            level,
            entry.address().as_u64(),
            flags.bits(),
            pfn,
            leaf_only,
            frame_live
        );
    }
    false
}

/// Root gate: the PML4 itself must be a live RAM frame before the walk.
/// A destroy of an address space already handed back (double destroy)
/// would read whatever now owns the page as PML4 entries and descend
/// into foreign objects. Same policy as the per-level guard: refuse
/// loudly rather than walk garbage.
fn root_deref_ok(pml4_phys: PhysAddr) -> bool {
    if live_ram_frame(pml4_phys.0 >> 12) {
        return true;
    }
    diag_add!(AS_TABLES_HELD, 1);
    crate::dprintln!(
        "[destroy] pml4 root {:#x} is not a live RAM frame -- refusing the walk (double destroy?)",
        pml4_phys.0
    );
    false
}

fn destroy_address_space_impl(
    pml4_phys: PhysAddr,
    vmas: Option<&crate::memory::vma::VmaList>,
    flush_before_free: bool,
) {
    // Teardown is a writer vs fault installation on sibling threads
    // of the same mm (exit path: siblings already purged; exec path:
    // the exec'ing thread owns the transition).
    let mm_arc = fault_mm_lock_arc();
    let _mm_guard = mm_arc.as_ref().map(|l| l.write());
    destroy_address_space_inner(pml4_phys, vmas, true, flush_before_free);
}

/// Teardown walk with NO mm-lock acquisition (public wrapper above
/// takes mm WRITE; `fork_address_space_with_vmas` calls this on its
/// error paths while its caller already holds mm WRITE, and a second
/// acquire would only nest). `writeback=false` (fork-error cleanup)
/// drops refs without flushing dirty FILE_CACHE pages: those leaves
/// are copies -- the parent still maps the frame and its own teardown
/// owns the flush -- and it keeps file/node locks out from under the
/// caller's process.lock.
fn destroy_address_space_inner(
    pml4_phys: PhysAddr,
    vmas: Option<&crate::memory::vma::VmaList>,
    writeback: bool,
    flush_before_free: bool,
) {
    let phys_offset = HHDM_BASE.0;
    if !root_deref_ok(pml4_phys) {
        return;
    }
    // Retire this PML4's monotonic `as_id` BEFORE walking/freeing so any
    // subsequent process that reuses `pml4_phys` gets a strictly greater
    // `as_id` and can never drain puts stranded by this teardown (ABA fix).
    let as_id = if flush_before_free {
        as_id_take(pml4_phys.0).unwrap_or_else(next_as_id)
    } else {
        as_id_take(pml4_phys.0).unwrap_or(0)
    };
    // Never hold FRAME_ALLOCATOR across the walk (a fault taken mid-walk on
    // this CPU reenters it via the COW/demand alloc paths). The flushed walk
    // batches into a Vec; the unflushed exit/OOM walk streams through a fixed
    // stack buffer so an exhausted heap cannot fail a 64 KiB Vec growth.
    let mut sink = DestroyFreeSink::new(!flush_before_free);
    // Page-table pages in `to_free`: counted as AS_TABLES_FREE once the
    // flush (if any) completed, or AS_TABLES_HELD when the batch leaks.
    let mut tables_pending: u64 = 0;

    unsafe {
        let pml4 = &mut *(pml4_phys + phys_offset).as_mut_ptr::<PageTable>();
        for pml4i in 0..256 {
            let pml4e = *pml4.entry(pml4i);
            if !pml4e.is_present() {
                continue;
            }
            // Never dereference a garbage table pointer: see
            // table_entry_deref_ok (skip = leak the whole subtree).
            if !table_entry_deref_ok(pml4e, "pml4e") {
                continue;
            }
            let pdpt = &mut *(pml4e.address() + phys_offset).as_mut_ptr::<PageTable>();
            for pdpti in 0..512 {
                let pdpte = *pdpt.entry(pdpti);
                if !pdpte.is_present() {
                    continue;
                }
                if pdpte.flags().contains(PageTableFlags::HUGE_PAGE) {
                    // 1G leaf. Mirror the 2MiB PMD arm below: a
                    // SHARED (non-FILE_CACHE) or MMIO leaf is owned
                    // elsewhere (SysV segment / device), and a
                    // device-VMA leaf's frames belong to the device
                    // (no PTE ref was ever taken) -- none of those
                    // may be put here. The previous single
                    // `free_leaf` put only the base frame's ref and
                    // ignored the device check entirely, freeing
                    // one interior page of a live mapping.
                    let chunk_va = ((pml4i as u64) << 39) | ((pdpti as u64) << 30);
                    let fl = pdpte.flags();
                    if fl.contains(PageTableFlags::MMIO)
                        || (fl.contains(PageTableFlags::SHARED)
                            && !fl.contains(PageTableFlags::FILE_CACHE))
                        || is_device_vaddr(vmas, chunk_va)
                    {
                        continue;
                    }
                    let base_pfn = (pdpte.address().as_u64() & !((1u64 << 30) - 1)) >> 12;
                    for i in 0..(1u64 << 30) / PAGE_SIZE as u64 {
                        let pfn = base_pfn + i;
                        if cow_put_page(pfn) {
                            let _ = sink.emit(PhysAddr(pfn << 12));
                        }
                    }
                    continue;
                }
                // Never dereference a garbage table pointer (see
                // table_entry_deref_ok).
                if !table_entry_deref_ok(pdpte, "pdpte") {
                    continue;
                }
                let pd = &mut *(pdpte.address() + phys_offset).as_mut_ptr::<PageTable>();
                for pdi in 0..512 {
                    let pde = *pd.entry(pdi);
                    if !pde.is_present() {
                        continue;
                    }
                    if pde.flags().contains(PageTableFlags::HUGE_PAGE) {
                        // Classification first (the 4K walk below has
                        // always had it; this arm used to put blindly):
                        //  - SHARED && !FILE_CACHE (SysV shm >= 2MiB:
                        //    `Mapper::map_range` huge-decomposes the
                        //    attach): frames are segment-owned,
                        //    freed by the segment at IPC_RMID +
                        //    nattch==0. Putting here freed live
                        //    segment frames under other attaches.
                        //  - MMIO / device-VMA (>= 2MiB dumb buffer):
                        //    device-owned, no PTE ref exists to drop
                        //    (see META_DEVICE_OWNED; the VMA check
                        //    covers the exit path where vmas is Some).
                        // FILE_CACHE huge (try_huge_file_install)
                        // keeps its per-page puts: each frame was
                        // retained per page at install (deferred behind
                        // the flush on the flushed walk, like the 4K arm).
                        let chunk_va = ((pml4i as u64) << 39)
                            | ((pdpti as u64) << 30)
                            | ((pdi as u64) << 21);
                        let fl = pde.flags();
                        if fl.contains(PageTableFlags::MMIO)
                            || (fl.contains(PageTableFlags::SHARED)
                                && !fl.contains(PageTableFlags::FILE_CACHE))
                            || is_device_vaddr(vmas, chunk_va)
                        {
                            continue;
                        }
                        // 2MiB huge PMD (order-9 block, one ref per
                        // page): put every page; last-ref pages are
                        // collected below and freed count=1 each, and
                        // the buddy coalesces them back to order 9.
                        // A FILE_CACHE PMD under the flushed walk is the
                        // same F4 window as the 4K arm above: its
                        // per-page put must wait for the flush, so it is
                        // queued and drained below (promotion installs
                        // only clean private read-only leaves -- no
                        // writeback; MAP_SHARED stays 4K).
                        let base_pfn = (pde.address().as_u64() & !(HUGE_SIZE - 1)) >> 12;
                        let file_cache = fl.contains(PageTableFlags::FILE_CACHE);
                        for i in 0..HUGE_PAGES {
                            let pfn = base_pfn + i;
                            if flush_before_free && file_cache {
                                defer_cache_put(as_id, pfn, false);
                            } else if cow_put_page(pfn) {
                                let _ = sink.emit(PhysAddr(pfn << 12));
                            }
                        }
                        continue;
                    }
                    // Never dereference a garbage table pointer (see
                    // table_entry_deref_ok).
                    if !table_entry_deref_ok(pde, "pde") {
                        continue;
                    }
                    let pt = &mut *(pde.address() + phys_offset).as_mut_ptr::<PageTable>();
                    for pti in 0..512 {
                        let pte = *pt.entry(pti);
                        if !pte.is_present() {
                            if pte.flags().contains(PageTableFlags::SWAP) {
                                crate::memory::swap::free_slot_by_slot(
                                    pte.address().as_u64() >> 12,
                                );
                            }
                            continue;
                        }
                        let vaddr = ((pml4i as u64) << 39)
                            | ((pdpti as u64) << 30)
                            | ((pdi as u64) << 21)
                            | ((pti as u64) << 12);
                        if is_device_vaddr(vmas, vaddr) {
                            continue;
                        }
                        if crate::vdso::is_vdso_range(vaddr) {
                            continue;
                        }
                        if pte.flags().contains(PageTableFlags::FILE_CACHE) {
                            // COW pages are private: never write them back,
                            // even if a DIRTY bit was set through some
                            // writable-window alias. Only genuinely shared
                            // dirty pages flush to the file.
                            let dirty = writeback
                                && pte.flags().contains(PageTableFlags::DIRTY)
                                && !pte.flags().contains(PageTableFlags::COW);
                            let fpfn = pte.address().as_u64() >> 12;
                            // The file write is deferred past the mm lock
                            // (AGENTS.md §16.16, DEFERRED_WRITEBACK); the
                            // put below is still the PTE's only put.
                            if flush_before_free {
                                // This walk is followed by a global flush
                                // before any frame is freed: queue the put
                                // (it keeps the DSO residency reference
                                // pinned) and drain it after the flush
                                // (audit F4, same as unmap_user_range).
                                defer_cache_put(as_id, fpfn, dirty);
                            } else if let Some(freed) = put_file_cache_page(fpfn, dirty)
                            {
                                let _ = sink.emit(freed);
                            }
                            continue;
                        }
                        let _ = free_leaf(pte, &mut sink);
                    }
                    free_table_level(pde, &mut sink, &mut tables_pending);
                }
                free_table_level(pdpte, &mut sink, &mut tables_pending);
            }
            free_table_level(pml4e, &mut sink, &mut tables_pending);
        }
    }
    let _ = sink.emit(pml4_phys);
    diag_add!(AS_TABLES_SEEN, 1); // the PML4 root
    tables_pending += 1;
    if flush_before_free && !crate::smp::flush_tlb_all_cores() {
        // Frozen target may still hold a stale entry into this batch:
        // leak it (page tables included) rather than free under it.
        // The frames stay allocated, so a late write through the
        // stale entry lands in memory nobody can be handed (H4).
        // Attributed with the same counter as the exec skips so the
        // leak is measurable, not silent: `pages` = the collected
        // batch + the FILE_CACHE puts still queued for this PML4
        // (their PTE references are stranded too).
        let stranded = sink.to_free.len() + count_deferred_cache_puts(as_id);
        as_loss_event("flush-timeout", pml4_phys.0, stranded as u64, "");
        diag_add!(AS_TABLES_HELD, tables_pending);
        crate::dprintln!(
            "[destroy] TLB flush incomplete for pml4={:#x}: leaking {} frame(s)",
            pml4_phys.0,
            sink.to_free.len()
        );
        return;
    }
    if flush_before_free {
        // The global flush completed: release the FILE_CACHE puts this
        // walk deferred (audit F4). Appended to the same batch so the
        // chunked free below still bounds the FRAME_ALLOCATOR hold.
        drain_deferred_cache_puts(as_id, &mut sink.to_free);
    }
    diag_add!(AS_TABLES_FREE, tables_pending);
    if flush_before_free {
        // Chunked batch-free: bounding each FRAME hold to 256 frees
        // keeps a preemptible holder's starvation window tiny (the
        // ffh_v38 phase=5 samples were single holds spanning this
        // whole loop for large address spaces).
        for chunk in sink.to_free.chunks(256) {
            // No-preempt across lock acquire + guard drop (the epilogue window;
            // same shape as slab.rs buddy_alloc). Without it a timer tick can
            // deschedule this holder mid-hold, and an IF=0 waiter on FRAME on
            // the same CPU can never be preempted back -> holder starvation
            // (proven tid6/tid47 cycle, artifacts/frame-pcp-rca F-A1).
            let _np = crate::memory::frame::FrameNoPreempt::new();
            let mut allocator = FRAME_ALLOCATOR.lock();
            for f in chunk {
                allocator.dealloc_pages(*f, 1);
            }
        }
    } else {
        sink.flush_stream();
    }
    AS_DESTROYED.fetch_add(1, Ordering::Relaxed);
    // Video capture buffers mapped by this dying address space: their PTEs
    // are gone and the remote flush completed, so release the registry
    // entries (the last release frees the v4l2 frames). Deliberately after
    // the flush-failure early return above: on a leaked flush the entries
    // stay, matching the H4 leak policy for stale entries.
    if let Some(vl) = vmas {
        for v in &vl.vmas {
            if let crate::memory::vma::VmaKind::Device { phys } = v.kind {
                crate::drivers::media::v4l2::release_mapping(phys);
            }
        }
    }
}

fn leaf_entry_mut(
    pml4: &mut PageTable,
    vaddr: VirtAddr,
    phys_offset: u64,
) -> Option<&mut PageTableEntry> {
    let idx = vaddr.indices();
    let pml4e = *pml4.entry(idx.pml4);
    if !pml4e.is_present() {
        return None;
    }
    let pdpt = unsafe { &mut *(pml4e.address() + phys_offset).as_mut_ptr::<PageTable>() };
    let pdpte = *pdpt.entry(idx.pdpt);
    if !pdpte.is_present() || pdpte.flags().contains(PageTableFlags::HUGE_PAGE) {
        return None;
    }
    let pd = unsafe { &mut *(pdpte.address() + phys_offset).as_mut_ptr::<PageTable>() };
    let pde = *pd.entry(idx.pd);
    if !pde.is_present() || pde.flags().contains(PageTableFlags::HUGE_PAGE) {
        return None;
    }
    let pt = unsafe { &mut *(pde.address() + phys_offset).as_mut_ptr::<PageTable>() };
    Some(pt.entry_mut(idx.pt))
}

/// Resolve the current address-space root and walk to the 4K leaf.
/// Collapses the read_cr3 + root-deref prologue repeated at every fault
/// site into one call (single point of change for the walk).
/// SAFETY/`'static`: like mapper_for below, the root derives from a raw
/// HHDM pointer, not from a Rust borrow, so it outlives this frame.
/// Callers must use it transiently, never across address-space teardown.
pub fn leaf_entry_current(vaddr: VirtAddr, phys_offset: u64) -> Option<&'static mut PageTableEntry> {
    let pml4_phys = read_cr3();
    let pml4: &'static mut PageTable =
        unsafe { &mut *(pml4_phys + phys_offset).as_mut_ptr::<PageTable>() };
    leaf_entry_mut(pml4, vaddr, phys_offset)
}

/// Diagnostic: raw 4K leaf contents for `vaddr` in the address space rooted at
/// `cr3`, as `(pte_bits, physical_address)`.
///
/// The page-fault error code cannot distinguish "not present" from "present but
/// not writable" -- bit 0 set means the latter -- and those two need completely
/// different fixes. Reading the leaf is the only way to tell them apart, so
/// this exists instead of callers re-deriving the walk inline.
pub fn probe_leaf_pte(cr3: PhysAddr, vaddr: u64) -> Option<(u64, u64)> {
    // Huge PMD: report the PMD's flags and the exact physical address
    // of `vaddr` (base + in-chunk offset), so fault dispatch, mincore
    // residency, mprotect COW probes and mremap's page copy all see a
    // present leaf. NOTE: `sys_mremap`'s MAYMOVE branch still cannot
    // *clear* a PMD via `mapper.unmap_4k` (mem.rs, outside this
    // change's globs) — see the huge section header.
    if let Some((base, flags)) = huge_pmd_cr3(cr3, vaddr) {
        return Some((flags.bits(), base.0 + (vaddr & (HUGE_SIZE - 1))));
    }
    let pml4: &'static mut PageTable =
        unsafe { &mut *(cr3 + HHDM_BASE.0).as_mut_ptr::<PageTable>() };
    let pte = leaf_entry_mut(pml4, VirtAddr(vaddr), HHDM_BASE.0)?;
    Some((pte.flags().bits(), pte.address().as_u64()))
}

/// Presence bitmask for the 64 pages of a 256 KiB block in `cr3`.
/// `base` must be 256 KiB aligned. One page-table walk replaces 64
/// independent `probe_leaf_pte` calls in the fault-around loop.
pub fn present_leaf_mask_256k(cr3: PhysAddr, base: u64) -> u64 {
    debug_assert!(base & 0x3FFFF == 0);
    if let Some((_, flags)) = huge_pmd_cr3(cr3, base) {
        return if flags.contains(PageTableFlags::PRESENT) { u64::MAX } else { 0 };
    }
    let pml4: &'static mut PageTable =
        unsafe { &mut *(cr3 + HHDM_BASE.0).as_mut_ptr::<PageTable>() };
    let idx = VirtAddr(base).indices();
    // A 256 KiB block fits inside one PMD (2 MiB), so all 64 entries
    // are contiguous in the same PT page.
    let pml4e = *pml4.entry(idx.pml4);
    if !pml4e.is_present() {
        return 0;
    }
    let pdpt = unsafe { &mut *(pml4e.address() + HHDM_BASE.0).as_mut_ptr::<PageTable>() };
    let pdpte = *pdpt.entry(idx.pdpt);
    if !pdpte.is_present() || pdpte.flags().contains(PageTableFlags::HUGE_PAGE) {
        return 0;
    }
    let pd = unsafe { &mut *(pdpte.address() + HHDM_BASE.0).as_mut_ptr::<PageTable>() };
    let pde = *pd.entry(idx.pd);
    if !pde.is_present() || pde.flags().contains(PageTableFlags::HUGE_PAGE) {
        return 0;
    }
    let pt = unsafe { &mut *(pde.address() + HHDM_BASE.0).as_mut_ptr::<PageTable>() };
    let mut mask = 0u64;
    let first = idx.pt & !63;
    for i in 0..64usize {
        if pt.entry(first + i).is_present() {
            mask |= 1u64 << i;
        }
    }
    mask
}

/// TEMP-DIAG page-table level probe for an unresolvable user fault:
/// reports which walk levels exist for `vaddr`, so "never mapped" (no
/// tables) can be told apart from "mapped then unmapped" (tables still
/// present, leaf gone). Returns (pml4e, pdpte, pde, pt_leaves_nonzero).
pub fn probe_levels(cr3: PhysAddr, vaddr: u64) -> (bool, bool, bool, u32) {
    let pml4: &'static mut PageTable =
        unsafe { &mut *(cr3 + HHDM_BASE.0).as_mut_ptr::<PageTable>() };
    let idx = VirtAddr(vaddr).indices();
    let pml4e = *pml4.entry(idx.pml4);
    if !pml4e.is_present() {
        return (false, false, false, 0);
    }
    let pdpt = unsafe { &mut *(pml4e.address() + HHDM_BASE.0).as_mut_ptr::<PageTable>() };
    let pdpte = *pdpt.entry(idx.pdpt);
    if !pdpte.is_present() || pdpte.flags().contains(PageTableFlags::HUGE_PAGE) {
        return (true, false, false, 0);
    }
    let pd = unsafe { &mut *(pdpte.address() + HHDM_BASE.0).as_mut_ptr::<PageTable>() };
    let pde = *pd.entry(idx.pd);
    if !pde.is_present() || pde.flags().contains(PageTableFlags::HUGE_PAGE) {
        return (true, true, false, 0);
    }
    let pt = unsafe { &mut *(pde.address() + HHDM_BASE.0).as_mut_ptr::<PageTable>() };
    let nz = (0..512).filter(|&i| pt.entry(i).is_present()).count() as u32;
    (true, true, true, nz)
}

/// Same for an explicit CR3 via the HHDM direct map (like mapper_for).
/// Used where the root was already read for something else, or the caller
/// holds a foreign address space. Same transient-use contract as above.
fn leaf_entry_cr3(cr3: PhysAddr, vaddr: VirtAddr) -> Option<&'static mut PageTableEntry> {
    let pml4: &'static mut PageTable =
        unsafe { &mut *(cr3 + HHDM_BASE.0).as_mut_ptr::<PageTable>() };
    leaf_entry_mut(pml4, vaddr, HHDM_BASE.0)
}

/// Current process's mm-lock Arc for fault paths. Lock-free w.r.t.
/// `process.lock()`: a fault taken inside a syscall frame holding
/// `process.lock()` on this CPU (e.g. `with_current_process`) must
/// not re-enter it — see `tasks::fault_mm_lock`.
pub(crate) fn fault_mm_lock_arc() -> Option<alloc::sync::Arc<crate::tasks::MmLock>> {
    crate::tasks::fault_mm_lock()
}

/// Diagnostic for the `smp.rs` shootdown-timeout dump: true iff any
/// per-table ptl slot is held. Hash collisions between distinct
/// tables can only produce false positives, which is acceptable in a
/// timeout dump (never a correctness gate) -- install serialization
/// itself is the per-table ptl array below.
pub(crate) fn any_ptl_locked() -> bool {
    PT_INSTALL_LOCKS.iter().any(|l| l.is_locked())
}

// ---- Per-PTE-page locks (ptl), replacing the former global PT lock ----
//
// Linux keeps a spinlock per page-table page (in `struct page`); we use
// a hashed array instead of growing `PageMeta`: 256 irqsave
// `SpinLock<()>` slots keyed by the phys frame of the table page that
// CONTAINS the entry being written, `slot = (table_phys >> 12) & 255`.
// Hash collisions between distinct tables only cost contention;
// correctness is self-evident because every writer that plain-stores
// an entry takes the slot for that entry's containing page (and
// CAS-only demand installers uphold the same sentinel invariant
// lock-free by classifying on every retry, never overwriting a COW
// sentinel). Cross-page concurrency is safe for the same reason it
// was under the global lock: two installers touching different pages
// never share a leaf word, and the sentinel protocol's exclusion is
// only ever needed between writers of the SAME leaf/table.
//
// Walk-then-lock soundness (`ptl_lock_leaf_entry`): the unlock-led
// walk only computes the lock KEY (leaf PT phys). Tables are stable
// under mm READ (teardown/remap take mm WRITE) except for the two
// mm-read writers that can replace/orphan a PT: huge promotion
// (orphans the PT under ptl(PD)+ptl(PT)) and huge split (publishes a
// fresh, fully-filled PT under ptl(PD)). The leaf path therefore
// locks the key slot, RE-WALKS, and uses the entry only if the
// re-walked PT phys still equals the locked key; on mismatch it drops
// and retries (bounded). A writer holding the PT slot thus either
// excludes the promotion (which needs the same slot) or observes the
// post-promotion huge PMD / post-split PT on the re-walk -- it can
// never act on a stale entry into an orphaned PT.
//
// Table CREATION (`ptl_lock_ancestors`, leaf-absent `map_4k`
// fallbacks): a missing intermediate entry is created by plain store
// into its PARENT entry, so the lock key must cover the creation
// point and every existing ancestor. The chain is every existing
// table on the path (root cr3 always, then PDPT/PD/PT as present);
// the deepest existing table is exactly the parent of the first
// missing entry (cr3 itself when PDPT is missing). Holding the root
// slot serializes all creators for one mm (their `map_4k` re-walks
// `ensure_table` under the locks and classifies the resident leaf),
// and holding the PT slot when the PT already exists excludes COW
// plain stores to its leaves. A PT created inside `map_4k` is
// published empty-then-filled, as before; a COW break cannot be
// dispatched into that window (dispatch routes only !present+COW
// sentinels and present write faults to `cow_write_fault`), and the
// fallbacks re-check for a sentinel under the ptls before `map_4k`.
//
// Multi-table sections (huge promotion PD+PT, leaf-absent ancestor
// chains) lock in ascending SLOT order with same-slot dedup, giving a
// total order over the array: two sections can never deadlock via
// hash collisions across levels (level order alone would not, since
// colliding slots collapse distinct levels onto one mutex).
// Lock order: mm_lock -> ptl(s) -> FRAME_ALLOCATOR, preserved at
// every site; no site holds FRAME_ALLOCATOR while taking a ptl
// (frame allocs are outside, or FRAME is taken inside a ptl section
// exactly as it was inside the global lock). `mark_cow` deliberately
// takes no ptl (its race degrades to a benign extra COW copy; its
// loader caller holds FRAME_ALLOCATOR, which would invert ptl ->
// FRAME).
const PTL_SLOTS: usize = 256;
static PT_INSTALL_LOCKS: [SpinLock<()>; PTL_SLOTS] = [const { SpinLock::new(()) }; PTL_SLOTS];

fn ptl_slot_index(table_phys: u64) -> usize {
    ((table_phys >> 12) as usize) & (PTL_SLOTS - 1)
}

fn ptl_lock_table(table_phys: u64) -> SpinLockGuard<'static, ()> {
    PT_INSTALL_LOCKS[ptl_slot_index(table_phys)].lock()
}

/// Held ptl guards for a multi-table section (slot-ordered, deduped).
struct PtlChain {
    _guards: [Option<SpinLockGuard<'static, ()>>; 4],
}

fn ptl_lock_tables(tables: &[u64]) -> PtlChain {
    let mut slots = [usize::MAX; 4];
    let mut n = 0usize;
    for &t in tables {
        if n >= slots.len() {
            break;
        }
        let sl = ptl_slot_index(t);
        if !slots[..n].contains(&sl) {
            slots[n] = sl;
            n += 1;
        }
    }
    // Insertion sort ascending: the global acquisition order.
    for i in 1..n {
        let mut j = i;
        while j > 0 && slots[j - 1] > slots[j] {
            slots.swap(j - 1, j);
            j -= 1;
        }
    }
    let mut guards: [Option<SpinLockGuard<'static, ()>>; 4] = [None, None, None, None];
    for i in 0..n {
        guards[i] = Some(PT_INSTALL_LOCKS[slots[i]].lock());
    }
    PtlChain { _guards: guards }
}

/// `[cr3, pdpt, pd, pt]` phys frames along `vaddr`'s walk in the
/// address space rooted at `cr3`: an entry is `Some` iff the entry
/// ABOVE it is present and non-huge (so `out[3]` is the leaf PT page,
/// `out[2]` the PD page containing the PMD entry). Read-only walk;
/// callers use it to compute ptl keys before locking.
fn pt_chain_phys(cr3: PhysAddr, vaddr: u64, phys_offset: u64) -> [Option<PhysAddr>; 4] {
    let mut out: [Option<PhysAddr>; 4] = [Some(cr3), None, None, None];
    let idx = VirtAddr(vaddr).indices();
    let pml4: &PageTable = unsafe { &*(cr3 + phys_offset).as_ptr::<PageTable>() };
    let pml4e = *pml4.entry(idx.pml4);
    if !pml4e.is_present() {
        return out;
    }
    out[1] = Some(pml4e.address());
    let pdpt: &PageTable = unsafe { &*(pml4e.address() + phys_offset).as_ptr::<PageTable>() };
    let pdpte = *pdpt.entry(idx.pdpt);
    if !pdpte.is_present() || pdpte.flags().contains(PageTableFlags::HUGE_PAGE) {
        return out;
    }
    out[2] = Some(pdpte.address());
    let pd: &PageTable = unsafe { &*(pdpte.address() + phys_offset).as_ptr::<PageTable>() };
    let pde = *pd.entry(idx.pd);
    if !pde.is_present() || pde.flags().contains(PageTableFlags::HUGE_PAGE) {
        return out;
    }
    out[3] = Some(pde.address());
    out
}

fn pd_table_phys(cr3: PhysAddr, vaddr: u64, phys_offset: u64) -> Option<PhysAddr> {
    pt_chain_phys(cr3, vaddr, phys_offset)[2]
}

/// Lock every existing ancestor table of `vaddr` (root-down creation
/// serialization for the leaf-absent `map_4k` fallbacks; see header).
/// Re-walks after locking and retries (bounded) until the chain is
/// stable under the held slots: a table created between the first
/// walk and lock acquisition (only possible via a creator holding
/// the root slot, or split holding the PD slot -- both slots are in
/// every chain that could race us) must be added to the locked set
/// before `map_4k`, so a COW breaker on a just-created PT's leaves
/// is excluded by the PT slot we now hold.
fn ptl_chain_lock_list(chain: [Option<PhysAddr>; 4]) -> PtlChain {
    let mut tables = [0u64; 4];
    let mut n = 0usize;
    for t in chain.iter() {
        if let Some(p) = t {
            tables[n] = p.0;
            n += 1;
        }
    }
    ptl_lock_tables(&tables[..n])
}

fn ptl_lock_ancestors(cr3: PhysAddr, vaddr: u64, phys_offset: u64) -> PtlChain {
    for _ in 0..8 {
        let chain = pt_chain_phys(cr3, vaddr, phys_offset);
        let guards = ptl_chain_lock_list(chain);
        if pt_chain_phys(cr3, vaddr, phys_offset) == chain {
            return guards;
        }
        drop(guards);
    }
    ptl_chain_lock_list(pt_chain_phys(cr3, vaddr, phys_offset))
}

/// Walk -> lock ptl(leaf PT) -> re-walk -> verify the PT phys is still
/// the locked key, returning the guard with the fresh leaf entry.
/// `None` when the leaf/intermediate is missing (incl. huge PMD) or
/// the table kept changing under the walk (bounded retries).
pub(crate) fn ptl_lock_leaf_entry(
    cr3: PhysAddr,
    vaddr: u64,
    phys_offset: u64,
) -> Option<(SpinLockGuard<'static, ()>, &'static mut PageTableEntry)> {
    for _ in 0..8 {
        let pt_phys = pt_chain_phys(cr3, vaddr, phys_offset)[3]?;
        let guard = ptl_lock_table(pt_phys.0);
        let pml4: &'static mut PageTable =
            unsafe { &mut *(cr3 + phys_offset).as_mut_ptr::<PageTable>() };
        let entry = leaf_entry_mut(pml4, VirtAddr(vaddr), phys_offset)?;
        if pt_chain_phys(cr3, vaddr, phys_offset)[3] == Some(pt_phys) {
            return Some((guard, entry));
        }
    }
    None
}

// ---- 2 MiB huge pages for aligned anonymous demand (first cut) ----
//
// Subset (simplicity criterion — deliberately narrow, fallback-heavy):
// * Install only from `demand_paging_fault_with_source`'s anon path
//   (fill.is_none()), only for a write fault exactly at a 2 MiB-aligned
//   VA whose full chunk lies in ONE VMA passing
//   `Vma::huge_chunk_eligible` (private Anonymous, non-growdown,
//   PROT_READ|PROT_WRITE; never file/cache/device/shared/shm/stack/heap).
// * Backing is one order-9 block (512 pages, 2 MiB-aligned phys)
//   zeroed wholesale, routed through the per-CPU PCP huge cache
//   (`frame::pcp_alloc_huge`/`pcp_free_huge`): a PCP hit/refill pop
//   returns the block with state=ALLOC/refcount=1 per page exactly
//   like the buddy `alloc_pages` path did (refill marks refcount=0/
//   in_pcp=1 while cached; the pop stores refcount=1 before clearing
//   in_pcp), which is exactly the per-page PMD-entry accounting the
//   rest of the kernel expects (one ref per 4K frame; split needs no
//   refcount transfer). `pcp_free_huge` accepts refcount 0 or 1 (the
//   sole-owner ref every must-drop path below still holds, since a
//   declined/loser block was never installed) and panics on >1,
//   mirroring the buddy dealloc guards. Installed-huge teardown is
//   deliberately NOT rerouted: split/destroy/unmap put pages
//   individually (`cow_put_page`, freeing count=1 each under a held
//   FRAME_ALLOCATOR guard in `destroy_address_space_with_vmas`), and
//   the buddy coalesces them back to order 9 - PCP-pop'd pages have
//   in_pcp=0, so the buddy trait path stays correct there; routing
//   those per-page frees through `pcp_free_huge` would need the
//   FRAME guard dropped first and a whole-block refcount audit the
//   per-page put shape does not offer. Lock order: mm READ (caller)
//   -> ptl(s) -> PCP -> FRAME_ALLOCATOR (PCP sits between ptl and
//   FRAME per frame.rs; no PCP->ptl/mm path exists, and PCP entry
//   points must never be called with FRAME_ALLOCATOR held).
// * PMD slot empty -> CAS install, demand-CAS classification (present
//   HUGE = already installed, loser frees its block; present PT =
//   decline to 4K; not-present+COW sentinel = never overwrite).
//   PMD slot holds a PT (the common case: `sys_mmap` pre-maps demand
//   leaves via `map_demand_range`) -> PROMOTE only if all 512 leaves are
//   still pure demand placeholders: sentinelize each leaf with a demand
//   CAS (placeholder word -> COW-sentinel word carrying the global zero
//   frame address, demand bit cleared) under ptl(PT) (ptl(PD) also
//   held for the PMD CAS), then CAS the PMD to the huge entry. Any present/foreign leaf aborts
//   and rolls the sentinels back to their exact placeholder words
//   (deterministic inverse; no lost writes are possible: the PMD is
//   untouched until every leaf is sentinelized, sentinel writers spin
//   on the demand-CAS loop and retry onto the huge entry, and the only
//   plain-store writer, `cow_write_fault`, needs the leaf ptl we hold).
//   The orphaned PT page is leaked on promotion (4 KiB per chunk):
//   lock-free CAS spinners may still hold pointers into it, and there
//   is no grace-period reclamation — freeing it would be a UAF.
// * Split (below) is hooked at every partial-op site owned by this
//   file: `unmap_user_range` pre-splits overlapping chunks, fork splits
//   the parent PMD in place before the per-page COW copy, COW entry
//   splits before the 4K walk, and teardown frees huge PMDs per-page.
//   KNOWN EXCLUSION: `sys_mprotect`'s PTE loop lives in
//   `arch/x86_64/syscalls/mem.rs` (outside this change's globs);
//   `mapper.update_prot_4k` silently skips huge PMDs, so a protection
//   downgrade over a huge chunk is not applied to the PMD (VMA prot
//   still updates — stages that re-check VMA prot stay safe, raw
//   stores through the stale RW PMD are not). `split_huge_at` is
//   exported for that loop and it splits first (`mem.rs` mprotect
//   and mremap MAYMOVE both do, under mm-write), so those two paths
//   are covered in practice.
// * Gate + table-consistency guard (`THP_ENABLED`,
//   `huge_tables_consistent` below): promotion additionally requires
//   the eligibility snapshot's `Mm` to still be the process's live
//   `Mm` and `Process.cr3` to still equal the live CR3. This closes
//   the execve morph window: `sys_execve_path` swaps `Process.mm`
//   for a fresh table and flips `Process.cr3`/hardware CR3 to the
//   half-built new image BEFORE `load_elf`, but the faulting
//   thread's `Mm` mirror (and fault stash) are only refreshed after
//   the load completes — without the guard, a fault taken mid-load
//   snapshots eligibility from the OLD image's VMAs while
//   `try_huge_anon_install` walks the NEW tables (the Firefox exec
//   PF root cause). Any doubt declines to the 4K path.
// * Shared-layer defense in depth: `Mapper::ensure_table`
//   (`crates/shared/src/memory/mapper.rs`) refuses present-HUGE
//   intermediate entries with `Err(AlreadyMapped)`, so no 4K walker
//   (demand fallbacks here, loader, io_uring, SysV shm, device
//   mappings) can dereference a huge data block as a page table.
//   Callers either split first or classify the `Err` and fail/retry
//   cleanly (audited per caller; see the audit note on
//   `THP_ENABLED` below).
// * Read faults never install huge (zero-page path unchanged, 4K); a
//   read-first-touch of a chunk therefore disables promotion for it
//   (a present zero/COW leaf aborts sentinelization) — accepted subset.
// * ROOT-CAUSE NOTE (FF exec PF on the merged tree, ffh_all): firefox-bin
//   exec died instantly with a kernel PF on a static (SOCK_WQS) under a
//   garbage dispatch frame (rip=user-stack-top, cs/rsp=heap object) after
//   a preceding rip=0 GP. Two code-confirmed hazards fit: (i) the exec
//   load window — HW CR3 and process.cr3 are the NEW pml4 while the
//   fault path still resolves eligibility through the Thread.mm mirror
//   (OLD Mm) until the exec tail refreshes it (`huge_tables_consistent`
//   below now declines promotion on any such mismatch); (ii) huge-blind
//   mapper walks (`ensure_pt`): any map_4k/map_demand_4k over a huge PMD
//   writes PTEs into block frame 0 — if that frame has been freed and
//   reused as a heap kernel stack/Thread, the write lands in a live
//   dispatch frame, matching the PF-DIAG signature exactly. The
//   fault-path sites were re-checked under the PT lock (918255f);
//   `map_demand_range` now splits-or-skips above. The map_range caller
//   audit (docs/thp-maprange-audit.md, §16.14) classified every caller,
//   and its three semantic must-fixes (shmat fixed-address replace,
//   io_uring MAP_FIXED ring replace, fb-info Err propagation) are
//   applied, so THP_ENABLED is now TRUE (gate below).
//   `ensure_table`'s HUGE refusal keeps any missed walk fail-clean
//   instead of corrupting a block frame; the flip still needs a clean
//   Firefox-exec verdict on the merged tree before it can be trusted.
//   The orphaned-PT leak per promotion is retained: lock-free demand-CAS
//   walkers hold leaf pointers into it with no grace-period
//   reclamation, so freeing it cannot be proven safe.
//
// * File-backed sibling (v1, this change): `try_huge_file_install`
//   below extends the same sentinelize-then-CAS discipline to private
//   File/MappedFile chunks whose 512 DSO-cache frames are resident,
//   clean, unshared and physically contiguous (see its doc for the
//   eligibility gates, refcount transfer, and the split/teardown
//   safety argument for a FILE_CACHE PMD). MAP_SHARED stays 4K.

/// Master gate for 2MiB huge-anon promotion. TRUE: the §16.14 caller
/// audit (docs/thp-maprange-audit.md) is complete and its three
/// semantic must-fixes landed (shmat fixed-address replace, io_uring
/// MAP_FIXED ring replace, fb-info error propagation). The exec-window
/// hazard behind the FF exec PF is closed independently by
/// `huge_tables_consistent` (see the ROOT-CAUSE NOTE above). This flip
/// still needs a clean Firefox-exec verdict on the merged tree before
/// it can be trusted (AGENTS §16.14 audit outcome). File-backed
/// promotion (`try_huge_file_install`, reached from filemmap faults)
/// checks this same constant first -- one gate for both flavours.
// Held false until the huge-blind mapper audit's semantic must-fixes are
// gated AND a clean FF exec verdict exists (docs/thp-maprange-audit.md;
// AGENTS §16.14). Re-flipped to false 2026-12-23 by the coordinator: the
// committed `true` contradicted the audit's own precondition.
const THP_ENABLED: bool = false;

const HUGE_SIZE: u64 = crate::memory::vma::HUGE_PAGE_SIZE;
const HUGE_PAGES: u64 = HUGE_SIZE / PAGE_SIZE;


/// Copy of the PMD entry covering `vaddr` in `cr3` (None when an
/// intermediate entry is missing or a 1G PDPT huge entry is in the way).
fn pmd_entry_copy(cr3: PhysAddr, vaddr: u64) -> Option<PageTableEntry> {
    let pml4: &PageTable = unsafe { &*(cr3 + HHDM_BASE.0).as_ptr::<PageTable>() };
    let idx = VirtAddr(vaddr).indices();
    let pml4e = *pml4.entry(idx.pml4);
    if !pml4e.is_present() {
        return None;
    }
    let pdpt: &PageTable =
        unsafe { &*(pml4e.address() + HHDM_BASE.0).as_ptr::<PageTable>() };
    let pdpte = *pdpt.entry(idx.pdpt);
    if !pdpte.is_present() || pdpte.flags().contains(PageTableFlags::HUGE_PAGE) {
        return None;
    }
    let pd: &PageTable =
        unsafe { &*(pdpte.address() + HHDM_BASE.0).as_ptr::<PageTable>() };
    Some(*pd.entry(idx.pd))
}

/// Mutable PMD entry for `vaddr` in `cr3` (`'static` like
/// `leaf_entry_cr3`: derived from a raw HHDM walk, transient use only).
fn pmd_entry_cr3(cr3: PhysAddr, vaddr: VirtAddr) -> Option<&'static mut PageTableEntry> {
    let pml4: &'static mut PageTable =
        unsafe { &mut *(cr3 + HHDM_BASE.0).as_mut_ptr::<PageTable>() };
    let idx = vaddr.indices();
    let pml4e = *pml4.entry(idx.pml4);
    if !pml4e.is_present() {
        return None;
    }
    let pdpt = unsafe { &mut *(pml4e.address() + HHDM_BASE.0).as_mut_ptr::<PageTable>() };
    let pdpte = *pdpt.entry(idx.pdpt);
    if !pdpte.is_present() || pdpte.flags().contains(PageTableFlags::HUGE_PAGE) {
        return None;
    }
    let pd = unsafe { &mut *(pdpte.address() + HHDM_BASE.0).as_mut_ptr::<PageTable>() };
    Some(pd.entry_mut(idx.pd))
}

/// `(2MiB-aligned phys base, flags)` when `addr` is covered by a present
/// 2 MiB PMD huge entry in `cr3`. Read-only probe shared by the
/// huge-aware leaf queries below.
fn huge_pmd_cr3(cr3: PhysAddr, addr: u64) -> Option<(PhysAddr, PageTableFlags)> {
    let e = pmd_entry_copy(cr3, addr)?;
    if e.is_present() && e.flags().contains(PageTableFlags::HUGE_PAGE) {
        Some((
            PhysAddr(e.address().as_u64() & !(HUGE_SIZE - 1)),
            e.flags(),
        ))
    } else {
        None
    }
}

/// Interrupt-on spin slice for sentinel waits (demand-CAS shape): a
/// waiter that spins at IF=0 would mask the shootdown IPI a sibling
/// COW breaker is waiting on, so slices run with interrupts on.
fn sentinel_spin_slice() {
    let saved_flags = crate::arch::x86_64::cpu::read_flags();
    crate::arch::x86_64::cpu::sti();
    for _ in 0..64 {
        core::hint::spin_loop();
    }
    if saved_flags & 0x200 != 0 {
        crate::arch::x86_64::cpu::sti();
    } else {
        crate::arch::x86_64::cpu::cli();
    }
}

/// Split one huge PMD entry into a fresh PT of 512 PTEs over the same
/// contiguous frames. Refcounts need no transfer: the order-9 block was
/// marked refcount=1 per page at allocation, so each new PTE simply
/// inherits its own page's existing reference. Caller must serialize
/// the PMD (mm-write held, or ptl(PD page) held); on alloc
/// failure the entry is untouched and false is returned.
fn split_pmd_huge_entry(
    pde: &mut PageTableEntry,
    phys_offset: u64,
    allocator: &mut impl FrameAllocator,
) -> bool {
    if !pde.is_present() || !pde.flags().contains(PageTableFlags::HUGE_PAGE) {
        return false;
    }
    let base = pde.address().as_u64() & !(HUGE_SIZE - 1);
    let pt_phys = match allocator.alloc_pages(1, PAGE_SIZE) {
        Ok(f) => f,
        Err(_) => return false,
    };
    diag_add!(AS_TABLES_ALLOC, 1);
    // Buddy frames are recycled, not zeroed: clear before publishing.
    // (Every slot is rewritten below regardless; the clear also keeps
    // any set_address/set_flags residue impossible.)
    unsafe {
        write_bytes((pt_phys + phys_offset).as_mut_ptr::<u8>(), 0, PAGE_SIZE as usize);
    }
    let pt = unsafe { &mut *(pt_phys + phys_offset).as_mut_ptr::<PageTable>() };
    let flags = pde.flags() & !PageTableFlags::HUGE_PAGE;
    for i in 0..512 {
        let e = pt.entry_mut(i);
        e.clear();
        e.set_address(PhysAddr(base + (i as u64) * PAGE_SIZE));
        e.set_flags(flags);
    }
    // Publish the PT pointer in ONE 8-byte store. The former
    // set_address / clear_flags(HUGE) / set_flags sequence left a window in
    // which the PMD read as PRESENT|HUGE with the *PT's* physical address as
    // its 2MiB base: the ptl excludes other software writers but not the
    // hardware walker of a sibling thread running this mm, which could latch
    // that bogus 2MiB translation (arbitrary memory mapped user-RW) and keep
    // it until its next flush. Page-table slots are 8-byte aligned and x86
    // stores are atomic, so the slot update below is indivisible; the final
    // word is exactly the old end state (old flags minus HUGE, plus
    // PRESENT|WRITABLE|USER, address = pt_phys).
    //
    // SAFETY: `pde` is a PMD slot reached through the HHDM walk (page-aligned
    // table, 8-byte slot) and PageTableEntry is repr(transparent) over u64, so
    // the AtomicU64 view is layout-identical. Concurrent software writers are
    // excluded by the ptl (or by the mm-write / exclusive-CR3 contract at the
    // fork and map_demand_range call sites); lock-free readers do atomic loads
    // or hardware walks only, and a walker observes either the old huge entry
    // or the new PT entry, both valid.
    let slot: &AtomicU64 = unsafe { &*(core::ptr::addr_of_mut!(*pde) as *const AtomicU64) };
    let old = slot.load(Ordering::Acquire);
    let mut new = old;
    new &= !(PageTableEntry::ADDRESS_MASK | PageTableEntry::RESERVED_BITS);
    new |= pt_phys.0 & PageTableEntry::ADDRESS_MASK;
    new &= !(PageTableFlags::HUGE_PAGE.bits() & PageTableEntry::VALID_HARDWARE_BITS);
    new &= !PageTableEntry::RESERVED_BITS;
    new |= (PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::USER).bits()
        & PageTableEntry::VALID_HARDWARE_BITS;
    slot.store(new, Ordering::Release);
    true
}

/// Split the 2 MiB huge PMD covering `vaddr` in `cr3` (if any) into 512
/// 4K PTEs. Same translation before/after, so no shootdown is needed
/// for the split itself; callers that then clear/modify PTEs flush per
/// their existing contracts. Caller must hold the mm lock (read for
/// fault paths, write for unmap/fork paths) so teardown cannot race
/// the walk; ptl(PD page) is taken internally for the publish. Returns true iff a huge entry was split.
pub fn split_huge_at(cr3: PhysAddr, vaddr: u64, phys_offset: u64) -> bool {
    match pmd_entry_copy(cr3, vaddr) {
        Some(e) if e.is_present() && e.flags().contains(PageTableFlags::HUGE_PAGE) => {}
        _ => return false,
    }
    let Some(pd_phys) = pd_table_phys(cr3, vaddr, phys_offset) else {
        return false;
    };
    let _pt = ptl_lock_table(pd_phys.0);
    let Some(pmd) = pmd_entry_cr3(cr3, VirtAddr(vaddr)) else {
        return false;
    };
    let mut alloc = FRAME_ALLOCATOR.lock();
    let ok = split_pmd_huge_entry(pmd, phys_offset, &mut *alloc);
    if ok {
        invlpg(vaddr);
    }
    ok
}

/// Split every huge PMD overlapping `[start, end)` in `cr3`.
/// Returns false iff a huge PMD remains afterwards (PT-frame OOM);
/// callers that cannot tolerate a surviving PMD (mprotect downgrade,
/// mremap MAYMOVE) must fail the syscall instead of proceeding
/// huge-blind. Caller holds the mm lock (read or write).
pub fn split_huge_range(cr3: PhysAddr, start: u64, end: u64, phys_offset: u64) -> bool {
    if start >= end {
        return true;
    }
    let mut chunk = start & !(HUGE_SIZE - 1);
    while chunk < end {
        split_huge_at(cr3, chunk, phys_offset);
        if huge_pmd_cr3(cr3, chunk).is_some() {
            return false;
        }
        match chunk.checked_add(HUGE_SIZE) {
            Some(n) => chunk = n,
            None => break,
        }
    }
    true
}

/// Sentinel word for one demand-placeholder leaf: COW sentinel (the
/// word every installer classifies as "breaker mid-install, never
/// overwrite") carrying the global zero frame's address so even a
/// stray COW copy-out would copy zeros, demand bit cleared.
fn huge_sentinel_word(obs: u64, zero_addr: u64) -> u64 {
    (obs & !(PageTableEntry::ADDRESS_MASK | PageTableFlags::DEMAND_PAGING.bits()))
        | (zero_addr & PageTableEntry::ADDRESS_MASK)
        | PageTableFlags::COW.bits()
}

fn is_pure_demand_leaf(obs: u64) -> bool {
    obs & PageTableFlags::PRESENT.bits() == 0
        && obs & PageTableFlags::DEMAND_PAGING.bits() != 0
        && obs & PageTableEntry::ADDRESS_MASK == 0
        && obs & PageTableFlags::COW.bits() == 0
}

fn is_demand_sentinel(obs: u64, zero_addr: u64) -> bool {
    obs & PageTableFlags::PRESENT.bits() == 0
        && obs & PageTableFlags::COW.bits() != 0
        && obs & PageTableFlags::DEMAND_PAGING.bits() == 0
        && obs & PageTableEntry::ADDRESS_MASK == (zero_addr & PageTableEntry::ADDRESS_MASK)
}

/// CAS every leaf of `pt` from pure demand placeholder to the
/// promotion sentinel. False on the first present/foreign leaf (a
/// sibling already faulted that page in) or CAS-budget exhaustion;
/// caller rolls back via `rollback_demand_pt`.
fn sentinelize_demand_pt(pt: &mut PageTable, zero_addr: u64) -> bool {
    for i in 0..512 {
        let entry = pt.entry_mut(i);
        // SAFETY: leaf slot via HHDM walk, repr(transparent) u64; caller
        // holds mm lock + ptl(PT page), so the slot outlives
        // the loop and plain stores elsewhere (COW breaker) are excluded.
        let slot: &AtomicU64 =
            unsafe { &*(core::ptr::addr_of_mut!(*entry) as *const AtomicU64) };
        let mut ok = false;
        for _ in 0..64 {
            let obs = slot.load(Ordering::Acquire);
            if is_demand_sentinel(obs, zero_addr) {
                ok = true;
                break;
            }
            if !is_pure_demand_leaf(obs) {
                return false;
            }
            if slot
                .compare_exchange(
                    obs,
                    huge_sentinel_word(obs, zero_addr),
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                ok = true;
                break;
            }
            core::hint::spin_loop();
        }
        if !ok {
            return false;
        }
    }
    true
}

/// Undo `sentinelize_demand_pt`: sentinel word -> exact original
/// placeholder word (sentinelization preserved every non-address,
/// non-demand flag bit, so this inverse is lossless).
fn rollback_demand_pt(pt: &mut PageTable, zero_addr: u64) {
    for i in 0..512 {
        let entry = pt.entry_mut(i);
        // SAFETY: as in `sentinelize_demand_pt`.
        let slot: &AtomicU64 =
            unsafe { &*(core::ptr::addr_of_mut!(*entry) as *const AtomicU64) };
        for _ in 0..64 {
            let obs = slot.load(Ordering::Acquire);
            if !is_demand_sentinel(obs, zero_addr) {
                break;
            }
            let want = (obs
                & !(PageTableEntry::ADDRESS_MASK | PageTableFlags::COW.bits()))
                | PageTableFlags::DEMAND_PAGING.bits();
            if slot
                .compare_exchange(obs, want, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                break;
            }
            core::hint::spin_loop();
        }
    }
}

enum HugeOutcome {
    /// Huge entry installed (or already present): fault handled.
    Handled,
    /// Caller must fall through to the existing 4K demand path.
    Decline,
}

/// True iff the fault snapshot's `Mm` and the walk's page tables
/// still belong to the same, stable address space. Promotion must
/// decline whenever they diverge — the execve morph window is the
/// concrete case: `sys_execve_path` installs a fresh `Process.mm`
/// (proc.rs VMA reset) and `load_image` flips both `Process.cr3`
/// and hardware CR3 to the half-built new PML4 before `load_elf`,
/// while the executing thread's `Mm` mirror / fault stash still
/// name the OLD `Mm` until the exec tail refreshes them after a
/// successful load. A fault taken mid-load would otherwise prove
/// eligibility against the old image's VMAs and install a huge PMD
/// into the new image's tables at a VA the new image may map as
/// file/segment/stack pages.
///
/// Lock discipline (fault path, AGENTS.md sections 1/16.12):
/// `fault_capture_proc` resolves the process lock-free (the same
/// capture the PF handler itself uses). The process is then
/// `try_lock`ed — never a blocking lock, because this fault may be
/// nested inside a syscall frame on this CPU that already holds
/// `process.lock()` (e.g. `with_current_process` in the loader's
/// VMA inserts); contention therefore DECLINES promotion instead
/// of deadlocking, and the 4K fallback (which needs no process
/// lock) still runs. The guard is taken under the caller's mm-read
/// (order mm -> process, established), scoped to the two field
/// reads, and dropped before any FRAME/PT lock is taken in
/// `try_huge_anon_install`. `try_lock` failure, a missing process,
/// a CR3 mismatch, or a non-identical `Mm` Arc all decline: the
/// guard only ever narrows promotion, never widens it. The boot
/// path needs no special case: `register_exec_thread` mirrors the
/// new `Process.mm` into the thread at construction, so mid-load
/// faults there snapshot the NEW image's VMAs — the same tables
/// the walk sees — and present segment leaves abort sentinelizing
/// while gap/data promotions land on truthful anon-RW VMAs.
fn huge_tables_consistent(mm: &Arc<crate::memory::vma::Mm>) -> bool {
    let Some(proc) = crate::tasks::fault_capture_proc() else {
        return false;
    };
    let consistent = {
        let Some(p) = proc.try_lock() else {
            return false;
        };
        p.cr3 == read_cr3() && Arc::ptr_eq(mm, &p.mm)
    };
    consistent
}

/// Try to satisfy the aligned anon write fault at `cr2` with one 2 MiB
/// huge PMD entry. Caller has already proven VMA eligibility
/// (`Vma::huge_chunk_eligible`) and holds mm READ (via
/// `demand_paging_fault_ext`), excluding teardown/remap; concurrent
/// installers are classified per the header comment. On ANY doubt
/// (alloc failure, PT leaves already faulted in, races) returns
/// `Decline` and the caller runs the unchanged 4K path.
fn try_huge_anon_install(cr2: u64, phys_offset: u64) -> HugeOutcome {
    if !THP_ENABLED {
        return HugeOutcome::Decline;
    }
    let chunk = cr2;
    let cr3 = read_cr3();
    let peek = pmd_entry_copy(cr3, chunk);
    let peek_present = match peek {
        None => return HugeOutcome::Decline,
        Some(e) if e.is_present() && e.flags().contains(PageTableFlags::HUGE_PAGE) => {
            return HugeOutcome::Handled;
        }
        Some(e) => e.is_present(),
    };
    // Order-9 PCP huge block, zeroed before any lock is taken (PCP
    // only; FRAME_ALLOCATOR must not be held here, and none is: the
    // caller's mm READ is the outer lock and PCP refills go
    // PCP -> FRAME). Second-best case is an immediate free on the
    // Decline paths below. `pcp_alloc_huge` returns refcount=1 per
    // page like the buddy path it replaces (see header).
    let block = match crate::memory::frame::pcp_alloc_huge() {
        Ok(f) => f,
        Err(_) => return HugeOutcome::Decline,
    };
    if block.0 & (HUGE_SIZE - 1) != 0 {
        // Order-9 blocks are naturally 2 MiB-aligned (take_block
        // order 9; PCP-resident blocks came from the same); never
        // publish a misaligned base (PMD huge masking would alias
        // frames). Belt-and-braces guard: `pcp_free_huge` itself
        // falls back to the buddy dealloc for a misaligned base.
        crate::memory::frame::pcp_free_huge(block);
        return HugeOutcome::Decline;
    }
    unsafe {
        write_bytes(
            (block + phys_offset).as_mut_ptr::<u8>(),
            0,
            HUGE_SIZE as usize,
        );
    }
    // Every Decline/loser path below frees the never-installed block
    // (still holding its sole owner ref, refcount=1/page) back to the
    // PCP huge list. Callers hold at most mm READ + ptl(s) at these
    // sites - never FRAME_ALLOCATOR (see the zero-frame fetch, which
    // drops its FRAME guard before freeing) - so the order stays
    // mm -> ptl(s) -> PCP -> FRAME_ALLOCATOR throughout.
    let free_block = |b: PhysAddr| {
        crate::memory::frame::pcp_free_huge(b);
    };
    if peek_present {
        // Promotion over an all-placeholder PT (see header). The zero
        // frame address rides in the sentinel words; fetch it before
        // the ptls (lock order there is ptls -> FRAME).
        let zero_phys_opt = {
            let mut a = FRAME_ALLOCATOR.lock();
            get_or_init_zero_frame(&mut *a)
        };
        // FRAME guard dropped above: `pcp_free_huge` takes PCP ->
        // FRAME and must not run with FRAME held. (The previous
        // shape freed via a fresh FRAME lock inside this guard,
        // self-deadlocking on that None path.)
        let zero_phys = match zero_phys_opt {
            Some(f) => f,
            None => {
                free_block(block);
                return HugeOutcome::Decline;
            }
        };
        // Lock PD + PT (slot-ordered): the PT slot excludes the COW
        // breaker's plain stores while we sentinelize its leaves, the
        // PD slot excludes split/`map_4k` PMD writers during the CAS.
        let chain = pt_chain_phys(cr3, chunk, phys_offset);
        let (Some(pd_phys), Some(locked_pt_phys)) = (chain[2], chain[3]) else {
            free_block(block);
            return if huge_pmd_cr3(cr3, chunk).is_some() {
                HugeOutcome::Handled
            } else {
                HugeOutcome::Decline
            };
        };
        let _ptl = ptl_lock_tables(&[pd_phys.0, locked_pt_phys.0]);
        let Some(pmd) = pmd_entry_cr3(cr3, VirtAddr(chunk)) else {
            free_block(block);
            return HugeOutcome::Decline;
        };
        if !pmd.is_present() {
            free_block(block);
            return HugeOutcome::Decline;
        }
        if pmd.flags().contains(PageTableFlags::HUGE_PAGE) {
            free_block(block);
            return HugeOutcome::Handled;
        }
        let pt_phys = pmd.address();
        let pt: &'static mut PageTable =
            unsafe { &mut *(pt_phys + phys_offset).as_mut_ptr::<PageTable>() };
        if !sentinelize_demand_pt(&mut *pt, zero_phys.0) {
            rollback_demand_pt(&mut *pt, zero_phys.0);
            free_block(block);
            return HugeOutcome::Decline;
        }
        // SAFETY: PMD slot via HHDM walk, repr(transparent) u64; mm READ
        // held by the caller excludes teardown, ptls held here
        // exclude every other PMD writer except lock-free demand CAS
        // (classified below, never overwritten blindly).
        let slot: &AtomicU64 =
            unsafe { &*(core::ptr::addr_of_mut!(*pmd) as *const AtomicU64) };
        let set_bits = (PageTableFlags::PRESENT
            | PageTableFlags::WRITABLE
            | PageTableFlags::USER
            | PageTableFlags::HUGE_PAGE)
            .bits()
            & PageTableEntry::VALID_HARDWARE_BITS;
        for _ in 0..128 {
            let obs = slot.load(Ordering::Acquire);
            if obs & PageTableFlags::PRESENT.bits() != 0
                && obs & PageTableFlags::HUGE_PAGE.bits() != 0
            {
                // Another promoter won (unreachable under the ptls in
                // practice): our sentinelized PT is already orphaned.
                free_block(block);
                return HugeOutcome::Handled;
            }
            if obs & PageTableFlags::PRESENT.bits() == 0
                || obs & PageTableEntry::ADDRESS_MASK
                    != (pt_phys.0 & PageTableEntry::ADDRESS_MASK)
            {
                rollback_demand_pt(&mut *pt, zero_phys.0);
                free_block(block);
                return HugeOutcome::Decline;
            }
            let mut new = obs;
            new &= !(PageTableEntry::ADDRESS_MASK | PageTableEntry::RESERVED_BITS);
            new |= (block.0 & PageTableEntry::ADDRESS_MASK) | set_bits;
            if slot
                .compare_exchange(obs, new, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                // PT page intentionally leaked (see header): lock-free
                // demand CAS spinners may still dereference its slots.
                invlpg(chunk);
                return HugeOutcome::Handled;
            }
            core::hint::spin_loop();
        }
        rollback_demand_pt(&mut *pt, zero_phys.0);
        free_block(block);
        HugeOutcome::Decline
    } else {
        let Some(pd_phys) = pd_table_phys(cr3, chunk, phys_offset) else {
            free_block(block);
            return HugeOutcome::Decline;
        };
        let _pt = ptl_lock_table(pd_phys.0);
        let Some(pmd) = pmd_entry_cr3(cr3, VirtAddr(chunk)) else {
            free_block(block);
            return HugeOutcome::Decline;
        };
        // SAFETY: as in the promotion path above.
        let slot: &AtomicU64 =
            unsafe { &*(core::ptr::addr_of_mut!(*pmd) as *const AtomicU64) };
        let set_bits = (PageTableFlags::PRESENT
            | PageTableFlags::WRITABLE
            | PageTableFlags::USER
            | PageTableFlags::HUGE_PAGE)
            .bits()
            & PageTableEntry::VALID_HARDWARE_BITS;
        let mut sentinel_seen = false;
        let mut outcome = HugeOutcome::Decline;
        for _ in 0..128 {
            let obs = slot.load(Ordering::Acquire);
            if obs & PageTableFlags::PRESENT.bits() != 0 {
                if obs & PageTableFlags::HUGE_PAGE.bits() != 0 {
                    outcome = HugeOutcome::Handled;
                }
                break;
            }
            if obs & PageTableFlags::COW.bits() != 0 {
                // PMD-level sentinel: no writer in this kernel creates
                // one (COW sentinels are PTE-level, under the leaf
                // ptl). Never overwrite; slice + decline to 4K.
                sentinel_seen = true;
                break;
            }
            let mut new = obs;
            new &= !(PageTableEntry::ADDRESS_MASK | PageTableEntry::RESERVED_BITS);
            new |= (block.0 & PageTableEntry::ADDRESS_MASK) | set_bits;
            if slot
                .compare_exchange(obs, new, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                invlpg(chunk);
                return HugeOutcome::Handled;
            }
            core::hint::spin_loop();
        }
        drop(_pt);
        if sentinel_seen {
            sentinel_spin_slice();
        }
        free_block(block);
        outcome
    }
}


/// Release one retained DSO-cache reference per frame in `frames`
/// (keys `chunk_file_off + i * PAGE_SIZE`): undo a failed
/// `try_huge_file_install` collection pass in full.
fn release_file_refs(cache_id: u64, chunk_file_off: u64, frames: &[PhysAddr]) {
    for i in 0..frames.len() {
        crate::memory::dsocache::release(cache_id, chunk_file_off + i as u64 * PAGE_SIZE);
    }
}

/// Undo `try_huge_file_install`'s sentinelization: CAS each touched
/// leaf from the sentinel word written for it back to its exact
/// original word. A word that is neither the sentinel nor the
/// original belongs to a concurrent installer and is left alone
/// (the PMD was never published, so declining is always safe).
fn rollback_file_sentinels(pt: &mut PageTable, orig: &[u64], was_present: &[bool], zero_addr: u64) {
    let present_bit = PageTableFlags::PRESENT.bits();
    let cow_bit = PageTableFlags::COW.bits();
    for i in 0..orig.len() {
        let entry = pt.entry_mut(i);
        // SAFETY: as in `sentinelize_demand_pt` (HHDM-walked slot,
        // repr(transparent) u64; caller holds ptl(PT)).
        let slot: &AtomicU64 =
            unsafe { &*(core::ptr::addr_of_mut!(*entry) as *const AtomicU64) };
        let sentinel = if was_present[i] {
            (orig[i] & !present_bit) | cow_bit
        } else {
            huge_sentinel_word(orig[i], zero_addr)
        };
        for _ in 0..64 {
            let obs = slot.load(Ordering::Acquire);
            if obs == orig[i] || obs != sentinel {
                break;
            }
            if slot
                .compare_exchange(obs, orig[i], Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                break;
            }
            core::hint::spin_loop();
        }
    }
}

/// Try to satisfy the aligned file fault at `cr2` with one 2 MiB PMD
/// entry over the 512 DSO-cache frames of
/// `[chunk_file_off, chunk_file_off + 2 MiB)` (file-THP v1).
///
/// Eligibility was proven by the caller (`filemmap.rs`): `cr2` is the
/// 2 MiB-aligned chunk base, the whole chunk lies inside ONE private
/// `File`/`MappedFile` VMA, and faults of any kind (read/write/exec)
/// may arrive here. Every other condition is re-checked below; any
/// doubt returns false and the caller runs the unchanged 4K path:
///
/// * Same master gate + exec-window guard as anon THP
///   (`THP_ENABLED` checked first, then `huge_tables_consistent`):
///   file promotion can never run while anon promotion is disabled.
/// * All 512 pages resident in the DSO cache, none `dirty`, none
///   `shared` (MAP_SHARED stays 4K in v1: a sticky-shared entry can
///   be written through another mapping and is never PMD-published),
///   and the 512 frames physically CONTIGUOUS under a 2 MiB-aligned
///   base — a PMD masks its address to 2 MiB, so anything else would
///   alias. Cache frames are buddy-allocated singly, so contiguity
///   is the exception today (order-9 cache blocks are a follow-up;
///   the fault-around prefetcher's bump chunks help only within
///   64 KiB). Retained refs pin the entries (refcount above the
///   residency-only value) across both checks, so no entry can be
///   evicted or re-framed mid-check.
/// * PMD slot empty (CAS install) or holding a PT whose leaves are
///   each a pure demand placeholder OR a present clean FILE_CACHE
///   leaf already pointing at exactly this chunk's cache frame (the
///   ELF loader's eagerly mapped read-only segments). Any present
///   private/COW copy (diverged page), writable/dirty/MMIO/shared/
///   non-USER leaf, COW-breaker sentinel, or empty leaf declines
///   with the sentinels rolled back. `CachedPage.dirty` is checked
///   too, but no writer sets it today — leaf divergence above is the
///   operative private-dirty test.
/// * The PMD is never WRITABLE (private mapping over shared cache
///   frames). Read/exec faults are served in place; the first write
///   faults present-RO into `cow_write_fault`, whose entry splits
///   the PMD before its 4K walk — a private write can never store
///   through the PMD into a cache frame. `cow` (writable prot) sets
///   the PMD-level software COW bit so post-split leaves match the
///   `mark_cow` state the 4K installer produces; RX chunks omit it
///   and a stray write fails at cow_write_fault's VMA check.
///
/// Refcounts (AGENTS §16.10 — one ref per covered 4K frame at the
/// PMD): placeholder leaves contribute nothing, so their retained
/// refs BECOME the PMD refs; present leaves already hold their PTE
/// ref, which transfers to the PMD on the CAS, so after publication
/// only our extra retained ref for those leaves is released.
/// Decline paths release every retained ref and roll sentinels
/// back, leaving the PT untouched. Publication orphans (leaks) the
/// PT page exactly as anon promotion does: lock-free demand CAS
/// spinners may still hold its slots; they classify the sentinels,
/// spin bounded, and reclassify onto the huge entry.
///
/// Split/teardown safety for a FILE_CACHE PMD (all hooks
/// pre-existing): `split_pmd_huge_entry` copies the PMD flags minus
/// HUGE to the 512 leaves — present FILE_CACHE leaves over the same
/// frames, no refcount transfer (the PMD per-page refs transfer).
/// Reached from unmap (pre-split, then per-leaf FILE_CACHE handling;
/// its writeback is a no-op here since private-clean pages are never
/// dirty and shared writeback is excluded in v1), fork (splits the
/// parent PMD before the per-page COW copy; the child never sees a
/// huge entry), `cow_write_fault` entry, and
/// `sys_mprotect`/`sys_mremap` (`split_huge_range`, fail-closed on a
/// surviving PMD). Whole-PMD teardown (address-space destroy,
/// full-chunk unmap fallback) puts all 512 pages individually with
/// no writeback — correct because a private RO PMD can never become
/// dirty. `mark_cow` over a huge PMD is a no-op (no leaf), as for
/// anon THP; the pre-set PMD COW bit covers writable-prot chunks.
pub fn try_huge_file_install(
    mm: &Arc<crate::memory::vma::Mm>,
    cr2: u64,
    cache_id: u64,
    chunk_file_off: u64,
    cow: bool,
    phys_offset: u64,
) -> bool {
    if !THP_ENABLED {
        return false;
    }
    if cr2 & (HUGE_SIZE - 1) != 0 {
        return false;
    }
    if !huge_tables_consistent(mm) {
        return false;
    }
    let chunk = cr2;
    let cr3 = read_cr3();
    let peek_present = match pmd_entry_copy(cr3, chunk) {
        None => return false,
        Some(e) if e.is_present() && e.flags().contains(PageTableFlags::HUGE_PAGE) => {
            // Sibling promoter won before we touched anything; the
            // resident entry serves this fault.
            return true;
        }
        Some(e) => e.is_present(),
    };
    // Collect + retain all 512 cache frames first (each retain is
    // atomic under the cache lock). Any miss releases the prefix and
    // declines: partial chunks and beyond-EOF tails land here.
    let mut frames: Vec<PhysAddr> = Vec::with_capacity(HUGE_PAGES as usize);
    for i in 0..HUGE_PAGES {
        let off = match chunk_file_off.checked_add(i * PAGE_SIZE) {
            Some(o) => o,
            None => {
                release_file_refs(cache_id, chunk_file_off, &frames);
                return false;
            }
        };
        match crate::memory::dsocache::lookup_and_retain(cache_id, off) {
            Some(f) => frames.push(f),
            None => {
                release_file_refs(cache_id, chunk_file_off, &frames);
                return false;
            }
        }
    }
    let clean = {
        let cache = crate::memory::dsocache::DSO_CACHE.lock();
        let mut ok = true;
        for i in 0..HUGE_PAGES as usize {
            let off = chunk_file_off + i as u64 * PAGE_SIZE;
            match cache.get(&(cache_id, off)) {
                Some(e) if e.frame == frames[i] && !e.dirty && !e.shared => {}
                _ => {
                    ok = false;
                    break;
                }
            }
        }
        ok
    };
    if !clean {
        release_file_refs(cache_id, chunk_file_off, &frames);
        return false;
    }
    let base = frames[0].0;
    if base & (HUGE_SIZE - 1) != 0
        || frames.iter().enumerate().any(|(i, f)| f.0 != base + i as u64 * PAGE_SIZE)
    {
        release_file_refs(cache_id, chunk_file_off, &frames);
        return false;
    }
    // Never WRITABLE (see doc). FILE_CACHE (bit 11) and COW (bit 9)
    // are below bit 12, so both survive the VALID_HARDWARE_BITS mask.
    let mut set_bits = (PageTableFlags::PRESENT
        | PageTableFlags::USER
        | PageTableFlags::FILE_CACHE
        | PageTableFlags::HUGE_PAGE)
        .bits();
    if cow {
        set_bits |= PageTableFlags::COW.bits();
    }
    let set_bits = set_bits & PageTableEntry::VALID_HARDWARE_BITS;
    let present_bit = PageTableFlags::PRESENT.bits();
    let cow_bit = PageTableFlags::COW.bits();
    let huge_bit = PageTableFlags::HUGE_PAGE.bits();
    let addr_mask = PageTableEntry::ADDRESS_MASK;
    if peek_present {
        let zero_phys = {
            let mut a = FRAME_ALLOCATOR.lock();
            match get_or_init_zero_frame(&mut *a) {
                Some(f) => f,
                None => {
                    release_file_refs(cache_id, chunk_file_off, &frames);
                    return false;
                }
            }
        };
        let chain = pt_chain_phys(cr3, chunk, phys_offset);
        let (Some(pd_phys), Some(locked_pt_phys)) = (chain[2], chain[3]) else {
            release_file_refs(cache_id, chunk_file_off, &frames);
            return false;
        };
        let _ptl = ptl_lock_tables(&[pd_phys.0, locked_pt_phys.0]);
        let Some(pmd) = pmd_entry_cr3(cr3, VirtAddr(chunk)) else {
            release_file_refs(cache_id, chunk_file_off, &frames);
            return false;
        };
        if !pmd.is_present()
            || pmd.flags().contains(PageTableFlags::HUGE_PAGE)
            || pmd.address() != locked_pt_phys
        {
            release_file_refs(cache_id, chunk_file_off, &frames);
            return false;
        }
        let pt_phys = pmd.address();
        let pt: &'static mut PageTable =
            unsafe { &mut *(pt_phys + phys_offset).as_mut_ptr::<PageTable>() };
        // Sentinelize every leaf: placeholders take the anon demand
        // sentinel (zero-frame carrier, lossless rollback); present
        // clean FILE_CACHE leaves keep addr+flags and only lose
        // PRESENT / gain COW, so their exact word rolls back too.
        // Demand CAS installers spin on either sentinel form and
        // reclassify onto the huge entry; the COW breaker is
        // excluded by ptl(PT) for the whole section.
        let reject_bits = (PageTableFlags::WRITABLE
            | PageTableFlags::DIRTY
            | PageTableFlags::DEMAND_PAGING
            | PageTableFlags::MMIO
            | PageTableFlags::SHARED
            | PageTableFlags::COUNTED_SHARED)
            .bits();
        let mut orig: Vec<u64> = Vec::with_capacity(HUGE_PAGES as usize);
        let mut was_present: Vec<bool> = Vec::with_capacity(HUGE_PAGES as usize);
        let mut decline = false;
        'sentinelize: for i in 0..HUGE_PAGES as usize {
            let entry = pt.entry_mut(i);
            // SAFETY: as in `sentinelize_demand_pt`.
            let slot: &AtomicU64 =
                unsafe { &*(core::ptr::addr_of_mut!(*entry) as *const AtomicU64) };
            let mut done = false;
            for _ in 0..64 {
                let obs = slot.load(Ordering::Acquire);
                let (want, is_present_leaf) = if is_pure_demand_leaf(obs) {
                    (huge_sentinel_word(obs, zero_phys.0), false)
                } else if obs & present_bit != 0
                    && obs & PageTableFlags::FILE_CACHE.bits() != 0
                    && obs & PageTableFlags::USER.bits() != 0
                    && obs & addr_mask == (frames[i].0 & addr_mask)
                    && obs & reject_bits == 0
                {
                    ((obs & !present_bit) | cow_bit, true)
                } else {
                    decline = true;
                    break 'sentinelize;
                };
                if slot
                    .compare_exchange(obs, want, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    orig.push(obs);
                    was_present.push(is_present_leaf);
                    done = true;
                    break;
                }
                core::hint::spin_loop();
            }
            if !done {
                decline = true;
                break;
            }
        }
        if decline {
            rollback_file_sentinels(pt, &orig, &was_present, zero_phys.0);
            release_file_refs(cache_id, chunk_file_off, &frames);
            return false;
        }
        // SAFETY: as in the anon promotion CAS (mm READ held by the
        // caller, ptls exclude PMD writers, classified, never blind).
        let slot: &AtomicU64 =
            unsafe { &*(core::ptr::addr_of_mut!(*pmd) as *const AtomicU64) };
        let mut published = false;
        for _ in 0..128 {
            let obs = slot.load(Ordering::Acquire);
            if obs & present_bit == 0
                || obs & huge_bit != 0
                || obs & addr_mask != (pt_phys.0 & addr_mask)
            {
                break;
            }
            let mut new = obs;
            new &= !(addr_mask | PageTableEntry::RESERVED_BITS);
            new |= (base & addr_mask) | set_bits;
            if slot
                .compare_exchange(obs, new, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                published = true;
                break;
            }
            core::hint::spin_loop();
        }
        if !published {
            rollback_file_sentinels(pt, &orig, &was_present, zero_phys.0);
            release_file_refs(cache_id, chunk_file_off, &frames);
            return false;
        }
        invlpg(chunk);
        // Present leaves: their PTE refs transferred to the PMD, so
        // drop only our extra retained refs. Placeholder leaves:
        // the retained refs ARE the PMD refs now — keep them.
        for i in 0..HUGE_PAGES as usize {
            if was_present[i] {
                crate::memory::dsocache::release(
                    cache_id,
                    chunk_file_off + i as u64 * PAGE_SIZE,
                );
            }
        }
        true
    } else {
        let Some(pd_phys) = pd_table_phys(cr3, chunk, phys_offset) else {
            release_file_refs(cache_id, chunk_file_off, &frames);
            return false;
        };
        let _pt = ptl_lock_table(pd_phys.0);
        let Some(pmd) = pmd_entry_cr3(cr3, VirtAddr(chunk)) else {
            release_file_refs(cache_id, chunk_file_off, &frames);
            return false;
        };
        // SAFETY: as in the anon empty-slot CAS.
        let slot: &AtomicU64 =
            unsafe { &*(core::ptr::addr_of_mut!(*pmd) as *const AtomicU64) };
        let mut published = false;
        let mut sentinel_seen = false;
        for _ in 0..128 {
            let obs = slot.load(Ordering::Acquire);
            if obs & present_bit != 0 {
                // PT (or a sibling's huge entry) appeared: decline;
                // the 4K path reclassifies onto the resident entry.
                break;
            }
            if obs & cow_bit != 0 {
                sentinel_seen = true;
                break;
            }
            let mut new = obs;
            new &= !(addr_mask | PageTableEntry::RESERVED_BITS);
            new |= (base & addr_mask) | set_bits;
            if slot
                .compare_exchange(obs, new, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                published = true;
                break;
            }
            core::hint::spin_loop();
        }
        if published {
            invlpg(chunk);
            // Retained refs become the PMD refs — release nothing.
            return true;
        }
        drop(_pt);
        if sentinel_seen {
            sentinel_spin_slice();
        }
        release_file_refs(cache_id, chunk_file_off, &frames);
        false
    }
}

/// COW fault outcome. The source frame's PTE ref is dropped inside
/// cow_write_fault after the clear-flush-install sequence (no TLB
/// points at it by then, so a hit-zero free is immediate-safe).
pub enum CowOutcome {
    Handled,
    Failed,
}

// ── `[cowfail] vma-ro` diagnostic: per-address-space mprotect history ring ──
//
// Why a global ring keyed by `Mm*` (in this file) rather than a field on
// `Process` or `Mm`:
// * `Process` lives behind `process.lock()`, which the fault path must
//   NEVER take (AGENTS.md section 1 mm-lock corollary: a fault inside
//   `with_current_process` re-enters it on the same CPU). A plain
//   (non-atomic) field there would be unreadable here; an atomic field
//   would need `tasks.rs` constructor churn in `Process::new` +
//   `fork_from` and would survive `exec` morphs.
// * `Mm` (`memory/vma.rs`) would be the architecturally cleanest home
//   (its `Arc` is already stashed for fault paths via `fault_mm_arc()`),
//   but this diagnostic is scoped to `space.rs` + `sys_mprotect`.
// * This table keeps both callers lock-free: writers (sys_mprotect,
//   holding mm-write) and the fault-path reader only touch `AtomicU64`s.
//   Keying by `Mm*` (not pid) means the reader needs no `Process`
//   pointer at all -- `fault_mm_arc()` already hands it the `Arc<Mm>` --
//   all `CLONE_VM` threads share one ring (one Mm), and `exec` (fresh
//   Mm) naturally starts a fresh history. Caveat diagnostic-only: a
//   freed Mm slot can be recycled by a new Mm at the same address,
//   inheriting stale entries; seqs are per-slot monotonic so a dump
//   consumer can see the seam. 64 slots; when full of other keys,
//   recording is dropped (never blocks, never evicts a live ring).
const MPROTECT_RING_SLOTS: usize = 64;
const MPROTECT_RING_LEN: usize = 16;
// Flattened entry fields, index = slot_index * MR_FIELDS + field.
const MR_FIELDS: usize = 7;
const MR_SEQ: usize = 0;
const MR_TICK: usize = 1;
const MR_TID: usize = 2;
const MR_START: usize = 3;
const MR_END: usize = 4;
const MR_PROT: usize = 5;
const MR_RET: usize = 6;

struct MprotectRingSlot {
    /// Owning `Mm*` (`Arc::as_ptr` cast to u64); 0 = unclaimed.
    key: AtomicU64,
    /// Next seq to write (monotonic per slot).
    head: AtomicU64,
    fields: [AtomicU64; MPROTECT_RING_LEN * MR_FIELDS],
}

impl MprotectRingSlot {
    const fn new() -> Self {
        Self {
            key: AtomicU64::new(0),
            head: AtomicU64::new(0),
            fields: [const { AtomicU64::new(0) }; MPROTECT_RING_LEN * MR_FIELDS],
        }
    }
}

static MPROTECT_RINGS: [MprotectRingSlot; MPROTECT_RING_SLOTS] =
    [const { MprotectRingSlot::new() }; MPROTECT_RING_SLOTS];

/// Rate limit for the full `[cowfail-dump]` blocks (first 4 only); the
/// one-line `[cowfail] vma-ro` debugcon line stays unthrottled, as before.
static COWFAIL_VMA_RO_DUMPS: AtomicU64 = AtomicU64::new(0);

fn mprotect_ring_find(key: u64) -> Option<&'static MprotectRingSlot> {
    MPROTECT_RINGS
        .iter()
        .find(|s| key != 0 && s.key.load(Ordering::Relaxed) == key)
}

/// Find (claiming an empty slot on first use) the ring for `key`.
fn mprotect_ring_slot(key: u64) -> Option<&'static MprotectRingSlot> {
    if key == 0 {
        return None;
    }
    for _ in 0..2 {
        if let Some(s) = mprotect_ring_find(key) {
            return Some(s);
        }
        // Claim the first empty slot; a CAS loss means a peer claimed it
        // (possibly for this same key) -- re-scan above on the next pass.
        for s in &MPROTECT_RINGS {
            if s.key
                .compare_exchange(0, key, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                return Some(s);
            }
        }
    }
    // Include the winner of a same-key claim race.
    mprotect_ring_find(key)
}

/// Record one `sys_mprotect` exit (success or failure) in the ring for
/// the address space identified by `mm_key` (`Arc::as_ptr(&Process.mm)`).
/// Lock-free, fixed-cost: one `fetch_add` + 7 atomic stores. Called from
/// `sys_mprotect` on EVERY exit path; never blocks.
pub fn mprotect_ring_record(mm_key: u64, tid: u64, start: u64, end: u64, prot: u64, ret: u64) {
    let Some(slot) = mprotect_ring_slot(mm_key) else {
        return;
    };
    let seq = slot.head.fetch_add(1, Ordering::Relaxed);
    let base = (seq % MPROTECT_RING_LEN as u64) as usize * MR_FIELDS;
    let tick = crate::time::TICKS.load(Ordering::Relaxed) as u64;
    // Payload first, seq last: a reader that sees a fresh seq may still
    // race a peer writer's payload on the same slot (torn reads are
    // tolerated -- this is a diagnostic, not synchronization).
    slot.fields[base + MR_TICK].store(tick, Ordering::Relaxed);
    slot.fields[base + MR_TID].store(tid, Ordering::Relaxed);
    slot.fields[base + MR_START].store(start, Ordering::Relaxed);
    slot.fields[base + MR_END].store(end, Ordering::Relaxed);
    slot.fields[base + MR_PROT].store(prot, Ordering::Relaxed);
    slot.fields[base + MR_RET].store(ret, Ordering::Relaxed);
    slot.fields[base + MR_SEQ].store(seq, Ordering::Relaxed);
}

#[derive(Clone, Copy, Default)]
struct MprotectSnap {
    seq: u64,
    tick: u64,
    tid: u64,
    start: u64,
    end: u64,
    prot: u64,
    ret: u64,
}

/// Snapshot the ring for `mm_key` (lock-free; torn entries tolerated).
/// Returns the newest `MPROTECT_RING_LEN` entries in slot order plus the
/// slot's total write count (`head`).
fn mprotect_ring_snapshot(mm_key: u64) -> ([MprotectSnap; MPROTECT_RING_LEN], u64) {
    let mut out = [MprotectSnap::default(); MPROTECT_RING_LEN];
    let Some(slot) = mprotect_ring_find(mm_key) else {
        return (out, 0);
    };
    for i in 0..MPROTECT_RING_LEN {
        let b = i * MR_FIELDS;
        let load = |f: usize| slot.fields[b + f].load(Ordering::Relaxed);
        out[i] = MprotectSnap {
            seq: load(MR_SEQ),
            tick: load(MR_TICK),
            tid: load(MR_TID),
            start: load(MR_START),
            end: load(MR_END),
            prot: load(MR_PROT),
            ret: load(MR_RET),
        };
    }
    (out, slot.head.load(Ordering::Relaxed))
}

/// One collected VMA overlapping the `[cowfail] vma-ro` dump window.
#[derive(Clone, Copy, Default)]
struct CowfailVmaSnap {
    start: u64,
    end: u64,
    prot: u64,
    flags: u64,
    /// `VmaKind` discriminant (Anonymous=0 Heap=1 Stack=2 Device=3 Shm=4
    /// File=5 MappedFile=6).
    kind_disc: u64,
    /// Device phys / Shm shmid / File(+MappedFile) offset, else 0.
    kind_aux: u64,
}

fn cowfail_vma_kind(v: &crate::memory::vma::Vma) -> (u64, u64) {
    use crate::memory::vma::VmaKind;
    match &v.kind {
        VmaKind::Anonymous => (0, 0),
        VmaKind::Heap => (1, 0),
        VmaKind::Stack => (2, 0),
        VmaKind::Device { phys } => (3, *phys),
        VmaKind::Shm { shmid } => (4, *shmid as u64),
        VmaKind::File { offset, .. } => (5, *offset),
        VmaKind::MappedFile { offset, .. } => (6, *offset),
    }
}

/// `[cowfail] vma-ro` evidence dump (rate-limited to the first 4):
/// header + guarded `rip` bytes, overlapping mprotect history, and the
/// VMAs overlapping `[cr2-4096, cr2+8192)` snapshotted under the vmas
/// lock in `cow_write_fault`. Every line goes to BOTH debugcon
/// (`dprintln!`, survives in `uefi_debug.log`) and COM1 (`println!`,
/// the only sink the test harness reads; AGENTS.md section 0a). Runs under
/// mm-read + leaf ptl, exactly like the pre-existing
/// one-line `[cowfail]` print in that branch; it takes NO new locks
/// (ring reads are lock-free atomics, the VMA snapshot was collected
/// under the lock the caller already held, `rip` bytes go through the
/// HHDM page-table walk in `read_user_mem_cr3`, never a raw deref).
#[allow(clippy::too_many_arguments)]
fn dump_cowfail_vma_ro(
    cr2: u64,
    pte_flags: u64,
    rip: u64,
    mm_key: u64,
    vmas: &[CowfailVmaSnap],
    vma_overflow: u64,
) {
    if COWFAIL_VMA_RO_DUMPS.fetch_add(1, Ordering::Relaxed) >= 4 {
        return;
    }
    macro_rules! both {
        ($($t:tt)*) => {{
            crate::dprintln!($($t)*);
            crate::println!($($t)*);
        }};
    }
    let tick = crate::time::TICKS.load(Ordering::Relaxed) as u64;
    both!(
        "[cowfail-dump] cr2={:#x} rip={:#x} pte_flags={:#x} tid={} tick={} mm={:#x}",
        cr2, rip, pte_flags, crate::tasks::fault_tid(), tick, mm_key
    );
    // TEMP-DIAG (chromium-mp): identify the syscall whose user-buffer write
    // validation failed (rip==0 == the validate_user_range caller; the PF
    // handler passes a real rip). REMOVE after diagnosis.
    if rip == 0 {
        let t = crate::tasks::current_thread();
        if let Some(t) = t {
            let g = t.lock();
            crate::dprintln!(
                "[cowfail-dump] via=validate_user_range tid={} last_syscall_nr={}",
                g.id, g.last_syscall_nr
            );
        }
    }
    // 16 instruction bytes at `rip`, guarded: user-range check inside
    // `read_user_mem_cr3` plus a present+USER leaf probe per page;
    // anything else (kernel rip, rip=0 from the validate path,
    // unmapped) prints `unmapped` instead of touching the bytes.
    let mut bytes = [0u8; 16];
    if rip != 0 && read_user_mem_cr3(read_cr3(), rip, &mut bytes) {
        both!(
            "[cowfail-dump] ripbytes={:02x} {:02x} {:02x} {:02x} {:02x} {:02x} {:02x} {:02x} {:02x} {:02x} {:02x} {:02x} {:02x} {:02x} {:02x} {:02x}",
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
            bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
        );
    } else {
        both!("[cowfail-dump] ripbytes=unmapped rip={:#x}", rip);
    }
    // Mprotect history: entries overlapping the +/-64KiB window around
    // cr2 (newest 8), else the last 4 entries overall. Chronological
    // (seq) order; an entry whose seq was overwritten mid-snapshot is
    // skipped via the seq check.
    let (snap, total) = mprotect_ring_snapshot(mm_key);
    let lo = cr2.saturating_sub(0x1_0000);
    let hi = cr2.saturating_add(0x1_0000);
    let newest = total.min(MPROTECT_RING_LEN as u64);
    let first_seq = total.saturating_sub(newest);
    both!("[cowfail-dump] mprotect-ring total={} window=[{:#x},{:#x})", total, lo, hi);
    let mut shown = 0u32;
    for seq in first_seq..total {
        let e = &snap[(seq % MPROTECT_RING_LEN as u64) as usize];
        if e.seq != seq {
            continue;
        }
        if e.start < hi && e.end > lo && shown < 8 {
            both!(
                "[cowfail-dump] ring seq={} tick={} tid={} start={:#x} end={:#x} prot={:#x} ret={:#x}",
                e.seq, e.tick, e.tid, e.start, e.end, e.prot, e.ret
            );
            shown += 1;
        }
    }
    if shown == 0 {
        both!("[cowfail-dump] ring: no entries overlap window; last entries:");
        let mut recent = 0u32;
        for seq in first_seq..total {
            let e = &snap[(seq % MPROTECT_RING_LEN as u64) as usize];
            if e.seq != seq {
                continue;
            }
            if seq >= total.saturating_sub(4) && recent < 4 {
                both!(
                    "[cowfail-dump] ring seq={} tick={} tid={} start={:#x} end={:#x} prot={:#x} ret={:#x}",
                    e.seq, e.tick, e.tid, e.start, e.end, e.prot, e.ret
                );
                recent += 1;
            }
        }
        if recent == 0 {
            both!("[cowfail-dump] ring: empty");
        }
    }
    // VMAs overlapping [cr2-4096, cr2+8192), collected under the vmas
    // lock in the caller (catches overlaps, inverted ranges, and
    // off-by-one splits around cr2).
    let vlo = cr2.saturating_sub(PAGE_SIZE);
    let vhi = cr2.saturating_add(2 * PAGE_SIZE);
    both!(
        "[cowfail-dump] vmas window=[{:#x},{:#x}) count={} overflow={}",
        vlo, vhi, vmas.len(), vma_overflow
    );
    for (i, v) in vmas.iter().enumerate() {
        both!(
            "[cowfail-dump] vma[{}] start={:#x} end={:#x} prot={:#x} flags={:#x} kind_disc={} kind_aux={:#x} inverted={}",
            i, v.start, v.end, v.prot, v.flags, v.kind_disc, v.kind_aux, v.end <= v.start
        );
    }
}

/// Post-clear TLB flush for the COW sentinel protocol (see
/// `cow_write_fault`): remote shootdown only when another CPU is
/// currently running this mm; the local `invlpg` always happens
/// (inside `flush_tlb_page_mm` on the remote path, explicitly here
/// on the skip paths).
///
/// Batching decision (Ferrite/Linux): a COW break is a single-page
/// operation, so a per-CPU mmu_gather/GatherFree batch would contain
/// exactly one address and still have to flush BEFORE the install
/// (the sentinel protocol below) -- zero amortization for the extra
/// gather state. Ferrite agrees: `GatherFree` batches only multi-page
/// zap/mprotect/dontneed, while its single-page COW break calls
/// `shootdown_others(page, page + 4096)` per break (vm.rs); Linux's
/// `wp_page_copy` likewise `ptep_clear_flush`es per page (mmu_gather
/// is for zap/unmap, which `flush_then_free` already batches here via
/// one `flush_tlb_all_mm`). The simpler win is the mask skip:
/// `smp::shootdown_others` already skips the IPI when its active-cpu
/// mask has no remote bits, but still pays two `process.lock()`s, a
/// `tlb_gen` bump and a pcid-slot refresh; reading the mask once
/// here (one `process.lock()` -- the same lock `shootdown_others`
/// takes at this point, with the leaf ptl dropped and mm-read
/// held) lets the no-remote-CPU case skip all of that. When remote
/// bits are set, behaviour is exactly today's `flush_tlb_page_mm`
/// (one extra brief lock, dominated by the IPI round-trip).
///
/// Safety of skipping the gen bump when the mask is empty: this runs
/// AFTER the PTE was cleared to the sentinel. A remote CPU that sets
/// its `active_cpus` bit after the mask read loads CR3 after the
/// clear, so it can only fault on the sentinel (pre-install) or walk
/// the new PTE (post-install) -- it cannot cache the old frame's
/// translation. A remote CPU that previously ran this mm gets a
/// flushing CR3 load on switch back (`clear_active_mm` zeroes its
/// `active_mm_cr3`, a switch via another proc changes it, pcid 0
/// always flushes), and one whose `active_proc` never changed still
/// has its bit set, so the mask read sees it and we take the full
/// shootdown path. The old frame is still freed only after this
/// returns and after the install (see `cow_write_fault`), preserving
/// clear-flush-install-free order.
/// False = frozen target may retain a stale (RO) entry to the old
/// frame; the caller must leak that frame instead of freeing it (H4).
fn cow_tlb_flush_after_clear(cr2: u64) -> bool {
    let Some(proc) = crate::tasks::fault_process() else {
        invlpg(cr2);
        return true;
    };
    let my_bit = 1u64 << crate::smp::current_cpu_id() as usize;
    // Scoped block: the `process.lock()` guard must not live across
    // the conditional shootdown below (AGENTS.md 16.12 shape).
    let remote_mask = {
        let p = proc.lock();
        // The address space's shared mask, not the Process's: a
        // CLONE_VM sibling Process running this same mm on another CPU
        // must be shot down too (see `AsTlb`).
        p.as_tlb.active_cpus.load(Ordering::SeqCst) & !my_bit
    };
    if remote_mask != 0 {
        crate::smp::flush_tlb_page_mm(&proc, cr2)
    } else {
        invlpg(cr2);
        true
    }
}

pub fn cow_write_fault(cr2: u64, phys_offset: u64, rip: u64) -> CowOutcome {
    // Serialize against fork's table copy / teardown / mprotect:
    // entry read + COW dec + PTE stores must be atomic w.r.t. them.
    let mm_arc = fault_mm_lock_arc();
    let _mm_guard = mm_arc.as_ref().map(|l| l.read());
    // Huge PMD covering cr2 (a 2 MiB anon install carries no COW bit
    // to fault on, so this is belt-and-suspenders for any future RO
    // huge source): split to 4K first so the walk below sees a real
    // leaf. `split_huge_at` takes ptl(PD page) itself; we
    // have not taken it yet, and mm READ above excludes teardown.
    if huge_pmd_cr3(read_cr3(), cr2).is_some() {
        split_huge_at(read_cr3(), cr2, phys_offset);
    }
    // Deliberately NOT CAS-ified, unlike the file demand install
    // (`demand_paging_fault_use_frame`): the clear-flush-install
    // sentinel protocol below depends on the leaf ptl
    // excluding other installers across the recheck. Demand CAS
    // installers classify the sentinel as retry/fail and never
    // overwrite it, which is what makes lock-free demand install
    // safe against this breaker.
    // Held for classification + the final install; dropped across the
    // speculative copy allocation/memcpy below (mm-read stays held, so
    // the VA cannot be torn down or remapped under us — see phase 2/3).
    let mut pt_guard: Option<SpinLockGuard<'static, ()>>;
    let mut pt_attempts = 0u32;
    let entry = loop {
        pt_attempts += 1;
        match ptl_lock_leaf_entry(read_cr3(), cr2, phys_offset) {
            Some((g, e)) => {
                pt_guard = Some(g);
                break e;
            }
            None => {
                // Table changed under walk-then-lock (a sibling huge
                // promotion orphaned the PT: the re-walk then sees the
                // huge PMD) -- split and retry, bounded. A genuinely
                // missing intermediate is the pre-existing leaf-none.
                if pt_attempts < 8 && huge_pmd_cr3(read_cr3(), cr2).is_some() {
                    split_huge_at(read_cr3(), cr2, phys_offset);
                    continue;
                }
                crate::dprintln!("[cowfail] leaf-none cr2={:#x}", cr2);
                return CowOutcome::Failed;
            }
        }
    };

    let has_cow = entry.flags().contains(PageTableFlags::COW);
    let is_file_cache = entry.flags().contains(PageTableFlags::FILE_CACHE);

    // VMA lookup under mm-read (held above) + Mm.vmas lock — no
    // process.lock() on the fault path (Ferrite shape). The SAME lock
    // acquisition also snapshots every VMA overlapping
    // `[cr2-4096, cr2+8192)` into a small stack array for the
    // `[cowfail-dump]` evidence block below (collected unconditionally;
    // the scan replaces `find()`'s early exit -- bounded by the VMA
    // count, and only the dump formatting is rate-limited).
    let fault_mm = crate::tasks::fault_mm_arc();
    let mut cowfail_vmas: [CowfailVmaSnap; 16] = [CowfailVmaSnap::default(); 16];
    let mut cowfail_vma_len: usize = 0;
    let mut cowfail_vma_overflow: u64 = 0;
    let (is_writable_vma, is_map_shared) = match fault_mm.as_ref() {
        Some(mm) => {
            let vg = mm.vmas.lock();
            let mut writable = true;
            let mut shared = false;
            let vlo = cr2.saturating_sub(PAGE_SIZE);
            let vhi = cr2.saturating_add(2 * PAGE_SIZE);
            for v in &vg.vmas {
                if v.contains(cr2) {
                    writable = (v.prot & crate::memory::vma::PROT_WRITE) != 0;
                    shared = (v.flags & crate::memory::vma::MAP_SHARED) != 0;
                }
                if v.start < vhi && v.end > vlo {
                    if cowfail_vma_len < cowfail_vmas.len() {
                        let (kind_disc, kind_aux) = cowfail_vma_kind(v);
                        cowfail_vmas[cowfail_vma_len] = CowfailVmaSnap {
                            start: v.start,
                            end: v.end,
                            prot: v.prot,
                            flags: v.flags,
                            kind_disc,
                            kind_aux,
                        };
                        cowfail_vma_len += 1;
                    } else {
                        cowfail_vma_overflow += 1;
                    }
                }
            }
            (writable, shared)
        }
        None => (true, false),
    };
    // A write to a page whose covering VMA is not writable (e.g. after
    // `mprotect(PROT_READ)`) must SIGSEGV, not be COW-split into a writable
    // copy. Dropping this guard let a mprotect'd read-only page be flipped
    // writable in place, letting a child write where it should fault
    // (initrd/mprotect_fault_test.c).
    if !is_writable_vma {
        crate::dprintln!("[cowfail] vma-ro cr2={:#x} flags={:#x}", cr2, entry.flags().bits());
        // Full evidence dump (rate-limited): mprotect history + nearby
        // VMAs + guarded rip bytes. Ring key is the faulting Mm*, the
        // same key `sys_mprotect` records under (see ring comment).
        let mm_key = fault_mm
            .as_ref()
            .map_or(0, |mm| alloc::sync::Arc::as_ptr(mm) as u64);
        dump_cowfail_vma_ro(
            cr2,
            entry.flags().bits(),
            rip,
            mm_key,
            &cowfail_vmas[..cowfail_vma_len],
            cowfail_vma_overflow,
        );
        return CowOutcome::Failed;
    }
    if !has_cow {
        if is_file_cache {
            // RO cache page installed without COW (RX-snapshot alias, or
            // private mprotect stripped WRITABLE): fall through to the
            // copy branch below (is_file_cache forces it for private).
            if is_map_shared {
                crate::dprintln!("[cowfail] filecache-shared cr2={:#x} flags={:#x}", cr2, entry.flags().bits());
                return CowOutcome::Failed;
            }
        } else if is_map_shared {
            // Shared anon RO page under a writable VMA: flipping would
            // diverge per-process copies. SIGSEGV (shared pages are
            // installed writable; a RO one is genuinely protected).
            crate::dprintln!("[cowfail] shared-ro cr2={:#x} flags={:#x}", cr2, entry.flags().bits());
            return CowOutcome::Failed;
        } else if entry.is_present() {
            // Already a private frame (post-COW-break copy or anon),
            // currently RO under a writable VMA — e.g. a RELRO page
            // whose stores land after the PTE was read-protected while
            // the VMA stayed RW. Flip writable in place (Linux
            // do_wp_page for an owned copy); stores then proceed.
            entry.set_flags(PageTableFlags::WRITABLE);
            invlpg(cr2);
            return CowOutcome::Handled;
        }
        // !present private entry (COW clear-window sentinel, see the
        // copy branch): fall through so the copy branch snapshots the
        // kept address and installs a private copy. Flipping WRITABLE
        // on a not-present entry fault-loops into the anon demand
        // path and zero-fills the page.
    }
    let frame = entry.address().as_u64() >> 12;
    let is_zero_page = GLOBAL_ZERO_FRAME.lock().map_or(false, |zf| zf.0 >> 12 == frame);
    // MAP_SHARED pages must stay shared: flip writable in place so all writers
    // see each other's writes instead of splitting into private copies
    // (Wayland client render buffers are FILE_CACHE + MAP_SHARED).
    if entry.is_present()
        && (!is_file_cache || is_map_shared)
        && !is_zero_page
        && crate::memory::frame::page_refcount(frame) == 1
    {
        // Last owner (or shared buffer): flip writable in place, no copy.
        // COUNTED_SHARED must clear too: count just hit 0, so this PTE is
        // now the sole private reference. Leaving the bit set makes the
        // next fork add only +1 (already_counted) for two PTEs — the
        // first writer then flips the still-shared frame writable in
        // place and corrupts the sibling (COUNTED_SHARED desync).
        entry.set_flags(PageTableFlags::WRITABLE);
        entry.clear_flags(PageTableFlags::COW);
        invlpg(cr2);
        return CowOutcome::Handled;
    }

    // A !present entry with neither COW nor FILE_CACHE is not a COW
    // breaker sentinel (sentinels keep the old address and, except for
    // the FILE_CACHE copy form, the COW bit; demand placeholders keep
    // addr 0). Copying "the frame" would copy phys page 0 (low memory)
    // and install it writable -- reachable when this caller is the PF
    // handler's present-write fallback after demand dispatch already
    // declined the placeholder (e.g. alloc failure, or a hole VA under
    // a writable-default no-VMA scan). Fail the fault instead: SIGSEGV
    // is the correct answer for an unmapped placeholder.
    if !entry.is_present() && !has_cow && !is_file_cache {
        crate::dprintln!("[cowfail] non-sentinel-not-present cr2={:#x} flags={:#x}", cr2, entry.flags().bits());
        return CowOutcome::Failed;
    }

    // Copy branch (Ferrite stage-2 shape): snapshot the expected frame,
    // drop the leaf ptl across alloc+memcpy, then re-verify under
    // the lock before installing. The mm-read guard stays held across
    // the unlocked window, so the VA cannot be unmapped/remapped and
    // the source frame stays referenced by our (still-installed) PTE.
    // A sibling thread that breaks COW first simply wins: our recheck
    // sees a changed frame, we free the speculative copy, and the
    // resident private/writable entry is success (finish_fault).
    let expected_addr = entry.address();
    drop(pt_guard.take());

    let new_frame = match crate::memory::swap::alloc_one_or_reclaim() {
        Ok(f) => f,
        Err(_) => {
            let _ = crate::memory::oom::try_oom_kill();
            return CowOutcome::Failed;
        }
    };
    let src = (expected_addr + phys_offset).as_ptr::<u8>();
    let dst = (new_frame + phys_offset).as_mut_ptr::<u8>();
    unsafe {
        core::ptr::copy_nonoverlapping(src, dst, PAGE_SIZE as usize);
    }

    // Clear -> flush -> install (Linux wp_page_copy ptep_clear_flush):
    // remove the old translation from every TLB BEFORE the new RW
    // frame becomes visible, so no CPU can read the old frame via a
    // stale RO entry after the new frame is published to (the
    // faulting thread storing a pointer + flag pair through the new
    // frame while a sibling reads the old frame through its stale
    // RO entry is the exact torn-read shape behind pid6's arena
    // crashes and COW_CONC hangs). The cleared PTE keeps addr+flags
    // as a sentinel: sibling faults in the window take the copy
    // branch (flips are !present-guarded above) and copy the old
    // frame; the install loser frees its speculative copy in the
    // recheck below. mm-read stays held across the flush so no
    // unmap/remap interleaves; the leaf ptl is dropped across
    // it (shootdown ack IPIs need no ptl). The flush itself is
    // `cow_tlb_flush_after_clear`: local invlpg always, remote
    // shootdown only if another CPU is running this mm -- a
    // single-page COW break gets no mmu_gather amortization (see
    // the helper's doc for the batching decision).
    {
        if let Some((pt, e)) = ptl_lock_leaf_entry(read_cr3(), cr2, phys_offset) {
            if e.address() == expected_addr && e.is_present() {
                e.clear_flags(PageTableFlags::PRESENT);
            }
            drop(pt);
        }
    }
    let flush_complete = cow_tlb_flush_after_clear(cr2);

    let (install_guard, entry) = match ptl_lock_leaf_entry(read_cr3(), cr2, phys_offset) {
        Some(pair) => pair,
        None => {
            crate::dprintln!("[cowfail] recheck-none cr2={:#x}", cr2);
            FRAME_ALLOCATOR.lock().dealloc_pages(new_frame, 1);
            return CowOutcome::Failed;
        }
    };
    // Held (unnamed) until the install stores below complete.
    let _install_pt_guard = install_guard;
    if entry.address() != expected_addr
        || (has_cow && !entry.flags().contains(PageTableFlags::COW)) {
        // Changed under us: sibling COW break / demand reinstall, or a
        // sibling flipped the SAME frame writable in place (last-owner
        // branch clears COW without changing the address). Installing
        // our speculative copy then would discard any stores the sibling
        // already made through the flipped PTE. Free and report the
        // resident entry's state (writable-private = retry succeeds).
        FRAME_ALLOCATOR.lock().dealloc_pages(new_frame, 1);
        // NO put_page of the old frame here: threads share ONE PTE
        // per VA per mm, so the single PTE reference to the old
        // frame was already dropped by the winner's install (or is
        // still live via the flip-in-place the sibling made).
        // Putting again underflows the refcount (premature free /
        // wrapped count) — the loser frees only its speculative copy.
        return if entry.is_present()
            && entry.flags().contains(PageTableFlags::WRITABLE)
            && !entry.flags().contains(PageTableFlags::COW)
        {
            CowOutcome::Handled
        } else {
            crate::dprintln!(
                "[cowfail] loser cr2={:#x} addr={:#x} expected={:#x} flags={:#x}",
                cr2,
                entry.address().0,
                expected_addr.0,
                entry.flags().bits()
            );
            CowOutcome::Failed
        };
    }
    entry.set_address(new_frame);
    entry.set_flags(PageTableFlags::WRITABLE | PageTableFlags::PRESENT);
    entry.clear_flags(PageTableFlags::COW | PageTableFlags::FILE_CACHE);

    invlpg(cr2);
    // Release the leaf ptl and then the mm READ guard before the old-frame
    // epilogue: `writeback_file_page` takes the DSO locks and (for a dirty
    // page) can block in the backing node's write path, and a park under mm
    // is exactly the §16.16 violation. The new PTE is installed and the old
    // translation was flushed above, so the refcount drop needs neither
    // lock: the old frame's reference is ours, not the PTE's any more.
    drop(_install_pt_guard);
    drop(_mm_guard);
    // Drop the old frame's PTE reference now: the clear-flush above
    // removed every TLB translation to it (when it completed), so a
    // hit-zero free is safe immediately (no deferred-free window).
    //
    // On a frozen-target TIMEOUT-PROCEED the flush is incomplete: H4
    // says never free (or write back) under a possibly-stale entry.
    // A core that resumes still holding the old RO translation can
    // store into the old frame; those stores are lost regardless (the
    // frame will never be handed out again) but a writeback racing
    // them would read a torn page and push it to the file. So the
    // whole epilogue -- writeback and put -- runs only when the flush
    // completed; otherwise the PTE reference and the frame are leaked
    // deliberately (coherence audit F9).
    if flush_complete {
        // Cache pages write back first (shared-dirty only, inside helper).
        if is_file_cache {
            crate::memory::filemmap::writeback_file_page(frame, false);
        }
        if cow_put_page(frame) {
            FRAME_ALLOCATOR.lock().dealloc_pages(PhysAddr(frame << 12), 1);
        }
    } else {
        crate::dprintln!(
            "[cow] flush incomplete cr2={:#x}: leaking old frame {:#x} (pfn={}) after TLB shootdown timeout (timeouts={})",
            cr2,
            frame << 12,
            frame,
            crate::smp::TLB_SHOOTDOWN_TIMEOUTS.load(Ordering::Relaxed)
        );
    }
    CowOutcome::Handled
}

pub fn invlpg(addr: u64) {
    Current::flush_page(VirtAddr(addr));
}

/// Marks the (present) leaf page at `addr` as COW in place: clears WRITABLE,
/// sets COW, so a later write fault invokes `cow_write_fault`.
///
/// Refcount note: the PTE's reference was already counted when the
/// page was installed (unified PageMeta.refcount counts every PTE),
/// so marking COW owes no extra count -- unlike the old COW_COUNTS
/// scheme, where this owed +1 and its absence underflowed at exec
/// teardown.
pub fn mark_cow(cr2: u64, phys_offset: u64) {
    if let Some(entry) = leaf_entry_current(VirtAddr::new(cr2), phys_offset) {
        // SAFETY: leaf slot via HHDM walk, repr(transparent) u64; callers
        // hold mm READ (file fault dispatch) or own the fresh AS (loader),
        // so the slot outlives the loop.
        //
        // CAS rather than the former plain clear/set stores: plain RMWs
        // race a sibling COW breaker's phase-3 plain stores -- a mark_cow
        // load taken before the breaker install and stored after it
        // resurrects the old (cache) frame over the installed private
        // copy, after the breaker already put_page'd the old frame
        // (dangling PTE ref -> teardown underflow frees a live cache
        // frame). Classifying on every retry makes each interleaving
        // benign: pre-install landing sets COW on the shared frame the
        // breaker then copies; post-install landing re-marks the private
        // copy RO|COW (next write flips it back in place, refcount==1);
        // a breaker store between our load and CAS fails the CAS, never
        // the reverse resurrection. !present (breaker sentinel) needs no
        // marking: the installer owns the final flags.
        let slot: &AtomicU64 =
            unsafe { &*(core::ptr::addr_of_mut!(*entry) as *const AtomicU64) };
        let clear_bits = PageTableFlags::WRITABLE.bits();
        let set_bits = PageTableFlags::COW.bits();
        for _ in 0..4096 {
            let obs = slot.load(Ordering::Acquire);
            if obs & PageTableFlags::PRESENT.bits() == 0 {
                return;
            }
            let new = (obs & !clear_bits) | set_bits;
            if new == obs {
                return;
            }
            if slot
                .compare_exchange(obs, new, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                invlpg(cr2);
                return;
            }
            core::hint::spin_loop();
        }
    }
}

/// Returns true if the range [ptr, ptr+len) lies entirely in user space.
pub fn is_user_range(ptr: u64, len: usize) -> bool {
    let end = match ptr.checked_add(len as u64) {
        Some(end) => end,
        None => return false,
    };
    ptr < shared::memory::address::USER_ADDR_LIMIT
        && end <= shared::memory::address::USER_ADDR_LIMIT
}

pub fn user_page_flags_cr3(cr3: PhysAddr, addr: u64) -> Option<PageTableFlags> {
    if let Some((_, flags)) = huge_pmd_cr3(cr3, addr) {
        return if flags.bits() != 0 { Some(flags) } else { None };
    }
    leaf_entry_cr3(cr3, VirtAddr(addr))
        .map(|e| e.flags())
        .filter(|f| f.bits() != 0)
}

/// Copy `[ptr, ptr + buf.len())` out of the address space rooted at `cr3`
/// (the tracee's, for PTRACE_PEEKTEXT/PEEKDATA) into `buf`. Walks that
/// address space's own page tables via the HHDM direct map, so the current
/// CR3 is never touched. Returns false on any unmapped page.
pub fn read_user_mem_cr3(cr3: PhysAddr, ptr: u64, buf: &mut [u8]) -> bool {
    if !is_user_range(ptr, buf.len()) || buf.len() == 0 {
        return buf.len() == 0;
    }
    let mut off = 0usize;
    while off < buf.len() {
        let addr = ptr + off as u64;
        if let Some((base, flags)) = huge_pmd_cr3(cr3, addr) {
            if !flags.contains(PageTableFlags::PRESENT)
                || !flags.contains(PageTableFlags::USER)
            {
                return false;
            }
            let in_huge = (addr & (HUGE_SIZE - 1)) as usize;
            let chunk = core::cmp::min(HUGE_SIZE as usize - in_huge, buf.len() - off);
            unsafe {
                core::ptr::copy_nonoverlapping(
                    (base.0 + HHDM_BASE.0 + in_huge as u64) as *const u8,
                    buf.as_mut_ptr().add(off),
                    chunk,
                );
            }
            off += chunk;
            continue;
        }
        let entry = match leaf_entry_cr3(cr3, VirtAddr(addr)) {
            Some(e) => e,
            None => return false,
        };
        let flags = entry.flags();
        if !flags.contains(PageTableFlags::PRESENT) || !flags.contains(PageTableFlags::USER) {
            return false;
        }
        let page_base = entry.address().as_u64() + HHDM_BASE.0;
        let in_page = (addr & (PAGE_SIZE - 1)) as usize;
        let chunk = core::cmp::min(PAGE_SIZE as usize - in_page, buf.len() - off);
        unsafe {
            core::ptr::copy_nonoverlapping(
                (page_base + in_page as u64) as *const u8,
                buf.as_mut_ptr().add(off),
                chunk,
            );
        }
        off += chunk;
    }
    true
}

/// Copy `buf` into `[ptr, ptr + buf.len())` of the address space rooted at
/// `cr3` (PTRACE_POKETEXT/POKEDATA). Same foreign-walk as read_user_mem_cr3.
/// Returns false on any unmapped or read-only page (COW pages are made
/// writable in place; the tracee is stopped so there is no concurrent owner).
pub fn write_user_mem_cr3(cr3: PhysAddr, ptr: u64, buf: &[u8]) -> bool {
    if !is_user_range(ptr, buf.len()) || buf.len() == 0 {
        return buf.len() == 0;
    }
    let mut off = 0usize;
    while off < buf.len() {
        let addr = ptr + off as u64;
        if let Some((base, flags)) = huge_pmd_cr3(cr3, addr) {
            // Huge entries are never COW in the current subset: a
            // writable PMD is written in place, anything else fails.
            if !flags.contains(PageTableFlags::PRESENT)
                || !flags.contains(PageTableFlags::USER)
                || !flags.contains(PageTableFlags::WRITABLE)
            {
                return false;
            }
            let in_huge = (addr & (HUGE_SIZE - 1)) as usize;
            let chunk = core::cmp::min(HUGE_SIZE as usize - in_huge, buf.len() - off);
            unsafe {
                core::ptr::copy_nonoverlapping(
                    buf.as_ptr().add(off),
                    (base.0 + HHDM_BASE.0 + in_huge as u64) as *mut u8,
                    chunk,
                );
            }
            off += chunk;
            continue;
        }
        let entry = match leaf_entry_cr3(cr3, VirtAddr(addr)) {
            Some(e) => e,
            None => return false,
        };
        let mut flags = entry.flags();
        if !flags.contains(PageTableFlags::PRESENT) || !flags.contains(PageTableFlags::USER) {
            return false;
        }
        if flags.contains(PageTableFlags::COW) && !flags.contains(PageTableFlags::WRITABLE) {
            // Break COW in place (pre-existing ptrace-poke semantics:
            // the shared frame is written through; a private copy is
            // future work). Update the local flags copy too — the stale
            // copy previously made this branch return false anyway.
            entry.set_flags(PageTableFlags::WRITABLE);
            entry.clear_flags(PageTableFlags::COW);
            flags |= PageTableFlags::WRITABLE;
            flags.remove(PageTableFlags::COW);
        }
        if !flags.contains(PageTableFlags::WRITABLE) {
            return false;
        }
        let page_base = entry.address().as_u64() + HHDM_BASE.0;
        let in_page = (addr & (PAGE_SIZE - 1)) as usize;
        let chunk = core::cmp::min(PAGE_SIZE as usize - in_page, buf.len() - off);
        unsafe {
            core::ptr::copy_nonoverlapping(
                buf.as_ptr().add(off),
                (page_base + in_page as u64) as *mut u8,
                chunk,
            );
        }
        off += chunk;
    }
    true
}

fn user_page_flags(addr: u64) -> Option<PageTableFlags> {
    // Fault-stash process first: kernel workers (io_uring) run on the
    // dummy kernel process while servicing another process's mm — the
    // stash (set by fault_stash_set_process) names the real owner.
    // try_lock only (caller may hold CPUS/process locks); None falls
    // through to the current-thread path below.
    if let Some(p) = crate::tasks::fault_process() {
        if let Some(g) = p.try_lock() {
            return user_page_flags_cr3(g.cr3, addr);
        }
    }
    // Use current process CR3 when available; read_cr3() may be KERNEL_CR3
    // in idle or interrupt context where user_pages_mapped is called.
    // Use try_lock to avoid deadlock when validate_user_range is called
    // while process.lock or CPUS is already held (e.g., from timer_tick/deliver_pending).
    let cpu_id = crate::smp::current_cpu_id();
    let cr3 = if let Some(cpu) = crate::smp::CPUS[cpu_id as usize].try_lock() {
        if let Some(t) = cpu.as_ref().and_then(|c| c.current.as_ref()) {
            let proc = t.lock().process.clone();
            if let Some(p) = proc.try_lock() {
                p.cr3
            } else {
                read_cr3()
            }
        } else {
            read_cr3()
        }
    } else {
        read_cr3()
    };
    user_page_flags_cr3(cr3, addr)
}

/// Ensures a user range is mapped with the requested access before the kernel
/// dereferences it. Demand-paged and COW pages are resolved explicitly so an
/// invalid userspace pointer is reported as `EFAULT`, not a kernel page fault.
pub fn validate_user_range(ptr: u64, len: usize, write: bool) -> bool {
    if !is_user_range(ptr, len) {
        return false;
    }
    if len == 0 {
        return true;
    }

    let end = ptr + len as u64 - 1;
    let mut page = ptr & !(PAGE_SIZE - 1);
    let last_page = end & !(PAGE_SIZE - 1);
    loop {
        let mut flags = match user_page_flags(page) {
            Some(flags) => flags,
            None => {
                let stack_handled = stack_demand_fault(None, page, HHDM_BASE.0);
                if stack_handled {
                    match user_page_flags(page) {
                        Some(f) => f,
                        None => return false,
                    }
                } else {
                    match crate::memory::filemmap::dispatch_demand_fault(None, page, write) {
                        crate::memory::filemmap::DispatchRes::Handled => {}
                        crate::memory::filemmap::DispatchRes::Failed => return false,
                        crate::memory::filemmap::DispatchRes::NotFile => {
                            if !demand_paging_fault_ext(None, page, write, HHDM_BASE.0) {
                                return false;
                            }
                        }
                    }
                    match user_page_flags(page) {
                        Some(f) => f,
                        None => return false,
                    }
                }
            }
        };

        if flags.contains(PageTableFlags::DEMAND_PAGING) {
            let handled = match crate::memory::filemmap::dispatch_demand_fault(None, page, write) {
                crate::memory::filemmap::DispatchRes::Handled => true,
                crate::memory::filemmap::DispatchRes::Failed => false,
                crate::memory::filemmap::DispatchRes::NotFile => {
                    demand_paging_fault(page, HHDM_BASE.0)
                }
            };
            if !handled {
                return false;
            }
            flags = match user_page_flags(page) {
                Some(flags) => flags,
                None => return false,
            };
        }

        if write && flags.contains(PageTableFlags::COW) {
            match cow_write_fault(page, HHDM_BASE.0, 0) {
                CowOutcome::Failed => return false,
                CowOutcome::Handled => {}
            }
            flags = match user_page_flags(page) {
                Some(flags) => flags,
                None => return false,
            };
        }

        if !flags.contains(PageTableFlags::PRESENT)
            || !flags.contains(PageTableFlags::USER)
            || (write && !flags.contains(PageTableFlags::WRITABLE))
        {
            return false;
        }

        if page == last_page {
            return true;
        }
        page += PAGE_SIZE;
    }
}

pub fn validate_user_read_range(ptr: u64, len: usize) -> bool {
    validate_user_range(ptr, len, false)
}

/// Non-faulting check: true iff every page of `[ptr, ptr+len)` is already
/// PRESENT+USER (and WRITABLE when `write`) in the current page tables.
/// Unlike `validate_user_range` this never demand-faults, so it is safe to
/// call while holding CPUS/SCHEDULER (deliver_pending).
pub fn user_pages_mapped(ptr: u64, len: usize, write: bool) -> bool {
    if !is_user_range(ptr, len) || len == 0 {
        return len == 0;
    }
    let end = ptr + len as u64 - 1;
    let mut page = ptr & !(PAGE_SIZE - 1);
    let last_page = end & !(PAGE_SIZE - 1);
    loop {
        match user_page_flags(page) {
            Some(flags)
                if flags.contains(PageTableFlags::PRESENT)
                    && flags.contains(PageTableFlags::USER)
                    && (!write || flags.contains(PageTableFlags::WRITABLE)) => {}
            _ => return false,
        }
        if page == last_page {
            return true;
        }
        page += PAGE_SIZE;
    }
}

pub fn user_pages_mapped_cr3(cr3: PhysAddr, ptr: u64, len: usize, write: bool) -> bool {
    if !is_user_range(ptr, len) || len == 0 {
        return len == 0;
    }
    let end = ptr + len as u64 - 1;
    let mut page = ptr & !(PAGE_SIZE - 1);
    let last_page = end & !(PAGE_SIZE - 1);
    loop {
        match user_page_flags_cr3(cr3, page) {
            Some(flags)
                if flags.contains(PageTableFlags::PRESENT)
                    && flags.contains(PageTableFlags::USER)
                    && (!write || flags.contains(PageTableFlags::WRITABLE)) => {}
            _ => return false,
        }
        if page == last_page {
            return true;
        }
        page += PAGE_SIZE;
    }
}

pub fn validate_user_write_range(ptr: u64, len: usize) -> bool {
    validate_user_range(ptr, len, true)
}

pub fn read_user_cstring(ptr: u64) -> Option<String> {
    if ptr == 0 || !is_user_range(ptr, 1) {
        return None;
    }
    // Chunked fixup copies (demand variant: mmapable-but-unmapped
    // pages fault in via the PF handler, as the old per-byte reads did).
    let mut bytes = Vec::new();
    let mut addr = ptr;
    while (addr - ptr) < PAGE_SIZE as u64 {
        let to_page_end = (addr & !(PAGE_SIZE - 1)) + PAGE_SIZE;
        let remaining = (PAGE_SIZE as usize) - bytes.len();
        let want = ((to_page_end - addr) as usize).min(remaining).min(256);
        let mut buf = [0u8; 256];
        let n = crate::memory::uaccess::copy_from_user_partial(&mut buf[..want], addr).ok()?;
        match buf[..n].iter().position(|&b| b == 0) {
            Some(z) => {
                bytes.extend_from_slice(&buf[..z]);
                break;
            }
            None => {
                bytes.extend_from_slice(&buf[..n]);
                addr += n as u64;
            }
        }
    }
    String::from_utf8(bytes).ok()
}

pub fn read_user_string_array(ptr: u64) -> Option<Vec<String>> {
    let mut out = Vec::new();
    for i in 0..256 {
        let sptr = crate::memory::uaccess::read::<u64>(ptr.checked_add(i * 8)?).ok()?;
        if sptr == 0 {
            break;
        }
        out.push(read_user_cstring(sptr)?);
    }
    Some(out)
}

/// Linux `stack_guard_gap` default (256 pages = 1 MiB): the maximum
/// distance a fault may sit below a growable stack VMA's start and
/// still extend the VMA downward. It is also the fixed growth cap
/// when RLIMIT_STACK cannot be read.
const STACK_GUARD_GAP: u64 = 256 * PAGE_SIZE;
/// Growth budget for a MAP_GROWSDOWN anonymous VMA (pre-existing rule).
const GROWSDOWN_BUDGET: u64 = 8 * 1024 * 1024;

/// Stack-VMA guard-gap growth eligibility (Linux
/// `expand_stack_downwards`): `cr2` lies below a `VmaKind::Stack` VMA's
/// start by at most `STACK_GUARD_GAP`, the stack is writable, the new
/// extent still fits the soft RLIMIT_STACK (`stack_rlim`; RLIM_INFINITY
/// skips the check), and no other VMA occupies the gap the VMA would
/// grow into. Returns the VMA's current start.
fn stack_grow_candidate(
    vmas: &[crate::memory::vma::Vma],
    cr2: u64,
    page_vaddr: u64,
    stack_rlim: u64,
) -> Option<u64> {
    if page_vaddr == 0 {
        return None; // never grow over the NULL page
    }
    for v in vmas {
        if v.kind != crate::memory::vma::VmaKind::Stack || cr2 >= v.start {
            continue;
        }
        if v.start - page_vaddr > STACK_GUARD_GAP {
            continue;
        }
        if v.prot & crate::memory::vma::PROT_WRITE == 0 {
            continue;
        }
        // RLIMIT_STACK bounds the stack from its top (v.end), exactly
        // like Linux's `vma->vm_end - address > rlimit(RLIMIT_STACK)`.
        if stack_rlim != crate::tasks::RLIM_INFINITY
            && v.end.saturating_sub(page_vaddr) > stack_rlim
        {
            continue;
        }
        // The whole [page_vaddr, v.start) gap must be free: a mapping in
        // it (or a VMA covering cr2 itself) makes this an ordinary fault
        // for that mapping, not stack growth.
        if vmas
            .iter()
            .any(|o| !core::ptr::eq(o, v) && o.end > page_vaddr && o.start < v.start)
        {
            continue;
        }
        return Some(v.start);
    }
    None
}

/// Dynamically expands the user stack on demand when a page fault occurs in a Stack VMA.
pub fn stack_demand_fault(
    mm_opt: Option<&Arc<crate::memory::vma::Mm>>,
    cr2: u64,
    phys_offset: u64,
) -> bool {
    let mm_arc = fault_mm_lock_arc();
    let _mm_guard = mm_arc.as_ref().map(|l| l.read());
    let owned;
    let mm: &Arc<crate::memory::vma::Mm> = match mm_opt {
        Some(m) => m,
        None => match crate::tasks::fault_mm_arc() {
            Some(m) => {
                owned = m;
                &owned
            }
            None => return false,
        },
    };
    let page_vaddr = align_down(cr2, PAGE_SIZE);
    // Soft RLIMIT_STACK for the guard-gap bound. `try_lock`, never a
    // blocking lock: a fault can be taken inside a `process.lock()`
    // region (with_current_process), where a blocking re-lock is a
    // same-CPU deadlock. Contended/unavailable falls back to
    // RLIM_INFINITY, leaving STACK_GUARD_GAP as the fixed cap.
    let stack_rlim = crate::tasks::fault_process()
        .and_then(|p| {
            p.try_lock()
                .map(|g| g.rlimits[crate::tasks::RLIMIT_STACK].rlim_cur)
        })
        .unwrap_or(crate::tasks::RLIM_INFINITY);
    // Main-thread stack VMA containing cr2, a MAP_GROWSDOWN anon VMA
    // just above cr2 (within an 8 MiB growth budget), or a Stack VMA
    // within the guard-gap region below its start (Linux expand_stack):
    // each of the latter two extends the VMA start down to the faulted
    // page on success. VMA reads take only Mm.vmas (mm-read held above
    // excludes mutators).
    let mut grow_old_start: Option<(u64, u64)> = None;
    let is_stack_vma = {
        let g = mm.vmas.lock();
        if g.vmas
            .iter()
            .find(|v| v.contains(cr2))
            .map_or(false, |v| v.kind == crate::memory::vma::VmaKind::Stack)
        {
            true
        } else {
            // VMAs are sorted and disjoint. Only entries above cr2 can
            // be growth candidates; stop scanning once the start is
            // beyond both budgets. Avoids a full scan per anon fault.
            let pos = g.vmas.partition_point(|v| v.start <= cr2);
            let above = &g.vmas[pos..];
            let mut found = false;
            for v in above {
                if v.start - cr2 > GROWSDOWN_BUDGET
                    && v.start.saturating_sub(page_vaddr) > STACK_GUARD_GAP
                {
                    break;
                }
                if v.kind == crate::memory::vma::VmaKind::Anonymous
                    && v.flags & crate::memory::vma::MAP_GROWSDOWN != 0
                    && cr2 < v.start
                    && v.start - cr2 <= GROWSDOWN_BUDGET
                {
                    grow_old_start = Some((v.start, page_vaddr));
                    found = true;
                    break;
                }
            }
            if found {
                true
            } else if let Some(old_start) =
                stack_grow_candidate(above, cr2, page_vaddr, stack_rlim)
            {
                grow_old_start = Some((old_start, page_vaddr));
                true
            } else {
                false
            }
        }
    };
    if !is_stack_vma {
        return false;
    }

    let new_frame = match crate::memory::swap::alloc_one_or_reclaim() {
        Ok(f) => f,
        Err(_) => {
            let _ = crate::memory::oom::try_oom_kill();
            return false;
        }
    };
    let mut allocator = FRAME_ALLOCATOR.lock();

    let dst = (new_frame + phys_offset).as_mut_ptr::<u8>();
    unsafe {
        write_bytes(dst, 0, PAGE_SIZE as usize);
    }

    // Sentinel-aware install. The former plain `map_range` overwrote a
    // COW-breaker sentinel wholesale (`map_4k` replaces any !present
    // entry): reachable directly when the PF handler's sentinel write
    // routing falls through to demand dispatch after `cow_write_fault`
    // returns Failed (loser/alloc-fail) with the sibling breaker still
    // mid clear-flush window, and via the PF-check -> install TOCTOU.
    // The VA's inherited stack contents were replaced by a zero page
    // and the breaker then lost its install race. When the leaf exists,
    // classify-and-CAS it (present/sentinel = resident, retry re-faults
    // into the breaker on the next pass, mirroring the
    // `demand_paging_fault_with_source` fallback); the leaf-absent
    // `map_range` path below cannot see a sentinel (no PT, no leaf).
    let mut installed = false;
    let mut resident = false;
    if let Some(entry) = leaf_entry_current(VirtAddr(page_vaddr), phys_offset) {
        // SAFETY: as in `demand_paging_fault_use_frame` (HHDM-walked
        // slot; mm READ held above keeps the slot valid).
        let slot: &AtomicU64 =
            unsafe { &*(core::ptr::addr_of_mut!(*entry) as *const AtomicU64) };
        let present_bit = PageTableFlags::PRESENT.bits();
        let demand_bit = PageTableFlags::DEMAND_PAGING.bits();
        let cow_bit = PageTableFlags::COW.bits();
        let addr_mask = PageTableEntry::ADDRESS_MASK;
        let set_bits = (PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::USER)
            .bits()
            & PageTableEntry::VALID_HARDWARE_BITS;
        for _ in 0..4096 {
            let obs = slot.load(Ordering::Acquire);
            if obs & present_bit != 0 {
                resident = true;
                break;
            }
            if obs & cow_bit != 0 || (obs & addr_mask != 0 && obs & demand_bit == 0) {
                // Breaker sentinel (COW form, or the no-COW copy form
                // keeping its frame address): never overwrite.
                resident = true;
                break;
            }
            let new = (obs & !(addr_mask | PageTableEntry::RESERVED_BITS | demand_bit))
                | (new_frame.0 & addr_mask)
                | set_bits;
            if slot
                .compare_exchange(obs, new, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                installed = true;
                break;
            }
            core::hint::spin_loop();
        }
        if !installed && !resident {
            // Budget exhausted on CAS contention: report resident so
            // the instruction retry reclassifies, never force a store.
            resident = true;
        }
    } else {
        let mut mapper = mapper_for(read_cr3());
        let flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::USER;
        installed = mapper
            .map_range(
                &mut *allocator,
                VirtAddr(page_vaddr),
                new_frame,
                PAGE_SIZE as usize,
                flags,
            )
            .is_ok();
    }
    if installed || resident {
        if installed {
            invlpg(cr2);
        } else {
            allocator.dealloc_pages(new_frame, 1);
            invlpg(cr2);
        }
        invlpg(cr2);
        // FRAME_ALLOCATOR is dead from here (install done, loser frame
        // already returned above): drop it before taking Mm.vmas.
        // Every other vmas->FRAME site drops the VMA guard first
        // (mem.rs/filemmap.rs); holding FRAME across vmas.lock()
        // would be the sole FRAME->vmas inversion of that order.
        drop(allocator);
        if let Some((old_start, new_start)) = grow_old_start {
            // Best-effort VMA-start lowering only: the page is already
            // installed. Brief Mm.vmas lock (µs list scan); a later fault
            // re-enters via the budgets above if missed. `min` keeps a
            // concurrent fault's deeper extension instead of undoing it;
            // only growth can have moved the start (mutators need
            // mm-write, excluded by the read hold), so `start <= old_start
            // < end` identifies the same VMA.
            let mut g = mm.vmas.lock();
            if let Some(v) = g.vmas.iter_mut().find(|v| {
                matches!(
                    v.kind,
                    crate::memory::vma::VmaKind::Stack | crate::memory::vma::VmaKind::Anonymous
                ) && v.start <= old_start
                    && v.end > old_start
            }) {
                v.start = v.start.min(new_start);
            }
        }
        true
    } else {
        allocator.dealloc_pages(new_frame, 1);
        false
    }
}

/// Bounded try_lock for fault-path VMA snapshots: contention from
/// sibling threads faulting concurrently releases in microseconds,
/// while a same-CPU holder (resume_with_signals window) never will
/// — the budget distinguishes the two without deadlocking.
#[allow(dead_code)]
pub(crate) fn try_lock_spin<T>(
    lock: &SpinLock<T>,
) -> Option<crate::sync::spinlock::SpinLockGuard<'_, T>> {
    for _ in 0..100_000 {
        if let Some(g) = lock.try_lock() {
            return Some(g);
        }
        core::hint::spin_loop();
    }
    None
}

pub fn demand_paging_fault_ext(
    mm_opt: Option<&Arc<crate::memory::vma::Mm>>,
    cr2: u64,
    is_write: bool,
    phys_offset: u64,
) -> bool {
    // Backing-kind gate FIRST, with a blocking process lock dropped
    // before FRAME_ALLOCATOR is taken below: file-backed VMAs must
    // never receive the anonymous zero-page install (that silently
    // maps zeros over file data). The process is the caller's
    // captured Arc (page-fault handler) or resolved once here —
    // never re-resolved per branch, so a mid-handler preemption
    // cannot switch address spaces under us. The zero-page installs
    // additionally require a covering VMA in that same snapshot:
    // no VMA means SIGSEGV, not a silent zero page.
    let owned;
    let mm: &Arc<crate::memory::vma::Mm> = match mm_opt {
        Some(m) => m,
        None => match crate::tasks::fault_mm_arc() {
            Some(m) => {
                owned = m;
                &owned
            }
            None => return false,
        },
    };
    // mm-read FIRST (before the backing snapshot): with every VMA
    // mutator under mm-write, the snapshot below is stable for the
    // whole install — no proc.lock() involvement at all. The handler's
    // stack path runs before this one, so signal-frame stack faults
    // are unaffected.
    let mm_arc = fault_mm_lock_arc();
    let _mm_guard = mm_arc.as_ref().map(|l| l.read());
    let (is_file_backed, has_covering, covering_prot) = {
        let g = mm.vmas.lock();
        let vma = g.find(cr2);
        (
            matches!(
                vma.map(|v| &v.kind),
                Some(crate::memory::vma::VmaKind::File { .. })
                    | Some(crate::memory::vma::VmaKind::MappedFile { .. })
            ),
            vma.is_some(),
            vma.map(|v| v.prot).unwrap_or(0),
        )
    };
    if covering_prot == 0 {
        // PROT_NONE: no access is permitted; fail so the handler
        // delivers SIGSEGV (Linux behaviour).
        return false;
    }
    if is_file_backed {
        return false;
    }
    // mm-read already held (acquired before the snapshot above).
    // Lock FRAME_ALLOCATOR only after the mm-read (see interrupts.rs):
    // the mm wait enables interrupts and may preempt this CPU.
    let mut alloc_guard = FRAME_ALLOCATOR.lock();
    let allocator = &mut *alloc_guard;
    if !is_write && has_covering {
        if let Some(zero_frame) = get_or_init_zero_frame(allocator) {
            let pml4_phys = read_cr3();
            if let Some(entry) = leaf_entry_current(VirtAddr(cr2), phys_offset) {
                // CAS install, classified on every retry (mirrors
                // `demand_paging_fault_with_source`). The former plain
                // stores under FRAME_ALLOCATOR raced two lock-free
                // writers: a sibling demand-CAS installer (this store
                // landing after its CAS overwrote the real frame with
                // the zero page -- sibling writes through the installed
                // frame were silently lost) and a sibling COW breaker
                // (a !present sentinel satisfies `!entry.is_present()`
                // and was zero-clobbered -- the reader then saw zeros
                // instead of the fork-inherited frame contents, and the
                // breaker lost its install race). FRAME_ALLOCATOR does
                // not exclude either writer: both hold it only to
                // allocate, never across their leaf stores.
                // SAFETY: as in `demand_paging_fault_use_frame`
                // (mm READ held across this dispatch).
                let slot: &AtomicU64 =
                    unsafe { &*(core::ptr::addr_of_mut!(*entry) as *const AtomicU64) };
                let present_bit = PageTableFlags::PRESENT.bits();
                let demand_bit = PageTableFlags::DEMAND_PAGING.bits();
                let cow_bit = PageTableFlags::COW.bits();
                let writable_bit = PageTableFlags::WRITABLE.bits();
                let addr_mask = PageTableEntry::ADDRESS_MASK;
                let zero_addr = zero_frame.0 & addr_mask;
                let mut sentinel_tries = 0u32;
                let mut total_tries = 0u32;
                loop {
                    total_tries += 1;
                    if total_tries > 16384 {
                        // CAS-contention bound (mirrors the 4096 budgets
                        // in the sibling installers): classify the fresh
                        // word and stop -- resident/sentinel reports
                        // success for a retry, a still-placeholder word
                        // fails so the caller's next pass reclassifies.
                        // Never fall through to the map_4k fallback on
                        // an unclassified leaf.
                        let obs = slot.load(Ordering::Acquire);
                        invlpg(cr2);
                        return obs & present_bit != 0
                            || obs & cow_bit != 0
                            || (obs & addr_mask != 0 && obs & demand_bit == 0);
                    }
                    let obs = slot.load(Ordering::Acquire);
                    if obs & present_bit != 0 {
                        // A sibling fault already installed a real frame
                        // (finish_fault already-present semantics): the
                        // read succeeds on the resident frame.
                        invlpg(cr2);
                        return true;
                    }
                    if obs & cow_bit != 0 || (obs & addr_mask != 0 && obs & demand_bit == 0) {
                        // COW-breaker sentinel (COW form or no-COW copy
                        // form keeping its frame): never overwrite.
                        // Spin interrupt-on slices bounded, then report
                        // resident so the retry re-faults through the
                        // PF sentinel routing into the breaker.
                        sentinel_tries += 1;
                        if sentinel_tries > 4096 {
                            invlpg(cr2);
                            return true;
                        }
                        sentinel_spin_slice();
                        continue;
                    }
                    // Genuine demand placeholder / empty leaf.
                    let new = (obs
                        & !(addr_mask
                            | PageTableEntry::RESERVED_BITS
                            | demand_bit
                            | writable_bit))
                        | zero_addr
                        | (PageTableFlags::PRESENT
                            | PageTableFlags::USER
                            | PageTableFlags::COW)
                            .bits();
                    if slot
                        .compare_exchange(obs, new, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                    {
                        crate::memory::frame::page_ref_add(zero_frame.0 >> 12, 1);
                        invlpg(cr2);
                        return true;
                    }
                    core::hint::spin_loop();
                }
            }

            // A sibling write fault may have installed a huge PMD
            // since the leaf check above (leaf_entry_current is None
            // over a huge PMD): the zeroed block is resident and the
            // read succeeds on it. Never reach map_4k over a huge PMD
            // — its walk would dereference user data as a page table.
            if huge_pmd_cr3(pml4_phys, cr2).is_some() {
                invlpg(cr2);
                return true;
            }
            let mut mapper = mapper_for(pml4_phys);
            let flags = PageTableFlags::PRESENT | PageTableFlags::USER | PageTableFlags::COW;
            crate::memory::frame::page_ref_add(zero_frame.0 >> 12, 1);
            if mapper.map_4k(allocator, VirtAddr(cr2), zero_frame, flags).is_ok() {
                invlpg(cr2);
                return true;
            }
            crate::memory::frame::page_ref_sub(zero_frame.0 >> 12);
        }
    }

    drop(alloc_guard);
    demand_paging_fault_with_source(Some(mm), cr2, phys_offset, None)
}

pub fn demand_paging_fault(
    cr2: u64,
    phys_offset: u64,
) -> bool {
    demand_paging_fault_ext(None, cr2, true, phys_offset)
}

/// Allocates a frame for `cr2`, zero-filling it and optionally copying `fill`
/// bytes (up to a page) from a file into it. Returns true on success.
pub fn demand_paging_fault_with_source(
    mm_opt: Option<&Arc<crate::memory::vma::Mm>>,
    cr2: u64,
    phys_offset: u64,
    fill: Option<&[u8]>,
) -> bool {
    // Anon (no-fill) installs must not land on file-backed VMAs or
    // outside any VMA: snapshot backing under Mm.vmas (callers hold
    // mm-read — demand_paging_fault_ext acquires it before calling).
    // fill=Some means the filemmap caller already snapshot-verified
    // the VMA before reading the page, so it is trusted here.
    let mut huge_eligible = false;
    // The snapshot Arc that proved eligibility, kept alive for the
    // `huge_tables_consistent` re-check at the promotion site below
    // (the snapshot block's local refs die at its closing brace).
    let mut huge_mm: Option<Arc<crate::memory::vma::Mm>> = None;
    if fill.is_none() {
        let owned;
        let mm: &Arc<crate::memory::vma::Mm> = match mm_opt {
            Some(m) => m,
            None => match crate::tasks::fault_mm_arc() {
                Some(m) => {
                    owned = m;
                    &owned
                }
                None => return false,
            },
        };
        let backed = {
            let g = mm.vmas.lock();
            match g.find(cr2) {
                Some(vma)
                    if matches!(
                        &vma.kind,
                        crate::memory::vma::VmaKind::File { .. }
                            | crate::memory::vma::VmaKind::MappedFile { .. }
                    ) =>
                {
                    return false;
                }
                Some(vma) => {
                    huge_eligible = vma.huge_chunk_eligible(cr2);
                    if huge_eligible {
                        huge_mm = Some(mm.clone());
                    }
                    vma.prot != 0
                }
                None => false,
            }
        };
        if !backed {
            return false;
        }
    }
    // 2 MiB huge attempt (anon write faults only; see the huge section
    // header for the subset). Decline on any doubt -> the unchanged 4K
    // demand install below runs. `THP_ENABLED` is the master gate; the
    // consistency guard re-validates that the eligibility snapshot's
    // mm is still the live process mm for the CR3 the promotion walk
    // will use, closing the execve morph window described on
    // `huge_tables_consistent` (same synchronous fault handling, so
    // no morph can interpose on this thread between check and walk;
    // siblings are purged before the morph and would snapshot the
    // same stale mirror, which the guard likewise declines).
    if huge_eligible
        && THP_ENABLED
        && huge_mm
            .as_ref()
            .map_or(false, |mm| huge_tables_consistent(mm))
        && matches!(
            try_huge_anon_install(cr2, phys_offset),
            HugeOutcome::Handled
        )
    {
        return true;
    }
    let pml4_phys = read_cr3();
    // Installs race finish_fault-style: the demand-leaf path below
    // is a bounded CAS loop on the slot word (Ferrite shape; the
    // loser frees its speculative frame and retries on the
    // resident one), so two CPUs faulting the same VA cannot
    // diverge. The leaf-absent map_4k fallback still serializes on
    // the ancestor ptls (table creation cannot CAS), as does
    // cow_write_fault's sentinel protocol (leaf ptl). Lock order
    // where the ptls remain: mm_lock -> ptls -> FRAME_ALLOCATOR;
    // frame allocation outside the ptls (or inside, as before).
    let demand_leaf = leaf_entry_current(VirtAddr(cr2), phys_offset)
        .map_or(false, |e| e.flags().contains(PageTableFlags::DEMAND_PAGING));
    if demand_leaf {
        let new_frame = match crate::memory::swap::alloc_one_or_reclaim() {
            Ok(f) => f,
            Err(_) => {
                let _ = crate::memory::oom::try_oom_kill();
                return false;
            }
        };
        let dst = (new_frame + phys_offset).as_mut_ptr::<u8>();
        unsafe {
            write_bytes(dst, 0, PAGE_SIZE as usize);
            if let Some(src) = fill {
                let n = src.len().min(PAGE_SIZE as usize);
                core::ptr::copy_nonoverlapping(src.as_ptr(), dst, n);
            }
        }
        // CAS install (Ferrite shape, mirrors demand_paging_fault_
        // use_frame): the caller holds mm READ, excluding unmap/
        // remap/teardown; concurrent installers race on the slot
        // word and losers reclassify. No ptl on
        // this path (COW sentinel protocol keeps the leaf ptl).
        if let Some(entry) = leaf_entry_current(VirtAddr(cr2), phys_offset) {
            // SAFETY: leaf slot via HHDM walk, repr(transparent) u64;
            // mm-read held across dispatch keeps the slot valid.
            let slot: &core::sync::atomic::AtomicU64 =
                unsafe { &*(core::ptr::addr_of_mut!(*entry) as *const core::sync::atomic::AtomicU64) };
            let present = PageTableFlags::PRESENT.bits();
            let demand = PageTableFlags::DEMAND_PAGING.bits();
            let cow = PageTableFlags::COW.bits();
            let set_bits = (PageTableFlags::PRESENT | PageTableFlags::USER).bits()
                & PageTableEntry::VALID_HARDWARE_BITS;
            let addr_mask = PageTableEntry::ADDRESS_MASK;
            let want_addr = new_frame.0 & addr_mask;
            const MAX_ATTEMPTS: u32 = 4096;
            for _ in 0..MAX_ATTEMPTS {
                let obs = slot.load(core::sync::atomic::Ordering::Acquire);
                if obs & present == 0 && (obs & cow != 0 || (obs & addr_mask != 0 && obs & demand == 0)) {
                    // Breaker sentinel, either form (COW bit kept, or
                    // the FILE_CACHE copy form keeping its cache addr
                    // with no COW bit): breaker mid clear-flush-install.
                    // Never overwrite; interrupt-on slices so this
                    // CPU can ack the breaker's shootdown (idem
                    // use_frame), then reclassify.
                    let saved_flags = crate::arch::x86_64::cpu::read_flags();
                    crate::arch::x86_64::cpu::sti();
                    for _ in 0..64 {
                        core::hint::spin_loop();
                    }
                    if saved_flags & 0x200 != 0 {
                        crate::arch::x86_64::cpu::sti();
                    } else {
                        crate::arch::x86_64::cpu::cli();
                    }
                    continue;
                }
                if obs & demand != 0 {
                    // Old store sequence as one word: set_address,
                    // clear DEMAND, OR in PRESENT|USER (placeholder
                    // prot bits — incl. WRITABLE for RW demand — kept).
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
                        invlpg(cr2);
                        return true;
                    }
                    core::hint::spin_loop();
                    continue;
                }
                if obs & present != 0 {
                    // Racer installed first: resident frame correct.
                    FRAME_ALLOCATOR.lock().dealloc_pages(new_frame, 1);
                    return true;
                }
                // Empty/other: locked predecessor returned false here.
                FRAME_ALLOCATOR.lock().dealloc_pages(new_frame, 1);
                return false;
            }
            // Budget exhausted: if still sentinel, report success so
            // the retry re-faults through the PF pre-check into the
            // COW breaker (never overwrite the sentinel). Otherwise
            // fail the fault (frame dropped either way).
            let obs = slot.load(core::sync::atomic::Ordering::Acquire);
            FRAME_ALLOCATOR.lock().dealloc_pages(new_frame, 1);
            return obs & present == 0 && (obs & cow != 0 || (obs & addr_mask != 0 && obs & demand == 0));
        }
        FRAME_ALLOCATOR.lock().dealloc_pages(new_frame, 1);
        return false;
    }

    // Only allocate if cr2 is within an existing VMA for this process.
    // (For fill.is_none() the entry snapshot above already proved a
    // non-file covering VMA; for fill.is_some() the filemmap caller
    // snapshot-verified it. This re-check covers the leaf-absent path.)
    let is_valid_vma = {
        let owned;
        let mm_ref: &Arc<crate::memory::vma::Mm> = match mm_opt {
            Some(m) => m,
            None => match crate::tasks::fault_mm_arc() {
                Some(m) => {
                    owned = m;
                    &owned
                }
                None => return false,
            },
        };
        mm_ref.vmas.lock().find(cr2).is_some()
    };

    if !is_valid_vma {
        return false;
    }

    // Allocate fresh frame and map via mapper, serialized against a
    // concurrent installer for the same VA (see demand_leaf above).
    let new_frame = match crate::memory::swap::alloc_one_or_reclaim() {
        Ok(f) => f,
        Err(_) => {
            let _ = crate::memory::oom::try_oom_kill();
            return false;
        }
    };
    let dst = (new_frame + phys_offset).as_mut_ptr::<u8>();
    unsafe {
        write_bytes(dst, 0, PAGE_SIZE as usize);
        if let Some(src) = fill {
            let n = src.len().min(PAGE_SIZE as usize);
            core::ptr::copy_nonoverlapping(src.as_ptr(), dst, n);
        }
    }
    // Re-check for a huge PMD under the ancestor ptls before map_4k: a
    // sibling promotion (aligned fault on this chunk's base page) may
    // have sentinelized the leaves and CAS-installed the PMD between
    // our demand_leaf check (sentinel leaves clear DEMAND, so we took
    // this fallback) and ptl acquisition. mapper.map_4k would walk
    // the huge line as a page table and write a PTE into user data —
    // the resident huge block instead satisfies the fault.
    let mut resident_huge = false;
    let mut resident_sentinel = false;
    let installed = {
        let _ptl = ptl_lock_ancestors(pml4_phys, cr2, phys_offset);
        if huge_pmd_cr3(pml4_phys, cr2).is_some() {
            resident_huge = true;
            false
        } else if leaf_entry_current(VirtAddr(cr2), phys_offset).map_or(false, |e| {
            !e.is_present()
                && (e.flags().contains(PageTableFlags::COW)
                    || (e.address().as_u64() != 0
                        && !e.flags().contains(PageTableFlags::DEMAND_PAGING)))
        }) {
            // A COW breaker is in its clear-flush window on this leaf
            // (either sentinel form: COW-bit, or the FILE_CACHE copy
            // form with addr kept and no COW bit -- map_4k over the
            // copy form installed a fresh zero frame, discarding the
            // cache contents the breaker was copying).
            // (its PT is in the locked ancestor chain): never let
            // map_4k overwrite the sentinel. Report resident; the
            // instruction retry re-faults into the breaker
            // (interrupts.rs sentinel routing).
            resident_sentinel = true;
            false
        } else {
            let mut mapper = mapper_for(pml4_phys);
            let flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::USER;
            let mut alloc = FRAME_ALLOCATOR.lock();
            mapper.map_4k(&mut *alloc, VirtAddr(cr2), new_frame, flags).is_ok()
        }
    };
    if resident_huge || resident_sentinel {
        FRAME_ALLOCATOR.lock().dealloc_pages(new_frame, 1);
        invlpg(cr2);
        return true;
    }
    if installed {
        invlpg(cr2);
        return true;
    }
    FRAME_ALLOCATOR.lock().dealloc_pages(new_frame, 1);
    // A racer may have installed the page meanwhile (finish_fault).
    if leaf_entry_current(VirtAddr(cr2), phys_offset).map_or(false, |e| e.is_present()) {
        return true;
    }
    // map_4k failed (normally while allocating an intermediate page
    // table) after both the frame allocation above and the retry
    // found no resident page. Trigger the OOM killer now that no
    // allocator or page-table lock is held.
    let _ = crate::memory::oom::try_oom_kill();
    false
}

/// Fills the demand-paged PTE at `cr2` with an existing (cached) frame.
/// The frame is NOT deallocated here; it is owned by the DSO cache.
/// Returns 1 = installed by this call (caller keeps its retain ref),
/// 2 = a legitimate frame is already resident — the same canonical
/// cache frame (flags refreshed) or a private/COW frame a sibling
/// installed; caller must drop its cache ref on `frame`, since the
/// resident frame is correct to execute/read,
/// 0 = failed (caller drops its cache ref and fails the fault).
///
/// Install is a bounded CAS loop on the leaf word (Ferrite
/// `install_file_pages_shared` shape) instead of the former global
/// page-table-install lock serialization, which put one lock on
/// every file fault. The caller holds mm READ (see
/// `dispatch_demand_fault`), excluding unmap/remap and page-table
/// teardown, so the slot stays valid for the loop; concurrent
/// installers race on the CAS and the loser re-reads and
/// finish_fault-classifies. `cow_write_fault` keeps the leaf ptl
/// deliberately (its clear-flush-install sentinel protocol needs to
/// exclude other installers across its recheck), so this loop must
/// never overwrite a sentinel (not-present + COW bit, or the FILE_CACHE
/// copy form keeping its cache addr with no COW bit): it spins,
/// bounded (with interrupt-on slices so this CPU can ack the
/// breaker's shootdown), then returns 2 so the retry routes
/// through the PF handler's sentinel path instead of failing.
pub fn demand_paging_fault_use_frame(
    cr2: u64,
    frame: shared::memory::address::PhysAddr,
    flags: PageTableFlags,
    phys_offset: u64,
) -> i32 {
    if let Some(entry) = leaf_entry_current(VirtAddr(cr2), phys_offset) {
        // SAFETY: `entry` is the leaf slot in this mm's page tables,
        // reached via the HHDM walk in `leaf_entry_current` (page-aligned
        // table, 8-byte slots; PageTableEntry is repr(transparent) u64).
        // The caller holds mm READ across the fault dispatch, excluding
        // unmap/remap/table teardown, so the slot outlives this loop;
        // concurrent demand installers touch it only through this same
        // AtomicU64. cow_write_fault/mark_cow still do plain aligned
        // 8-byte stores (cannot tear on x86); the sentinel and
        // reclassification checks below keep this loop from
        // CAS-overwriting their in-flight install.
        let slot: &AtomicU64 =
            unsafe { &*(core::ptr::addr_of_mut!(*entry) as *const AtomicU64) };
        let present = PageTableFlags::PRESENT.bits();
        let demand = PageTableFlags::DEMAND_PAGING.bits();
        let cow = PageTableFlags::COW.bits();
        let file_cache = PageTableFlags::FILE_CACHE.bits();
        let writable = PageTableFlags::WRITABLE.bits();
        // REPLACE, don't accumulate: `set_flags` ORs, so a WRITABLE
        // demand placeholder (map_demand_range installs placeholders
        // with the VMA's prot flags) would survive an RO install —
        // leaving a private cache page writable in place, stores
        // setting DIRTY on the shared frame, and teardown writing
        // relocated bytes back to the on-disk library (the libgkcodecs
        // .init_array poisoning). Caller flags are authoritative
        // (private installs already have WRITABLE stripped at the
        // filemmap call sites). The masks below replay the old
        // set_address/clear_flags/set_flags store sequence as one word.
        let replace_clear = (PageTableFlags::DEMAND_PAGING
            | PageTableFlags::WRITABLE
            | PageTableFlags::COW
            | PageTableFlags::DIRTY)
            .bits()
            & PageTableEntry::VALID_HARDWARE_BITS;
        let set_bits =
            (flags | PageTableFlags::PRESENT).bits() & PageTableEntry::VALID_HARDWARE_BITS;
        let addr_mask = PageTableEntry::ADDRESS_MASK;
        let want_addr = frame.0 & addr_mask;
        // Bounded: contention on one word is transient (the winner
        // installs in a single CAS; a COW breaker lands within its
        // copy+flush window). Exhausting the budget fails this fault
        // (0) instead of spinning forever under mm READ.
        const MAX_ATTEMPTS: u32 = 4096;
        for _ in 0..MAX_ATTEMPTS {
            let obs = slot.load(Ordering::Acquire);
            if obs & present == 0 && (obs & cow != 0 || (obs & addr_mask != 0 && obs & demand == 0)) {
                // Breaker clear-window sentinel (COW form, or the
                // FILE_CACHE copy form: cache addr kept, no COW bit):
                // a sibling breaker is
                // between clear-flush and install. Never overwrite
                // it; spin bounded for the install to land, then
                // classify the resident entry on the next pass. The
                // slice runs with interrupts ON (entry IF restored
                // after): the breaker is in `flush_tlb_page_mm`
                // waiting for this CPU's shootdown ack, and spinning
                // at IF=0 (PF gate entry state) would mask that IPI
                // forever — the window could never land. Same reason
                // shootdown waits sti across the ack wait
                // (`smp.rs` shootdown_common).
                let saved_flags = crate::arch::x86_64::cpu::read_flags();
                crate::arch::x86_64::cpu::sti();
                for _ in 0..64 {
                    core::hint::spin_loop();
                }
                if saved_flags & 0x200 != 0 {
                    crate::arch::x86_64::cpu::sti();
                } else {
                    crate::arch::x86_64::cpu::cli();
                }
                continue;
            }
            if obs & demand != 0 || obs & present == 0 {
                let mut new = obs;
                new &= !(addr_mask | PageTableEntry::RESERVED_BITS);
                new |= want_addr;
                new &= !replace_clear;
                new |= set_bits;
                if slot
                    .compare_exchange(obs, new, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    invlpg(cr2);
                    return 1;
                }
                core::hint::spin_loop();
                continue;
            }
            // Present already: finish_fault classification.
            if obs & addr_mask == want_addr {
                // Same canonical cache frame: a sibling fault on
                // another CPU installed it first. Refresh flags via
                // CAS instead of falling through to map_4k, which
                // rejects the already-present entry and spuriously
                // SIGSEGVs this thread. Private refresh (caller flags
                // have WRITABLE stripped) must not leave a stale
                // WRITABLE behind (`set_flags` ORs); the COW bit is
                // preserved for cow_write_fault.
                let mut new = (obs & !PageTableEntry::RESERVED_BITS) | set_bits;
                if !flags.contains(PageTableFlags::WRITABLE) {
                    new &= !writable;
                }
                if slot
                    .compare_exchange(obs, new, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    invlpg(cr2);
                }
                // Loser (CAS raced a same-frame flag writer or a COW
                // install of a private copy — either way the frame
                // for this VA is resident and correct): return 2,
                // dropping our retain ref. Keeping the ref here leaked
                // +1 per concurrent file-fault race, pinning the frame
                // in DSO_CACHE forever (eviction requires
                // refcount==1). The winner already did the
                // mark_shared/mark_cow post-steps for this VA.
                return 2;
            }
            if obs & file_cache == 0 {
                // Present with a private/COW frame: a sibling thread
                // already broke COW on this page (PLT lazy binding,
                // .bss memset, RELRO relocation writes legitimately do
                // this). Linux finish_fault semantics: already-present
                // is success — retry the instruction on the resident
                // frame. Caller drops its cache ref (return code 2).
                return 2;
            }
            // Present FILE_CACHE frame != ours: a genuine install
            // conflict, or a COW breaker mid-install (its last store
            // clears FILE_CACHE, after which the pass above classifies
            // private -> 2). Retry within the budget so the transient
            // resolves; terminal exhaustion logs + fails 0 below,
            // exactly as the locked code did.
            core::hint::spin_loop();
        }
        let obs = slot.load(Ordering::Acquire);
        if obs & present == 0 && (obs & cow != 0 || (obs & addr_mask != 0 && obs & demand == 0)) {
            // Still sentinel (either form) after the full budget (breaker delayed
            // beyond the interrupt-slice window): report loser
            // success (2) rather than failing the fault. The caller
            // drops its ref and retries the instruction, and the PF
            // pre-check routes the sentinel correctly (write -> COW
            // breaker, read -> retry until the install lands). The
            // breaker always lands — it cannot die mid-handler, and
            // we never overwrote its sentinel.
            return 2;
        }
        if obs & present != 0
            && obs & file_cache != 0
            && obs & addr_mask != want_addr
        {
            #[cfg(feature = "dsp_verbose")]
            crate::dprintln!(
                "[filefault] install conflict pid={} cr2={:#x} want={:#x} got={:#x}",
                crate::tasks::get_current_pid(),
                cr2,
                frame.0,
                obs & addr_mask
            );
        } else {
            #[cfg(feature = "dsp_verbose")]
            crate::dprintln!("[filefault] install retry budget exhausted cr2={:#x}", cr2);
        }
        return 0;
    }

    // Leaf slot does not exist yet (intermediate tables missing):
    // table creation cannot CAS on a leaf word, so this rare path
    // takes the ancestor ptls (every existing table root-down to the
    // parent of the first missing entry; mm -> ptls -> FRAME, as
    // before).
    let _ptl = ptl_lock_ancestors(read_cr3(), cr2, phys_offset);
    let pml4_phys = read_cr3();
    // A sibling anon promotion may have won the PMD since the leaf
    // check (unreachable for a genuinely file-backed VA under mm
    // READ, but map_4k over a huge PMD would dereference user data
    // as a page table): resident entry satisfies the fault, caller
    // drops its cache retain per return-2 semantics.
    if huge_pmd_cr3(pml4_phys, cr2).is_some() {
        invlpg(cr2);
        return 2;
    }
    if leaf_entry_current(VirtAddr(cr2), phys_offset).map_or(false, |e| {
        !e.is_present()
            && (e.flags().contains(PageTableFlags::COW)
                || (e.address().as_u64() != 0
                    && !e.flags().contains(PageTableFlags::DEMAND_PAGING)))
    }) {
        // Just-created PT, COW breaker mid clear-flush-install (either
        // sentinel form, cf. the CAS loop above): never
        // map_4k over its sentinel. Loser-success (2), matching CAS
        // exhaustion in the loop above; the retry routes to the
        // breaker.
        invlpg(cr2);
        return 2;
    }
    let mut mapper = mapper_for(pml4_phys);
    let mut alloc = crate::memory::FRAME_ALLOCATOR.lock();
    if mapper.map_4k(&mut *alloc, VirtAddr(cr2), frame, flags | PageTableFlags::PRESENT).is_ok() {
        invlpg(cr2);
        return 1;
    }
    // map_4k failed (table alloc or a racer installed meanwhile): if the
    // leaf is now present with our frame, the race resolved in our favor;
    // a present private/COW frame is likewise a legitimate success.
    if let Some(entry) = leaf_entry_current(VirtAddr(cr2), phys_offset) {
        if entry.is_present() && entry.address() == frame {
            invlpg(cr2);
            // Racer installed it (map_4k failed for us): same loser
            // semantics as above — drop our retain ref, succeed.
            return 2;
        }
        if entry.is_present() && !entry.flags().contains(PageTableFlags::FILE_CACHE) {
            return 2;
        }
    }
    #[cfg(feature = "dsp_verbose")]
    crate::dprintln!("[filefault] install alloc failed cr2={:#x}", cr2);
    0
}

/// Returns the physical frame number (>>12) of the present leaf page at `addr`,
/// or None if not present / not mappable.
pub fn frame_at(addr: u64) -> Option<u64> {
    if let Some((base, _)) = huge_pmd_cr3(read_cr3(), addr) {
        return Some((base.0 >> 12) + ((addr & (HUGE_SIZE - 1)) >> 12));
    }
    leaf_entry_cr3(read_cr3(), VirtAddr(addr))
        .filter(|e| e.is_present())
        .map(|e| e.address().as_u64() >> 12)
}

/// Returns whether the present leaf page at `addr` has the hardware DIRTY bit
/// set (written since the page was faulted in).
pub fn pte_is_dirty(addr: u64) -> bool {
    // PMD DIRTY is chunk-wide (hardware sets it on any write in the
    // 2MiB span): correct as a per-page answer only in the "some page
    // was written" sense, which is all current callers need.
    if let Some((_, flags)) = huge_pmd_cr3(read_cr3(), addr) {
        return flags.contains(PageTableFlags::DIRTY);
    }
    leaf_entry_cr3(read_cr3(), VirtAddr(addr))
        .map(|e| e.flags().contains(PageTableFlags::DIRTY))
        .unwrap_or(false)
}

/// True when the current leaf PTE at `addr` carries the COW bit
/// (a private, copy-on-write page — its frame must never be written
/// back to the backing file; see release_file_page gating).
pub fn pte_is_cow(addr: u64) -> bool {
    if let Some((_, flags)) = huge_pmd_cr3(read_cr3(), addr) {
        return flags.contains(PageTableFlags::COW);
    }
    leaf_entry_cr3(read_cr3(), VirtAddr(addr))
        .map(|e| e.flags().contains(PageTableFlags::COW))
        .unwrap_or(false)
}

// ---- Bottom-up intermediate-table reclaim on unmap ----
//
// The leaf walk of an unmap clears PTEs but leaves the PT/PD/PDPT
// skeleton behind, so every reserved (or once-touched) 2MiB chunk keeps
// a PT frame for the rest of the address space's life: one table per
// 2MiB of reservation, unbounded in reserved address space. The
// [oom-mass-rca] RCA (artifacts/oom-mass-rca §5 R1) measured that as the
// only magnitude-capable growth path (a 1.38 TiB PROT_NONE reservation
// alone implies ~706k potential PTs) and sketched this reclaim.
//
// Reclaim rule (per table, bottom-up): a child table is detached iff
// every one of its 512 entries is reclaim-safe (non-present and no
// address bits). A present entry -- 4K leaf, demand-installed leaf,
// COW leaf, or a huge PMD/1G leaf -- keeps it. That makes the huge-PMD
// invariant (AGENTS.md §16.14) structural: a huge PMD is present, so
// the PD covering it is never reclaimed, and a 1G leaf keeps its PDPT.
// The transient COW/promotion sentinels keep the old frame address, so
// they block reclaim too (they are excluded by mm WRITE anyway -- they
// only exist while a fault holds mm READ).
//
// Ownership: callers hold the address space's mm lock WRITE (the
// `unmap_user_range` contract), which excludes every fault-path writer
// and VMA mutation, and AS_SHARES reports no second owner of the root
// (no CLONE_VM|CLONE_VFORK sibling still names it -- see
// `share_address_space` and `as_sole_owner`). Detached frames are
// appended to the caller's flush-then-free batch: exactly one put each,
// freed by the same post-shootdown path as leaf frames, never under mm
// READ.

/// Table frames the unmap reclaim has returned to the buddy.
/// Deliberately NOT folded into AS_TABLES_ALLOC/FREE: that pair is the
/// fork-copy ledger (alloc at create/fork/split, free at destroy) and
/// demand-installed tables are in neither, so adding reclaim frees
/// would make its `alloc - free` delta negative and destroy its
/// meaning. Printed as `as_tables_reclaimed` in [fork-diag].
static AS_TABLES_RECLAIMED: AtomicU64 = AtomicU64::new(0);

/// One child-table entry is reclaim-safe when it is non-present and
/// carries no address bits. That accepts exactly the persistent
/// non-present forms (a cleared word, or a demand placeholder: addr 0,
/// DEMAND_PAGING) and rejects every present entry plus every sentinel
/// that carries an address.
#[inline]
fn table_entry_reclaimable(e: PageTableEntry) -> bool {
    !e.is_present() && e.address().as_u64() == 0
}

/// True when every entry of `t` is reclaim-safe (see above), i.e. the
/// table holds no translation, no huge mapping and no sentinel that a
/// concurrent installer could still be using.
fn table_reclaimable(t: &PageTable) -> bool {
    (0..512).all(|i| table_entry_reclaimable(*t.entry(i)))
}

/// True when no other Process names the address space rooted at
/// `pml4`. AS_SHARES stores the owner count while the root is shared
/// (`share_address_space`: `shares = 2` for parent + borrower); a
/// claim decrements it, so `shares > 1` is the only sharing state and
/// `shares == 1` is a single remaining owner (the entry itself is
/// removed by that owner's final claim). Absence is the common,
/// never-shared case. A strict "any entry" test would disable reclaim
/// for the whole post-vfork life of every parent, defeating the fix.
fn as_sole_owner(pml4: u64) -> bool {
    if pml4 == 0 {
        return false;
    }
    let t = AS_SHARES.lock();
    !t.iter().any(|e| e.pml4 == pml4 && e.shares > 1)
}

/// Drop one allocator ref on a just-detached table frame and append it
/// to the caller's flush-then-free batch iff the put retired it. A table
/// page is never PTE-mapped, so it holds exactly one ref; a put that
/// does not retire means a leaked ref (or a double detach) -- count it
/// held and leak rather than push it twice (same policy as
/// `free_table_level`).
fn put_table_frame(frame: PhysAddr, to_free: &mut alloc::vec::Vec<PhysAddr>) -> u64 {
    if cow_put_page(frame.0 >> 12) {
        to_free_push(to_free, frame);
        1
    } else {
        diag_add!(AS_TABLES_HELD, 1);
        0
    }
}

/// Bottom-up reclaim of intermediate tables emptied by the unmap of
/// `[start, end)` in `pml4_phys`. The caller holds mm WRITE and has
/// already run the leaf walk. Only user-half entries are walked
/// (PML4 0..256; the shared kernel half is never touched). Appends
/// detached table frames to `to_free`; the caller must flush remote
/// TLBs before freeing them (`flush_then_free`). Returns the number of
/// frames appended.
fn reclaim_empty_tables(
    pml4_phys: PhysAddr,
    start: u64,
    end: u64,
    phys_offset: u64,
    to_free: &mut alloc::vec::Vec<PhysAddr>,
) -> u64 {
    let user_top = crate::memory::vma::USER_TOP;
    let start = start.min(user_top);
    let end = end.min(user_top);
    if end <= start {
        return 0;
    }
    let last = end - 1;
    let mut reclaimed = 0u64;
    // SAFETY: the root is a live address space's PML4 (the caller just
    // walked it under mm WRITE); HHDM maps it. Transient use only.
    let pml4 = unsafe { &mut *(pml4_phys + phys_offset).as_mut_ptr::<PageTable>() };
    for pml4i in (start >> 39) as usize..=(last >> 39) as usize {
        let pml4e = *pml4.entry(pml4i);
        if !pml4e.is_present() || !table_entry_deref_ok(pml4e, "munmap-pml4e") {
            continue;
        }
        // SAFETY: present, non-leaf entry validated by
        // table_entry_deref_ok; HHDM-mapped table.
        let pdpt = unsafe { &mut *(pml4e.address() + phys_offset).as_mut_ptr::<PageTable>() };
        let pdpt_base = (pml4i as u64) << 9;
        let pdpt_first = core::cmp::max(start >> 30, pdpt_base);
        let pdpt_last = core::cmp::min(last >> 30, pdpt_base + 511);
        for pdpti in (pdpt_first & 511) as usize..=(pdpt_last & 511) as usize {
            let pdpte = *pdpt.entry(pdpti);
            if !pdpte.is_present()
                || pdpte.flags().contains(PageTableFlags::HUGE_PAGE)
                || !table_entry_deref_ok(pdpte, "munmap-pdpte")
            {
                continue;
            }
            // SAFETY: as above.
            let pd = unsafe { &mut *(pdpte.address() + phys_offset).as_mut_ptr::<PageTable>() };
            let pd_base = (pdpt_base | pdpti as u64) << 9;
            let pd_first = core::cmp::max(start >> 21, pd_base);
            let pd_last = core::cmp::min(last >> 21, pd_base + 511);
            for pdi in (pd_first & 511) as usize..=(pd_last & 511) as usize {
                let pde = pd.entry_mut(pdi);
                if !pde.is_present()
                    || pde.flags().contains(PageTableFlags::HUGE_PAGE)
                    || !table_entry_deref_ok(*pde, "munmap-pde")
                {
                    continue;
                }
                // SAFETY: as above.
                let pt = unsafe { &mut *(pde.address() + phys_offset).as_mut_ptr::<PageTable>() };
                if !table_reclaimable(pt) {
                    continue;
                }
                // Detach THEN put: the frame becomes unreachable from
                // this AS before its ref is dropped.
                let frame = pde.address();
                pde.clear();
                reclaimed += put_table_frame(frame, to_free);
            }
            // All 512 PD entries scanned once, after every child PT of
            // this iteration had its chance to detach: a PD holding any
            // present/huge/sentinel entry is kept.
            if table_reclaimable(pd) {
                let frame = pdpte.address();
                pdpt.entry_mut(pdpti).clear();
                reclaimed += put_table_frame(frame, to_free);
            }
        }
        if table_reclaimable(pdpt) {
            let frame = pml4e.address();
            pml4.entry_mut(pml4i).clear();
            reclaimed += put_table_frame(frame, to_free);
        }
    }
    reclaimed
}

/// Public entry for the unmap paths: reclaim empty intermediate tables of
/// `[start, end)` under `pml4_phys`, appending their frames to `to_free`.
/// Refuses unless the address space is sole-owned (a shared root's tables
/// belong to the other Process's lifetime too). Returns the count.
/// Review R3 (known, latent): `as_sole_owner` is checked non-atomically with
/// the detach, so a concurrent `claim_address_space` (a vfork child execing)
/// could in principle claim the AS between the check and the clear. All
/// current callers hold mm WRITE, which excludes the claim sites that take
/// mm WRITE; the two non-locked `claim_address_space` callers are the gap.
/// Do not call this without mm WRITE.
pub fn reclaim_empty_tables_range(
    pml4_phys: PhysAddr,
    start: u64,
    end: u64,
    phys_offset: u64,
    to_free: &mut alloc::vec::Vec<PhysAddr>,
) -> u64 {
    if !as_sole_owner(pml4_phys.0) {
        return 0;
    }
    let n = reclaim_empty_tables(pml4_phys, start, end, phys_offset, to_free);
    if n > 0 {
        crate::tasks::diag_add(&AS_TABLES_RECLAIMED, n);
    }
    n
}

/// Unmap `[start, end)` in the current address space, returning frames.
///
/// CONTRACT: the caller must hold the process's mm-lock **write**
/// (acquired before locking FRAME_ALLOCATOR — the mm wait enables
/// interrupts and may preempt, so acquiring it while holding
/// FRAME_ALLOCATOR or `process.lock()` invites same-CPU reentry
/// panics in the preempting thread). Callers: `sys_munmap`,
/// `sys_mmap`/`sys_mmap_file` MAP_FIXED replacement, `sys_brk`
/// shrink, `sys_shmdt` — all take mm-write first.
///
/// The returned batch contains both data frames and the intermediate
/// table frames the unmap emptied; the caller frees all of it through
/// the same flush-before-free path (`flush_then_free`).
/// Advance `va` past any empty (non-present) PML4 (512 GiB), PDPT (1 GiB),
/// or PD (2 MiB) subtree within `[va, end)`. Returns `va` itself when a
/// present 2 MiB/1 GiB leaf or PT table covers it, or `end` when nothing is
/// mapped in the remainder. Eliminates millions of dead page-table walks on
/// PartitionAlloc's multi-GiB `PROT_NONE` reservation `munmap`s.
#[inline]
fn next_present_pt_va(pml4_phys: PhysAddr, mut va: u64, end: u64, phys_offset: u64) -> u64 {
    const PML4_SPAN: u64 = 512 * 1024 * 1024 * 1024;
    const PDPT_SPAN: u64 = 1024 * 1024 * 1024;
    // SAFETY: `pml4_phys` is the pinned CR3 root for the current mm (caller
    // holds mm-lock write), and `phys_offset` maps all table frames in HHDM.
    while va < end {
        let pml4 = unsafe { &*((pml4_phys + phys_offset).as_ptr::<PageTable>()) };
        let i4 = ((va >> 39) & 0x1ff) as usize;
        let e4 = pml4.entry(i4);
        if !e4.is_present() {
            va = (va & !(PML4_SPAN - 1)).saturating_add(PML4_SPAN);
            continue;
        }
        if e4.address().as_u64() == 0 {
            return va;
        }
        let pdpt = unsafe { &*((e4.address() + phys_offset).as_ptr::<PageTable>()) };
        let i3 = ((va >> 30) & 0x1ff) as usize;
        let e3 = pdpt.entry(i3);
        if !e3.is_present() {
            va = (va & !(PDPT_SPAN - 1)).saturating_add(PDPT_SPAN);
            continue;
        }
        if e3.flags().contains(PageTableFlags::HUGE_PAGE) || e3.address().as_u64() == 0 {
            return va;
        }
        let pd = unsafe { &*((e3.address() + phys_offset).as_ptr::<PageTable>()) };
        let i2 = ((va >> 21) & 0x1ff) as usize;
        let e2 = pd.entry(i2);
        if !e2.is_present() {
            va = (va & !(HUGE_SIZE - 1)).saturating_add(HUGE_SIZE);
            continue;
        }
        return va;
    }
    end
}

pub fn unmap_user_range(start: u64, end: u64, phys_offset: u64) -> alloc::vec::Vec<PhysAddr> {
    // PTEs are cleared (local invlpg) and frames COLLECTED, not freed:
    // callers must flush remote TLBs (flush_then_free) before freeing —
    // freeing first lets a sibling CPU write through its stale TLB
    // into a frame already reused by someone else (the Firefox
    // wild-write corruption class: freed JIT/arena frames reused
    // while sibling threads kept writable stale entries).
    // One root for the whole operation (review R1): the huge split, the
    // leaf walk and the table reclaim must all target the SAME address
    // space. read_cr3() may be KERNEL_CR3 in some callers (see
    // sys_munmap), so pinning it once makes the three phases consistent
    // with each other by construction.
    let pml4_phys = read_cr3();
    // Split any 2MiB huge PMDs overlapping the range (full and
    // partial unmaps alike) so the per-page loop below sees real
    // leaves; a partial unmap keeps the surviving pages resident as
    // 4K PTEs. Caller holds mm WRITE (contract above), which is the
    // lock discipline `split_huge_at` requires.
    let mut chunk = start & !(HUGE_SIZE - 1);
    while chunk < end {
        let next = next_present_pt_va(pml4_phys, chunk, end, phys_offset);
        if next >= end {
            break;
        }
        chunk = next & !(HUGE_SIZE - 1);
        split_huge_at(pml4_phys, chunk, phys_offset);
        match chunk.checked_add(HUGE_SIZE) {
            Some(n) => chunk = n,
            None => break,
        }
    }
    // Device-range snapshot (destroy-fix pattern, 81229bf):
    // device PTEs carry NO PageMeta ref (`mmap_device` installs
    // without a `page_ref_add`; the device layer owns the frames),
    // so putting them here would free live device memory.
    // `destroy_address_space_inner` classifies via its caller's
    // VMA snapshot; this fn has no snapshot param, so take the
    // current mm's Device ranges once (`fault_mm_arc`: lock-free
    // current + thread mirror, no `process.lock()`). The caller
    // holds mm WRITE (contract above), so VMA mutations -- which
    // take mm WRITE -- cannot interleave with the walk. Limits,
    // both caller-side and NOT covered here: a MAP_FIXED caller
    // that already removed the Device VMA before calling (its
    // removed list is caller-local), and a Device VMA removed by
    // an earlier `munmap` whose PTEs a later destroy then walks
    // (destroy classifies via its own snapshot). No current mm
    // (vmalloc/interrupt contexts): empty snapshot = historical
    // behaviour. Kernel-half VAs (vmalloc) never fall inside a
    // user Device range, so they are unaffected.
    let device_ranges: alloc::vec::Vec<(u64, u64)> = match crate::tasks::fault_mm_arc() {
        Some(mm) => {
            let vg = mm.vmas.lock();
            vg.vmas
                .iter()
                .filter(|v| {
                    matches!(v.kind, crate::memory::vma::VmaKind::Device { .. })
                })
                .map(|v| (v.start, v.end))
                .collect()
        }
        None => alloc::vec::Vec::new(),
    };
    let is_device_va = |va: u64| device_ranges.iter().any(|&(s, e)| s <= va && va < e);
    // Monotonic address-space tag for deferred FILE_CACHE puts (ABA fix):
    // every PTE cleared below belongs to the running mm (read_cr3 masks
    // PCID bits). `as_id_or_assign` maps this live PML4 to a unique
    // never-reused `as_id`; `destroy_address_space_inner` removes it
    // before the PML4 frame can be recycled.
    let mm_pml4 = read_cr3().0;
    let mm_as_id = as_id_or_assign(mm_pml4);
    let mut to_free: alloc::vec::Vec<PhysAddr> = alloc::vec::Vec::new();
    let mut page = start;
    while page < end {
        if crate::vdso::is_vdso_range(page) {
            page += PAGE_SIZE;
            continue;
        }
        // Skip empty 512G/1G/2M subtrees in O(1).
        let next = next_present_pt_va(pml4_phys, page, end, phys_offset);
        if next != page {
            page = next;
            continue;
        }
        if let Some((base, huge_flags)) = huge_pmd_cr3(read_cr3(), page) {
            let chunk = page & !(HUGE_SIZE - 1);
            let chunk_end = chunk.checked_add(HUGE_SIZE).unwrap_or(u64::MAX);
            if chunk >= start && chunk_end <= end {
                // Full-chunk cover: the pre-split above failed only on
                // PT-alloc OOM, and a full-range unmap needs no PT —
                // clear the PMD and collect every page (freed by the
                // caller after its remote flush, as for 4K leaves).
                // Exception, mirroring `free_leaf` on the 4K path: a
                // SHARED (non-FILE_CACHE), MMIO, or device-VMA PMD is
                // owned by the SysV segment / a device, never by this
                // PTE range -- clear the PMD (detach) but do not put
                // its frames. Device PMDs carry no MMIO/SHARED bit
                // (`mmap_device` flags), so the snapshot above is the
                // only classification signal here.
                if let Some(pmd) = pmd_entry_cr3(read_cr3(), VirtAddr(chunk)) {
                    pmd.clear();
                }
                let skip_puts = huge_flags.contains(PageTableFlags::MMIO)
                    || (huge_flags.contains(PageTableFlags::SHARED)
                        && !huge_flags.contains(PageTableFlags::FILE_CACHE))
                    || is_device_va(chunk);
                let base_pfn = base.0 >> 12;
                if !skip_puts {
                    // A FILE_CACHE PMD gets the same deferred put as the 4K
                    // arm below (audit F4): promotion installs clean
                    // private read-only leaves only (MAP_SHARED stays 4K),
                    // so there is no writeback, but dropping the per-page
                    // PTE references before the caller's shootdown would
                    // again expose the DSO frames to eviction.
                    let file_cache = huge_flags.contains(PageTableFlags::FILE_CACHE);
                    for i in 0..HUGE_PAGES {
                        let pfn = base_pfn + i;
                        if file_cache {
                            defer_cache_put(mm_as_id, pfn, false);
                        } else if cow_put_page(pfn) {
                            to_free.push(PhysAddr(pfn << 12));
                        }
                    }
                }
                let mut a = chunk;
                while a < chunk_end {
                    invlpg(a);
                    a += PAGE_SIZE;
                }
                page = chunk_end;
                continue;
            }
            // Partial cover with the pre-split failed (PT-alloc OOM):
            // keep the PMD so surviving pages stay mapped, and log —
            // never silently drop the unmap on the floor.
            static LOGGED: AtomicU64 = AtomicU64::new(0);
            if LOGGED.fetch_add(1, Ordering::Relaxed) < 4 {
                crate::dprintln!(
                    "[unmap] huge split failed (OOM?) chunk={:#x} range={:#x}..{:#x} PMD kept",
                    chunk,
                    start,
                    end
                );
            }
            page += PAGE_SIZE;
            continue;
        }
        let entry_copy = leaf_entry_current(VirtAddr(page), phys_offset).cloned();
        let should_unmap = entry_copy.is_some();
        if let Some(e) = entry_copy {
            if !e.is_present() && e.flags().contains(PageTableFlags::SWAP) {
                crate::memory::swap::free_slot_by_slot(e.address().as_u64() >> 12);
            } else if e.is_present()
                && !e.flags().contains(PageTableFlags::MMIO)
                && !is_device_va(page)
            {
                if e.flags().contains(PageTableFlags::FILE_CACHE) {
                    let fpfn = e.address().as_u64() >> 12;
                    let dirty = e.flags().contains(PageTableFlags::DIRTY)
                        && !e.flags().contains(PageTableFlags::COW);
                    // The caller holds mm WRITE (contract above), so the
                    // file write is deferred past it (AGENTS.md §16.16,
                    // DEFERRED_WRITEBACK); the put is the PTE's only put.
                    // The put itself is deferred too (audit F4): dropping
                    // it here would leave the frame at the DSO-cache
                    // residency reference (1) before the caller's remote
                    // shootdown, and eviction could then free and reuse
                    // it under a stale translation. `flush_then_free`
                    // drains it after the flush; a timed-out flush leaves
                    // it queued (leaked, H4 policy).
                    defer_cache_put(mm_as_id, fpfn, dirty);
                } else {
                    free_leaf(e, &mut to_free);
                }
            }
        }
        if should_unmap {
            // Same pinned root as the split and the reclaim below.
            let root = unsafe { &mut *(pml4_phys + phys_offset).as_mut_ptr::<PageTable>() };
            if let Some(entry) = leaf_entry_mut(root, VirtAddr(page), phys_offset) {
                entry.clear();
            }
            invlpg(page);
        }
        page += PAGE_SIZE;
    }
    // Leaf walk done: detach every intermediate table it emptied and
    // append the table frames to the same batch (freed by the caller
    // after its remote flush, exactly like the leaf frames). Sole-owner
    // check and the AGENTS.md §16.14 huge-PMD rule live in the helper.
    reclaim_empty_tables_range(pml4_phys, start, end, phys_offset, &mut to_free);
    to_free
}

/// Tear down a kernel-owned 4K-mapped range (e.g. a vmap-stack slot) in
/// the shared high-half page tables, collecting its frames.
///
/// Kernel ranges belong to no address space, so no mm lock is taken or
/// needed: the caller provides exclusion (the stack arena claims its slot
/// before calling). The walk targets the currently active root -- the
/// kernel half is shared by every address space (AGENTS.md §16.5), so the
/// leaf reached is the same object whichever root walks it. Intermediate
/// tables are NOT reclaimed: the kernel half is shared and long-lived
/// (`reclaim_empty_tables` only walks the user half in any case).
///
/// Returns data frames plus any intermediate table frames that the walk's
/// puts retired. The caller must flush remote TLBs for the range before
/// freeing them.
pub fn unmap_kernel_range(
    start: u64,
    end: u64,
    phys_offset: u64,
) -> alloc::vec::Vec<PhysAddr> {
    let pml4_phys = read_cr3();
    let mut to_free: alloc::vec::Vec<PhysAddr> = alloc::vec::Vec::new();
    let mut page = start;
    while page < end {
        if let Some(e) = leaf_entry_current(VirtAddr(page), phys_offset).cloned() {
            if e.is_present() {
                free_leaf(e, &mut to_free);
                // SAFETY: `pml4_phys` is this CPU's live CR3 root and
                // `phys_offset` is the HHDM direct-map base, so the root
                // table pointer is valid for this transient walk (same
                // argument as `leaf_entry_current`).
                let root =
                    unsafe { &mut *(pml4_phys + phys_offset).as_mut_ptr::<PageTable>() };
                if let Some(entry) = leaf_entry_mut(root, VirtAddr(page), phys_offset) {
                    entry.clear();
                }
                invlpg(page);
            }
        }
        page += PAGE_SIZE;
    }
    to_free
}

/// Free collected frames under bounded FRAME_ALLOCATOR lock holds (chunked
/// so tearing down a 343 MiB Chromium address space never starves other CPUs
/// past the RawSpinLock deadlock detector). Callers must have completed remote
/// TLB flushes first (`flush_then_free` enforces this by leaking on an
/// incomplete flush, audit H4).
pub fn free_frame_batch(frames: &[PhysAddr]) {
    if frames.is_empty() {
        return;
    }
    for chunk in frames.chunks(64) {
        let mut allocator = FRAME_ALLOCATOR.lock();
        for f in chunk {
            allocator.dealloc_pages(*f, 1);
        }
    }
}

/// Current thread's Process handle (for TLB flush targeting).
pub fn current_proc_arc() -> Option<crate::smp::ProcArc> {
    crate::tasks::current_thread().map(|t| t.lock().process.clone())
}

/// Flush remote TLBs for `proc`, THEN free `frames`. Order is
/// load-bearing: see unmap_user_range. Returns false when the flush
/// timed out on a frozen target: `frames` are LEAKED (still allocated,
/// never handed out again), so a stale entry on the frozen CPU writes
/// only dead memory (audit H4). `shootdown_others` already bumped the
/// mm gen, so that CPU's next switch to this mm takes a flushing load.
pub fn flush_then_free(proc: &crate::smp::ProcArc, frames: &[PhysAddr]) -> bool {
    if !crate::smp::flush_tlb_all_mm(proc) {
        crate::dprintln!(
            "[flush_then_free] flush incomplete: leaking {} frame(s), first={:#x}",
            frames.len(),
            frames.first().map_or(0, |f| f.0)
        );
        // Deferred FILE_CACHE puts of this mm stay queued as well: the
        // same H4 policy -- the queue entry keeps its reference, so a
        // possibly-stale translation on the frozen CPU can never be
        // handed a live frame.
        return false;
    }
    free_frame_batch(frames);
    // The shootdown covers every CPU that could still translate this
    // mm, so the FILE_CACHE puts deferred by unmap_user_range (and by
    // the flushed teardown walk) may drop now: entries are matched by
    // address space, and frames that reach zero are freed only here,
    // after the flush.
    let mm_pml4 = proc.lock().cr3.0;
    if let Some(as_id) = as_id_get(mm_pml4) {
        let mut freed: alloc::vec::Vec<PhysAddr> = alloc::vec::Vec::new();
        drain_deferred_cache_puts(as_id, &mut freed);
        free_frame_batch(&freed);
    }
    true
}

// ---- PCIDs (Ferrite mm/paging.rs design) ----
//
// One 12-bit PCID per address space so CR3 switches between processes
// sharing a generation keep TLB entries (no-flush switches), and
// shootdowns target only CPUs running that Mm (see smp.rs). The id is
// owned by `AsTlb` (one per address space, Arc-shared by every Process
// naming it), allocated when the AsTlb is created and freed in its
// Drop. PCID 0 is the kernel/no-tag context (always flushed on switch).
// Allocation
// flushes the recipient CPU's stale entries for the recycled id; remote
// CPUs are protected by the generation slot check on their next switch
// (a recycled id always carries a fresh generation base). CPUs without
// PCID (CPUID.1:ECX.17) or without INVPCID (CPUID.7.0:EBX.10) get pcid 0
// everywhere = today's behaviour (see `alloc_pcid` for why no INVPCID
// means no non-zero PCIDs).

static PCIDS: crate::sync::spinlock::RawSpinLock<[u64; 64]> = crate::sync::spinlock::RawSpinLock::named("PCIDS", [0; 64]);
static HAS_PCID: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static HAS_INVPCID: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static NEXT_MM_GEN: AtomicU64 = AtomicU64::new(1);

/// Detect PCID/INVPCID support (CPUID.1:ECX.17 / CPUID.7.0:EBX.10).
/// BSP-only, once, before any Process is created.
pub fn detect_pcid() {
    // __cpuid/__cpuid_count are bare register reads.
    let (ecx1, ebx7) = (
        core::arch::x86_64::__cpuid(1).ecx,
        core::arch::x86_64::__cpuid_count(7, 0).ebx,
    );
    let pcid_ok = (ecx1 & (1 << 17)) != 0;
    let invpcid_ok = (ebx7 & (1 << 10)) != 0;
    HAS_PCID.store(pcid_ok, Ordering::Relaxed);
    HAS_INVPCID.store(invpcid_ok, Ordering::Relaxed);
    if pcid_ok {
        crate::dprintln!("[PCID] PCID available (invpcid={} tsc_khz={})", invpcid_ok, crate::prof::tsc_khz());
    }
}

pub fn has_pcid() -> bool {
    HAS_PCID.load(Ordering::Relaxed)
}

pub fn has_invpcid() -> bool {
    HAS_INVPCID.load(Ordering::Relaxed)
}

/// Flush this CPU's entries for one PCID. With INVPCID this is a type-2
/// (all-context) invalidation: the SDM defines type 2 as flushing every
/// non-global entry and ignoring the descriptor's PCID field, so it is a
/// superset of the requested id. Without INVPCID the only context that
/// can be invalidated is the RUNNING one -- a MOV to CR3 with CR4.PCIDE=1
/// invalidates exactly the PCID named in the new CR3 (SDM 4.10.4.1) --
/// so the fallback reloads the running CR3 with its own tag. The former
/// masked `write_cr3(read_cr3())` named PCID 0 and left the running
/// tagged entries live while the shadow `pcid_gen` marked them clean
/// (audit F10). `alloc_pcid` refuses non-zero ids when INVPCID is
/// absent, so no caller ever needs a non-running id flushed here.
pub fn invpcid_single_ctx(id: u16) {
    if has_invpcid() {
        // SAFETY: INVPCID is available (CPUID.7.0:EBX.10); type 2's
        // descriptor form is [pcid, 0].
        unsafe {
            crate::arch::x86_64::paging::invpcid_single_ctx(id);
        }
    } else {
        Current::flush_all();
    }
}

/// Enable CR4.PCIDE on the calling CPU (every CPU must do this itself).
pub fn enable_pcid_here() {
    if !has_pcid() {
        return;
    }
    // SAFETY: setting CR4.PCIDE is the documented enable for PCID-tagged
    // CR3 loads; all CR3 writers in the kernel either pass pcid-tagged
    // values via smp::switch_mm_locked or plain flushed values.
    unsafe {
        crate::arch::x86_64::cpu::write_cr4(crate::arch::x86_64::cpu::read_cr4() | (1u64 << 17));
    }
}

/// Allocate a PCID (1..4095). The allocating CPU's stale entries for a
/// recycled id are flushed with INVPCID (the type-2 encoding used here
/// flushes all non-global contexts, a superset of the id; remote CPUs are
/// generation-protected). Returns 0 when unsupported/exhausted (shared
/// kernel context, always flushed on switch — Ferrite semantics).
///
/// Also returns 0 when INVPCID is unavailable: without it a recycled id's
/// stale entries cannot be invalidated on this CPU (a MOV to CR3 only
/// invalidates the PCID it names, SDM 4.10.4.1), so every address space
/// shares PCID 0 and every switch is a flushing load, instead of relying
/// on the first switch's generation mismatch to mask the missing flush
/// (audit F10).
pub fn alloc_pcid() -> u16 {
    if !has_pcid() || !has_invpcid() {
        return 0;
    }
    let id = {
        let mut b = PCIDS.lock();
        let mut found = 0u16;
        'outer: for w in 0..64 {
            if b[w] != u64::MAX {
                let bit = (!b[w]).trailing_zeros() as usize;
                let cand = (w * 64 + bit) as u16;
                if cand == 0 {
                    b[0] |= 1;
                    continue;
                }
                b[w] |= 1u64 << bit;
                found = cand;
                break 'outer;
            }
        }
        found
    };
    if id != 0 {
        invpcid_single_ctx(id);
    }
    id
}

pub fn free_pcid(id: u16) {
    if id != 0 {
        PCIDS.lock()[id as usize / 64] &= !(1u64 << (id % 64));
    }
}

/// Fresh generation base for a new address space (unique per allocation;
/// shootdown bumps take the low bits upward from here).
pub fn next_mm_gen() -> u64 {
    NEXT_MM_GEN.fetch_add(1, Ordering::Relaxed) << 24
}

#[cfg(test)]
mod as_share_tests {
    use super::{claim_address_space, share_address_space};

    // Impossible PML4 physical addresses (way above any RAM the buddy can
    // hand out): the registry is process-wide, so tests must never collide
    // with a real address space (or with each other if the runner
    // interleaves).
    const ROOT_A: u64 = 0xDEAD_0000_0000_1000;
    const ROOT_B: u64 = 0xDEAD_0000_0000_2000;
    const ROOT_C: u64 = 0xDEAD_0000_0000_3000;

    #[test_case]
    fn sole_owner_claims_true() {
        // No entry = one owner: the caller destroys.
        assert!(claim_address_space(ROOT_A));
    }

    #[test_case]
    fn two_owners_claim_once_each() {
        assert!(share_address_space(ROOT_B)); // 1 implicit owner -> 2
        assert!(!claim_address_space(ROOT_B)); // first claim: not last
        assert!(claim_address_space(ROOT_B)); // second claim: last
    }

    #[test_case]
    fn last_claim_clears_the_entry() {
        assert!(share_address_space(ROOT_C));
        assert!(!claim_address_space(ROOT_C));
        assert!(claim_address_space(ROOT_C)); // last: entry removed
        // A stale second claim would now read "sole owner" -- which is why
        // every owner claims exactly once and a deferred entry carries its
        // claim decision (DEFERRED_DESTROY) instead of re-claiming.
    }
}

#[cfg(test)]
mod table_reclaim_tests {
    use super::{claim_address_space, share_address_space, table_reclaimable};

    // Fresh roots, disjoint from as_share_tests' ROOT_A/B/C.
    const ROOT_D: u64 = 0xDEAD_0000_0000_5000;

    #[test_case]
    fn empty_and_placeholder_tables_are_reclaimable() {
        let mut t = shared::memory::page::PageTable::new();
        assert!(table_reclaimable(&t));
        // A demand placeholder carries flags but no address: the VMA is the
        // contract, so the next fault re-installs it. Reclaimable.
        t.entry_mut(7).set_flags(
            shared::memory::flags::PageTableFlags::DEMAND_PAGING
                | shared::memory::flags::PageTableFlags::WRITABLE,
        );
        assert!(table_reclaimable(&t));
    }

    #[test_case]
    fn present_or_addressed_entries_block_reclaim() {
        let mut t = shared::memory::page::PageTable::new();
        t.entry_mut(3)
            .set_flags(shared::memory::flags::PageTableFlags::PRESENT);
        assert!(!table_reclaimable(&t));
        t.entry_mut(3).clear();
        // Huge PMD: present, so its PD must never be reclaimed (§16.14).
        t.entry_mut(9).set_address(shared::memory::address::PhysAddr(0x40_0000));
        t.entry_mut(9).set_flags(
            shared::memory::flags::PageTableFlags::PRESENT
                | shared::memory::flags::PageTableFlags::HUGE_PAGE,
        );
        assert!(!table_reclaimable(&t));
        t.entry_mut(9).clear();
        // Non-present but addressed: the COW/promotion sentinel form.
        t.entry_mut(0)
            .set_address(shared::memory::address::PhysAddr(0x1234_5000));
        t.entry_mut(0)
            .set_flags(shared::memory::flags::PageTableFlags::COW);
        assert!(!t.entry(0).is_present());
        assert!(!table_reclaimable(&t));
    }

    #[test_case]
    fn sole_owner_ignores_single_remaining_owner() {
        assert!(super::as_sole_owner(ROOT_D)); // absent: never shared
        assert!(share_address_space(ROOT_D)); // 2 owners
        assert!(!super::as_sole_owner(ROOT_D)); // shared: no reclaim
        assert!(!claim_address_space(ROOT_D)); // one owner left
        assert!(super::as_sole_owner(ROOT_D)); // sole again
        assert!(claim_address_space(ROOT_D)); // last: entry removed
    }

    #[test_case]
    fn deferred_cache_put_pml4_reuse_no_aba() {
        const REUSED_PML4: u64 = 0xDEAD_0000_0000_6000;
        let id_a = super::as_id_or_assign(REUSED_PML4);
        super::defer_cache_put(id_a, 0x1234, false);
        assert_eq!(super::count_deferred_cache_puts(id_a), 1);

        // Simulate A tearing down and retiring REUSED_PML4 (e.g. flush-timeout
        // leaves id_a's put stranded in DEFERRED_CACHE_PUTS).
        assert_eq!(super::as_id_take(REUSED_PML4), Some(id_a));
        assert_eq!(super::as_id_get(REUSED_PML4), None);

        // Process B receives the recycled physical PML4 frame.
        let id_b = super::as_id_or_assign(REUSED_PML4);
        assert!(id_b > id_a);
        assert_eq!(super::count_deferred_cache_puts(id_b), 0);
        // Popping for B must never touch A's stranded entry.
        assert!(super::pop_deferred_cache_put(id_b).is_none());
        assert_eq!(super::count_deferred_cache_puts(id_a), 1);

        // Clean up test entry without invoking put_file_cache_page.
        assert_eq!(super::pop_deferred_cache_put(id_a), Some((0x1234, false)));
        assert_eq!(super::as_id_take(REUSED_PML4), Some(id_b));
    }
}
