use super::*;

const MAP_32BIT_MMAP: u64 = 0x40;
const MAP_POPULATE_MMAP: u64 = 0x8000;
const MAP_HUGETLB_MMAP: u64 = 0x40000;
const MAP_FIXED_NOREPLACE_MMAP: u64 = 0x100000;
static LOW_MMAP_BASE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0x4000_0000);

pub(super) fn sys_mmap(addr: u64, len: usize, prot: u64, flags: u64) -> u64 {
    let _span = crate::prof::span(crate::prof::P::Mmap);
    // MAP_DEVICE is a DragOS-internal VMA flag (memory/vma.rs), never a
    // userspace mmap flag: Linux has no such flag. Honouring it here
    // routed the hint `addr` straight to mmap_device() as a physical
    // address -- an arbitrary physical RW mapping primitive for any
    // unprivileged caller. Strip it and proceed as a normal anonymous
    // mmap (Linux ignores unknown high flag bits rather than failing
    // the call). Legitimate device mappings (DRM dumb/hostmem, PRIME
    // dma-buf) call mmap_device() directly from the dispatcher after
    // validating the fd/offset range; they never come through here.
    // VM_SEALED is likewise kernel-internal (mseal state): a user must
    // never be able to pre-seal a mapping by passing bit 32. The main
    // choke point is the dispatcher's mmap arm; this is the defensive
    // second strip.
    let flags = flags & !(MAP_DEVICE | VM_SEALED);
    if len == 0 {
        return EINVAL;
    }
    if prot & !0x7u64 != 0 {
        return EINVAL;
    }
    if flags & MAP_HUGETLB_MMAP != 0 {
        // No hugepages configured: Linux answers ENOMEM.
        return ENOMEM;
    }
    if (flags & MAP_ANONYMOUS) == 0 {
        return EINVAL;
    }
    if (flags & MAP_FIXED) != 0 && addr & PAGE_SIZE - 1 != 0 {
        return EINVAL;
    }
    let aligned_len = align_up(len as u64, PAGE_SIZE);

    // cgroup v2 memory controller: anonymous charge against the
    // caller's cgroup chain (ENOMEM at the limit, Linux-style).
    {
        let cg = with_current_process(|p| p.cgroup.clone());
        if !crate::fs::cgroup::check_memory_charge(&cg, aligned_len) {
            return ENOMEM;
        }
    }

    // MAP_FIXED_NOREPLACE with an aligned nonzero hint: fail EEXIST
    // if any existing VMA overlaps the requested range.
    if (flags & MAP_FIXED_NOREPLACE_MMAP) != 0 && addr != 0 && addr & PAGE_SIZE - 1 == 0 {
        let overlaps = with_current_process(|p| {
            p.mm.vmas.lock().vmas.iter().any(|v| v.start < addr + aligned_len && addr < v.end)
        });
        if overlaps {
            return EEXIST;
        }
    }

    // mm-write BEFORE the VMA-list mutation inside the closure below
    // (remove_range/insert under process.lock()): the old order let a
    // concurrent demand fault snapshot the new VMA while leaves still
    // held frames from the replaced mapping. Dropped explicitly before
    // MAP_POPULATE prefaulting (its faults take mm-read).
    let mm_arc = with_current_process(|p| p.mm_lock.clone());
    let _mm_guard = mm_arc.write();
    let (vaddr, need_unmap, cr3) = match with_current_process(|p| -> Result<(u64, bool, shared::memory::address::PhysAddr), u64> {
        let mut vg = p.mm.vmas.lock();
        let (vaddr, need_unmap) = if (flags & MAP_FIXED) != 0 {
            // mseal: MAP_FIXED replaces the range; a sealed VMA in it is
            // EPERM (Linux can_modify_mm), checked before any removal.
            if vg.range_sealed(addr, addr + aligned_len) {
                return Err(EPERM);
            }
            let removed = vg.remove_range(addr, addr + aligned_len);
            (addr, !removed.is_empty())
        } else if (flags & MAP_32BIT_MMAP) != 0 {
            // Low (<4GiB) bump range in 64MiB steps from 0x40000000;
            // insert retries walk past occupied slots.
            let mut chosen = None;
            for _ in 0..64 {
                let cand = LOW_MMAP_BASE.fetch_add(aligned_len, core::sync::atomic::Ordering::Relaxed);
                if cand + aligned_len > 0x1_0000_0000 {
                    break;
                }
                let probe = Vma {
                    start: cand,
                    end: cand + aligned_len,
                    prot,
                    flags,
                    kind: VmaKind::Anonymous,
                };
                if vg.insert(probe).is_ok() {
                    chosen = Some(cand);
                    break;
                }
            }
            let cand = match chosen {
                Some(c) => c,
                None => return Err(ENOMEM),
            };
            // VMA already inserted by the probe above.
            return Ok((cand, false, p.cr3));
        } else {
            // Gap allocation (Linux get_unmapped_area shape): search
            // from mmap_base, wrap once. vg is held across find+insert
            // below, so the gap cannot be stolen concurrently.
            let base = vg
                .find_range(p.mmap_base.0, aligned_len)
                .unwrap_or(p.mmap_base.0);
            match base.checked_add(aligned_len) {
                Some(nb) => p.mmap_base = VirtAddr(nb),
                None => return Err(ENOMEM),
            }
            (base, false)
        };

        let vma = Vma {
            start: vaddr,
            end: vaddr + aligned_len,
            prot,
            flags,
            kind: VmaKind::Anonymous,
        };

        if vg.insert(vma).is_err() {
            return Err(ENOMEM);
        }
        Ok((vaddr, need_unmap, p.cr3))
    }) {
        Ok(x) => x,
        Err(e) => return e,
    };

    if need_unmap {
        // mm-write already held (acquired above, before the VMA-list
        // mutation); unmap_user_range's contract is mm-write first.
        // Flush-before-free: remote stale entries must be gone before
        // the collected frames become reusable.
        let to_free = unmap_user_range(vaddr, vaddr + aligned_len, HHDM_BASE.0);
        match crate::memory::space::current_proc_arc() {
            Some(p) => crate::memory::space::flush_then_free(&p, &to_free),
            None => crate::memory::space::free_frame_batch(&to_free),
        }
    }

    let mut alloc = FRAME_ALLOCATOR.lock();
    map_demand_range(cr3, vaddr, vaddr + aligned_len, prot_to_flags(prot), &mut *alloc);
    drop(alloc);
    drop(_mm_guard);
    if (flags & MAP_POPULATE_MMAP) != 0 {
        // Prefault the range (errors ignored, as on Linux).
        let _ = crate::memory::space::validate_user_read_range(vaddr, aligned_len as usize);
    }
    // Print only after releasing FRAME_ALLOCATOR: `dprintln!` takes the
    // debugcon lock, and holding two locks here inverts nothing yet still
    // widens the critical section for no reason.
    #[cfg(feature = "dsp_verbose")]
    crate::dprintln!("[mmap anon] addr={:#x} len={:#x} prot={:#x} flags={:#x} -> ret={:#x}", addr, len, prot, flags, vaddr);
    // TEMP-DIAG (wild user pointer hunt): mapping history so a fault address
    // can be attributed - was it ever mapped, and did the owner free it?
    {
        static N: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
        if N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 400 {
            crate::dprintln!(
                "[vmap] pid={} mmap {:#x}+{:#x} prot={:#x} flags={:#x}",
                crate::tasks::get_current_pid(), vaddr, aligned_len, prot, flags
            );
        }
    }
    vaddr
}

/// Internal-only device mapping: `phys` MUST be kernel-validated (a
/// resolved/clamped DRM dumb/hostmem or PRIME dma-buf range from the
/// dispatcher). Never call with a userspace-supplied address -- the
/// userspace sys_mmap path strips MAP_DEVICE and never routes here.
pub(super) fn mmap_device(phys: u64, len: usize, prot: u64, flags: u64) -> u64 {
    let start = align_down(phys, PAGE_SIZE);
    let aligned_len = align_up(len as u64, PAGE_SIZE);

    let (vaddr, cr3) = match with_current_process(|p| {
        let mut vg = p.mm.vmas.lock();
        let vaddr = vg
            .find_range(p.mmap_base.0, aligned_len)
            .unwrap_or(p.mmap_base.0);
        match vaddr.checked_add(aligned_len) {
            Some(nb) => p.mmap_base = VirtAddr(nb),
            None => return Err(()),
        }
        let vma = Vma {
            start: vaddr,
            end: vaddr + aligned_len,
            prot,
            flags,
            kind: VmaKind::Device { phys: start },
        };
        if vg.insert(vma).is_err() {
            return Err(());
        }
        Ok((vaddr, p.cr3))
    }) {
        Ok(x) => x,
        Err(_) => return ENOMEM,
    };

    let pt_flags = prot_to_flags(prot);
    let mut mapper = mapper_for(cr3);
    if mapper
        .map_range(
            &mut *FRAME_ALLOCATOR.lock(),
            VirtAddr(vaddr),
            PhysAddr(start),
            aligned_len as usize,
            pt_flags,
        )
        .is_ok()
    {
        vaddr
    } else {
        ENOMEM
    }
}

/// True iff [start,end) is fully covered by the VMA list (sorted by
/// start). Shared by mprotect/msync/madvise coverage checks. Thin
/// delegate: the loop lives on `VmaList::covers`.
fn range_covered(p: &crate::tasks::Process, start: u64, end: u64) -> bool {
    p.mm.vmas.lock().covers(start, end)
}

pub(super) fn sys_mprotect(addr: u64, len: usize, prot: u64) -> u64 {
    let start = align_down(addr, PAGE_SIZE);
    let end = align_up(addr + len as u64, PAGE_SIZE);
    // `[cowfail] vma-ro` diagnostic ring key: this address space's
    // `Mm*`. Captured once (one brief `process.lock()` via
    // `with_current_process`, before any other lock is held) so EVERY
    // exit below -- including the early EINVALs and the success exit
    // after the TLB flush -- records exactly one entry. See
    // `mprotect_ring_record` in `memory/space.rs` for storage/locking.
    let mm_key = with_current_process(|p| alloc::sync::Arc::as_ptr(&p.mm) as u64);
    let tid = crate::tasks::fault_tid();
    if start >= end {
        crate::memory::space::mprotect_ring_record(mm_key, tid, start, end, prot, EINVAL);
        return EINVAL;
    }
    if prot & !0x7u64 != 0 {
        crate::memory::space::mprotect_ring_record(mm_key, tid, start, end, prot, EINVAL);
        return EINVAL;
    }
    // mm-write BEFORE the VMA-list mutation (mprotect_range below):
    // mutating p.vmas under process.lock() first let a concurrent
    // demand fault snapshot the new prot/VMA while leaves still held
    // old-prot frames (deferred-PTE-update window). Order is
    // mm_lock -> process.lock() throughout (AGENTS.md §1).
    let mm_arc = with_current_process(|p| p.mm_lock.clone());
    let _mm_guard = mm_arc.write();

    let covered = with_current_process(|p| range_covered(p, start, end));
    if !covered {
        // mm-write still held: the recorded failure is consistent with
        // the VMA table a concurrent fault would snapshot.
        crate::memory::space::mprotect_ring_record(mm_key, tid, start, end, prot, ENOMEM);
        return ENOMEM;
    }
    // mseal: a sealed VMA's protection cannot be changed (Linux EPERM,
    // checked before any PTE split/update below).
    if with_current_process(|p| p.mm.vmas.lock().range_sealed(start, end)) {
        crate::memory::space::mprotect_ring_record(mm_key, tid, start, end, prot, EPERM);
        return EPERM;
    }

    let cr3 = with_current_process(|p| p.mm.vmas.lock().mprotect_range(start, end, prot).then_some(p.cr3));
    let Some(cr3) = cr3 else {
        crate::memory::space::mprotect_ring_record(mm_key, tid, start, end, prot, ENOMEM);
        return ENOMEM;
    };

    let pt_flags = prot_to_flags(prot);
    // MAP_PRIVATE file pages must never become writable in place on the
    // shared DSO-cache frame, even via mprotect(PROT_WRITE): ld.so's
    // RELRO READ->RW->READ dance would otherwise let relocation stores
    // land in the cache frame (DIRTY set, no COW), and teardown would
    // flush relocated bytes to the on-disk library. Linux keeps private
    // file PTEs read-only here; the first store faults into a private
    // COW copy. Strip WRITABLE for pages covered by private file VMAs.
    let private_ranges: alloc::vec::Vec<(u64, u64)> = with_current_process(|p| {
        p.mm.vmas.lock().vmas.iter()
            .filter(|v| {
                (v.flags & crate::memory::vma::MAP_PRIVATE) != 0
                    && matches!(v.kind, crate::memory::vma::VmaKind::File { .. } | crate::memory::vma::VmaKind::MappedFile { .. })
            })
            .map(|v| (v.start, v.end))
            .collect()
    });
    // Split any 2MiB huge PMDs overlapping the range first (mm-write
    // held): the update_prot_4k loop below walks 4K leaves and
    // silently skips huge PMDs, which would leave a protection
    // downgrade over a huge chunk unapplied at the PMD.
    // Split failure (PT-frame OOM) leaves a huge PMD the update loop
    // would silently skip, leaving a downgrade unapplied: fail with
    // ENOMEM instead (VMA prot already updated by mprotect_range;
    // partial-prot-on-ENOMEM matches the pre-existing covered-check
    // failure shape above).
    if !crate::memory::space::split_huge_range(cr3, start, end, HHDM_BASE.0) {
        crate::memory::space::mprotect_ring_record(mm_key, tid, start, end, prot, ENOMEM);
        return ENOMEM;
    }
    let mut mapper = mapper_for(cr3);
    for page in (start..end).step_by(PAGE_SIZE as usize) {
        let mut flags = if pt_flags.contains(PageTableFlags::WRITABLE)
            && private_ranges.iter().any(|&(s, e)| page >= s && page < e) {
            pt_flags & !PageTableFlags::WRITABLE
        } else {
            pt_flags
        };
        // Never make a COW / COUNTED_SHARED PTE writable in place:
        // the frame is still shared (fork child / sibling threads);
        // an in-place RW flip corrupts the sibling. Leave it
        // RO|COW — the first store faults into cow_write_fault and
        // breaks COW cleanly (same rule as private FILE_CACHE above,
        // generalized to anon COW pages, e.g. JIT arenas after fork).
        if flags.contains(PageTableFlags::WRITABLE) {
            if let Some((fbits, _)) = crate::memory::space::probe_leaf_pte(cr3, page) {
                if fbits & (PageTableFlags::COW.bits() | PageTableFlags::COUNTED_SHARED.bits()) != 0 {
                    flags &= !PageTableFlags::WRITABLE;
                }
            }
        }
        let _ = mapper.update_prot_4k(VirtAddr(page), flags);
        invlpg(page);
    }
    // Protection downgrades must reach remote TLBs before return: a
    // sibling holding a stale writable entry would write straight
    // into frames mprotect just made read-only.
    if let Some(p) = crate::memory::space::current_proc_arc() {
        crate::smp::flush_tlb_all_mm(&p);
    }
    // Success exit, recorded after the PTE updates + remote TLB flush
    // and still under mm-write, so a later `cow_write_fault` (mm-read)
    // observes ring state consistent with the VMA table and PTEs.
    crate::memory::space::mprotect_ring_record(mm_key, tid, start, end, prot, 0);
    0
}

pub(super) fn sys_munmap(addr: u64, len: usize) -> u64 {
    let _span = crate::prof::span(crate::prof::P::Munmap);
    if len == 0 {
        return EINVAL;
    }
    let start = align_down(addr, PAGE_SIZE);
    let end = align_up(addr + len as u64, PAGE_SIZE);

    // mm-write BEFORE remove_range mutates the VMA list: doing the list
    // mutation under process.lock() first (the old order) let a
    // concurrent demand fault snapshot the post-removal VMA list while
    // leaves still held pre-removal frames — installs then landed stale
    // frames in changed mappings. Held through the teardown below.
    let mm_arc = with_current_process(|p| p.mm_lock.clone());
    let _mm_guard = mm_arc.write();
    // mseal: atomic over the whole range -- any sealed overlap is EPERM
    // and nothing is unmapped (Linux can_modify_mm before do_vmi_munmap).
    if with_current_process(|p| p.mm.vmas.lock().range_sealed(start, end)) {
        return EPERM;
    }
    let removed = with_current_process(|p| p.mm.vmas.lock().remove_range(start, end));
    // TEMP-DIAG (wild user pointer hunt): record what was actually removed.
    {
        static N: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
        if N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 400 {
            crate::dprintln!(
                "[vmap] pid={} munmap {:#x}+{:#x} removed={}",
                crate::tasks::get_current_pid(), start, end - start, removed.len()
            );
        }
    }
    if removed.is_empty() {
        return 0;
    }
    // Needed to build a Mapper for the device-unmap path below. Taken from the
    // process rather than read_cr3(), which may be KERNEL_CR3 here.
    let cr3 = with_current_process(|p| p.cr3);
    let mut alloc = FRAME_ALLOCATOR.lock();
    let mut pending_free = alloc::vec::Vec::new();
    for v in &removed {
        if let VmaKind::Device { phys } = v.kind {
            // Device mappings DO get their page-table entries torn down here.
            //
            // This branch used to `continue`, leaving the PTEs mapped after the
            // VMA was gone. That produced a live mapping that no VMA describes,
            // which nothing ever accounted for at teardown, and it is why the
            // compositor's repeated mmap/munmap of the framebuffer grew the
            // page tables without bound (~1040 PTEs per mapping, measured).
            //
            // `unmap_user_range` is deliberately NOT used, because it calls
            // `free_leaf` and would hand the frames back to the allocator --
            // but a device mapping's frames are not ours to free: they are the
            // dumb buffer's backing, still owned by the DRM device and possibly
            // still being scanned out. `Mapper::unmap_4k` only clears the PTE
            // and returns no frames, which is exactly the right semantics.
            //
            // The intermediate tables are left in place: they are shared with
            // sibling mappings, and reclaiming them safely needs the same
            // revalidation work as `destroy_address_space`. Leaking a table is
            // bounded and harmless; freeing a live one is not.
            let mut mapper = mapper_for(cr3);
            let mut page = v.start;
            while page < v.end {
                if mapper.unmap_4k(VirtAddr(page)).is_ok() {
                    invlpg(page);
                }
                page += PAGE_SIZE;
            }
            // Decrement the dumb buffer's live-mmap count. The frames are not
            // freed here: they belong to the DRM device, which returns them to
            // the allocator in `handle_destroy_dumb` only once `map_count`
            // reaches zero (so a buffer destroyed while still mapped is not
            // handed back while userspace PTEs still point at it).
            let mut retry_handle: Option<u32> = None;
            if let Some(db) = crate::drivers::drm::GLOBAL_DRM
                .lock()
                .as_mut()
                .and_then(|dev| dev.find_dumb_by_phys_mut(phys))
            {
                db.map_count = db.map_count.saturating_sub(1);
                if db.map_count == 0 {
                    retry_handle = Some(db.id);
                }
            }
            if let Some(h) = retry_handle {
                crate::drivers::drm::retry_deferred_close(h);
            }
            let dev_phys = phys;
            drop(alloc);
            crate::dprintln!(
                "[munmap dev] {:#x}..{:#x} phys={:#x} PTEs cleared (frames left to the DRM device)",
                v.start, v.end, dev_phys
            );
            alloc = FRAME_ALLOCATOR.lock();
            continue;
        }
        drop(alloc);
        pending_free.extend(unmap_user_range(v.start, v.end, HHDM_BASE.0));
        alloc = FRAME_ALLOCATOR.lock();
    }
    drop(alloc);
    // Flush-before-free (see unmap_user_range): PTEs are cleared
    // above (incl. the device branch); remote stale entries must be
    // gone before the collected frames become reusable.
    match crate::memory::space::current_proc_arc() {
        Some(p) => crate::memory::space::flush_then_free(&p, &pending_free),
        None => crate::memory::space::free_frame_batch(&pending_free),
    }
    0
}

pub(super) fn sys_mremap(
    old_addr: u64,
    old_size: usize,
    new_size: usize,
    flags: u64,
    _new_addr: u64,
) -> u64 {
    const MREMAP_MAYMOVE: u64 = 1;

    if old_size == 0 || new_size == 0 {
        return EINVAL;
    }
    if old_addr % PAGE_SIZE != 0 {
        return EINVAL;
    }

    let old_aligned_size = align_up(old_size as u64, PAGE_SIZE);
    let new_aligned_size = align_up(new_size as u64, PAGE_SIZE);

    if old_aligned_size == new_aligned_size {
        return old_addr;
    }

    // Shrinking in place:
    if new_aligned_size < old_aligned_size {
        let shrink_start = old_addr + new_aligned_size;
        let shrink_len = (old_aligned_size - new_aligned_size) as usize;
        // Propagate the unmap result: a sealed VMA in the shrink range
        // makes sys_munmap return EPERM, and silently returning
        // old_addr would claim the shrink succeeded while nothing was
        // unmapped (mseal must be enforceable through mremap).
        let r = sys_munmap(shrink_start, shrink_len);
        if r != 0 {
            return r;
        }
        return old_addr;
    }

    // Growing/moving: mm-write BEFORE any VMA-list mutation below
    // (expand-in-place end adjustment, new-range insert, page moves).
    // Without it a concurrent demand fault could snapshot a VMA list
    // mid-mutation and install against stale leaves (the shrink path
    // above delegates to sys_munmap, which takes mm-write itself).
    let mm_arc = with_current_process(|p| p.mm_lock.clone());
    let _mm_guard = mm_arc.write();

    let (vma_prot, vma_flags, vma_kind, cr3, vma_sealed) = match with_current_process(|p| {
        let vg = p.mm.vmas.lock();
        let vma = vg.find(old_addr)?;
        if vma.start != old_addr {
            return None;
        }
        Some((vma.prot, vma.flags, vma.kind.clone(), p.cr3, vma.is_sealed()))
    }) {
        Some(x) => x,
        None => return EINVAL,
    };
    // mseal: resize/move of a sealed VMA is EPERM (Linux can_modify_mm
    // in do_mremap), checked before the expand/split/move mutations.
    if vma_sealed {
        return EPERM;
    }

    // Check if we can expand in place:
    let can_expand_in_place = with_current_process(|p| {
        let expand_start = old_addr + old_aligned_size;
        let expand_end = old_addr + new_aligned_size;
        !p.mm.vmas.lock().vmas.iter().any(|v| v.start < expand_end && v.end > expand_start)
    });

    if can_expand_in_place {
        let expand_start = old_addr + old_aligned_size;
        let expand_end = old_addr + new_aligned_size;
        let inserted = with_current_process(|p| {
            if let Some(vma) = p.mm.vmas.lock().vmas.iter_mut().find(|v| v.start == old_addr) {
                vma.end = expand_end;
                true
            } else {
                false
            }
        });
        if inserted {
            let mut alloc = FRAME_ALLOCATOR.lock();
            map_demand_range(cr3, expand_start, expand_end, prot_to_flags(vma_prot), &mut *alloc);
            return old_addr;
        }
    }

    if (flags & MREMAP_MAYMOVE) == 0 {
        return ENOMEM;
    }

    // Split any 2MiB huge PMDs in the old range BEFORE allocating the
    // new range (mm-write held; needs only cr3 + old range): probe_
    // leaf_pte then reports real 4K leaves for the copy loop, and the
    // unmap_4k loop below can actually clear the old range. Split
    // failure (PT-frame OOM) would strand a stale huge PMD at
    // old_addr now also mapped at new_base — fail ENOMEM here,
    // before the new_base VMA insert, so no fault-visible hole leaks.
    if !crate::memory::space::split_huge_range(
        cr3,
        old_addr,
        old_addr + old_aligned_size,
        HHDM_BASE.0,
    ) {
        return ENOMEM;
    }

    // Allocate a new range via gap search from mmap_base.
    let new_base = match with_current_process(|p| {
        let mut vg = p.mm.vmas.lock();
        let base = vg
            .find_range(p.mmap_base.0, new_aligned_size)
            .unwrap_or(p.mmap_base.0);
        let new_base = match base.checked_add(new_aligned_size) {
            Some(v) => v,
            None => return Err(()),
        };
        p.mmap_base = VirtAddr(new_base);

        let new_vma = Vma {
            start: base,
            end: base + new_aligned_size,
            prot: vma_prot,
            flags: vma_flags,
            kind: vma_kind,
        };
        if vg.insert(new_vma).is_err() {
            return Err(());
        }
        Ok(base)
    }) {
        Ok(x) => x,
        Err(_) => return ENOMEM,
    };

    // Move existing populated pages from old_addr to new_base
    for page_idx in 0..(old_aligned_size / PAGE_SIZE) {
        let src_va = old_addr + page_idx * PAGE_SIZE;
        let dst_va = new_base + page_idx * PAGE_SIZE;

        if let Some((pte_flags, phys_addr)) = crate::memory::space::probe_leaf_pte(cr3, src_va) {
            let mut mapper = mapper_for(cr3);
            let mut alloc = FRAME_ALLOCATOR.lock();
            let page_flags = PageTableFlags::from_bits(pte_flags);
            let _ = mapper.map_range(
                &mut *alloc,
                VirtAddr(dst_va),
                PhysAddr(phys_addr),
                PAGE_SIZE as usize,
                page_flags,
            );
        }
    }

    // Demand map remaining space in new region
    if new_aligned_size > old_aligned_size {
        let rem_start = new_base + old_aligned_size;
        let rem_end = new_base + new_aligned_size;
        let mut alloc = FRAME_ALLOCATOR.lock();
        map_demand_range(cr3, rem_start, rem_end, prot_to_flags(vma_prot), &mut *alloc);
    }

    // Unmap the old range without releasing physical frames that were moved
    let mut mapper = mapper_for(cr3);
    for page_idx in 0..(old_aligned_size / PAGE_SIZE) {
        let src_va = old_addr + page_idx * PAGE_SIZE;
        let _ = mapper.unmap_4k(VirtAddr(src_va));
        invlpg(src_va);
    }

    // Remove the old VMA
    let _ = with_current_process(|p| p.mm.vmas.lock().remove_range(old_addr, old_addr + old_aligned_size));

    new_base
}

pub(super) fn sys_brk(addr: u64) -> u64 {
    // cgroup v2 memory controller: growth charge (failure returns the
    // current brk, per brk(2) semantics).
    if addr != 0 {
        let (cur, cg) = with_current_process(|p| (p.heap_brk.0, p.cgroup.clone()));
        if cur != 0 && addr > cur {
            let add = align_up(addr, PAGE_SIZE).saturating_sub(align_up(cur, PAGE_SIZE));
            if add > 0 && !crate::fs::cgroup::check_memory_charge(&cg, add) {
                return cur;
            }
        }
    }
    // mm-write BEFORE the closure mutates the VMA list (grow: remove +
    // insert heap VMA + demand leaves; shrink: remove_range): mutating
    // p.vmas under process.lock() without it let a concurrent demand
    // fault snapshot a half-updated list (AGENTS.md §1: mm_lock is the
    // outermost mm lock). Held through the shrink unmaps below; the
    // closure's process.lock() nests inside it (mm -> process -> FRAME).
    let mm_arc = with_current_process(|p| p.mm_lock.clone());
    let _mm_guard = mm_arc.write();
    let (ret, shrink_ranges) = with_current_process(|p| {
        if p.heap_brk.0 == 0 {
            let max_end = p.mm.vmas.lock().vmas.iter()
                .filter(|v| v.kind != VmaKind::Stack && v.start < 0x7000_0000_0000)
                .map(|v| v.end)
                .max()
                .unwrap_or(0x5555_5576_0000);
            p.heap_brk = VirtAddr(max_end);
        }
        if addr == 0 {
            return (p.heap_brk.0, Vec::new());
        }
        let current_brk = p.heap_brk.0;
        let _has_heap_vma = p.mm.vmas.lock().has_heap();

        let mut shrink_ranges = Vec::new();
        if addr > current_brk {
            let start_page = align_down(current_brk, PAGE_SIZE);
            let end_page = align_up(addr, PAGE_SIZE);
            if end_page > start_page {
                {
                    let mut vg = p.mm.vmas.lock();
                    // mseal: brk has no errno channel -- a sealed overlap
                    // leaves the break unchanged and nothing unmapped
                    // (Linux do_vmi_munmap failure returns the old brk).
                    if vg.range_sealed(start_page, end_page) {
                        return (current_brk, Vec::new());
                    }
                    vg.remove_range(start_page, end_page);
                    let _ = vg.insert(Vma {
                        start: start_page,
                        end: end_page,
                        prot: 3,
                        flags: 0,
                        kind: VmaKind::Heap,
                    });
                }
                // No eager mapping here. Mapping the whole delta while
                // holding FRAME_ALLOCATOR made an unbounded brk (glibc
                // malloc growth) hold the frame allocator for minutes
                // (RAW SPIN DEADLOCK at slab.rs:405, holder mem.rs:673).
                // The VMA is installed above; demand faults fill it page
                // by page at ~2us each (faultbench), taking FRAME only
                // per page.
            }
        } else if addr < current_brk {
            let start_page = align_up(addr, PAGE_SIZE);
            let end_page = align_up(current_brk, PAGE_SIZE);
            let mut vg = p.mm.vmas.lock();
            // mseal: same no-errno rule for the shrink direction.
            if vg.range_sealed(start_page, end_page) {
                return (current_brk, Vec::new());
            }
            let removed = vg.remove_range(start_page, end_page);
            shrink_ranges = removed.iter().map(|v| (v.start, v.end)).collect();
            if let Some(v) = vg.heap_mut() {
                v.end = addr;
            }
        }
        p.heap_brk = VirtAddr(addr);
        (addr, shrink_ranges)
    });
    if !shrink_ranges.is_empty() {
        // mm-write already held (acquired above, before the closure).
        let mut pending_free = alloc::vec::Vec::new();
        for (s, e) in &shrink_ranges {
            pending_free.extend(unmap_user_range(*s, *e, HHDM_BASE.0));
        }
        match crate::memory::space::current_proc_arc() {
            Some(p) => crate::memory::space::flush_then_free(&p, &pending_free),
            None => crate::memory::space::free_frame_batch(&pending_free),
        }
    }
    ret
}

/// mseal's `can_madvise_modify` rule (Linux mm/madvise.c): a sealed VMA
/// blocks only DISCARD behaviours, and only for anonymous mappings that
/// are not writable. File-backed and writable anon mappings are allowed.
fn madvise_seal_denied(v: &Vma, advice: i32) -> bool {
    const MADV_DONTNEED: i32 = 4;
    const MADV_FREE: i32 = 8;
    const MADV_DONTFORK: i32 = 10;
    const MADV_WIPEONFORK: i32 = 18;
    const MADV_DONTNEED_LOCKED: i32 = 24;
    let discard = matches!(
        advice,
        MADV_DONTNEED | MADV_FREE | MADV_DONTFORK | MADV_WIPEONFORK | MADV_DONTNEED_LOCKED
    );
    if !v.is_sealed() || !discard {
        return false;
    }
    if !matches!(v.kind, VmaKind::Anonymous) {
        return false;
    }
    if (v.prot & PROT_WRITE) != 0 {
        return false;
    }
    true // -> EPERM
}

fn range_madvise_seal_denied(p: &crate::tasks::Process, start: u64, end: u64, advice: i32) -> bool {
    p.mm
        .vmas
        .lock()
        .vmas
        .iter()
        .any(|v| v.start < end && start < v.end && madvise_seal_denied(v, advice))
}

pub(super) fn sys_madvise(addr: u64, length: usize, advice: i32) -> u64 {
    // Linux MADV_* values (uapi asm-generic/mman-common.h).
    const MADV_WILLNEED: i32 = 3;
    const MADV_DONTNEED: i32 = 4;
    const MADV_POPULATE_READ: i32 = 22;
    const MADV_POPULATE_WRITE: i32 = 23;
    const MADV_DONTNEED_LOCKED: i32 = 24;
    let valid = matches!(
        advice,
        0 | 1 | 2 | 3 | 4 | 8 | 9 | 10 | 11 | 12 | 13 | 14 | 15 | 16 | 17 | 18 | 19 | 20 | 21
            | 22 | 23 | 24 | 25 | 100 | 101
    );
    if !valid {
        return EINVAL;
    }
    if length == 0 {
        return EINVAL;
    }
    let start = align_down(addr, PAGE_SIZE);
    let end = align_up(addr + length as u64, PAGE_SIZE);
    if start >= end {
        return EINVAL;
    }
    let (covered, cr3, seal_denied) = with_current_process(|p| {
        (
            range_covered(p, start, end),
            p.cr3,
            range_madvise_seal_denied(p, start, end, advice),
        )
    });
    if !covered {
        return ENOMEM;
    }
    // mseal can_madvise_modify rule (Linux): EPERM for discard advice on
    // a sealed, non-writable anonymous VMA. DONTNEED re-checks under
    // mm-write below (TOCTOU); all other advices are no-ops here and
    // this snapshot check is their ABI-parity gate.
    if seal_denied {
        return EPERM;
    }
    match advice {
        MADV_DONTNEED | MADV_DONTNEED_LOCKED => {
            // Drop PTEs in range and reinstall DEMAND entries with the
            // same prot: anon pages refault zeroed, file pages
            // refault from the file. Pieces collected first (under
            // proc lock), then unmapped per piece.
            let pieces: alloc::vec::Vec<(u64, u64, u64)> = with_current_process(|p| {
                let mut out = alloc::vec::Vec::new();
                for v in &p.mm.vmas.lock().vmas {
                    let s = v.start.max(start);
                    let e = v.end.min(end);
                    if s < e {
                        out.push((s, e, v.prot));
                    }
                }
                out
            });
            let mm_arc = with_current_process(|p| p.mm_lock.clone());
            let _mm_guard = mm_arc.write();
            // TOCTOU: the seal state may have changed between the snapshot
            // and this mm-write; the authoritative check runs now, before
            // any unmap.
            if with_current_process(|p| range_madvise_seal_denied(p, start, end, advice)) {
                return EPERM;
            }
            for (s, e, prot) in pieces {
                let to_free = crate::memory::space::unmap_user_range(s, e, HHDM_BASE.0);
                match crate::memory::space::current_proc_arc() {
                    Some(p) => crate::memory::space::flush_then_free(&p, &to_free),
                    None => crate::memory::space::free_frame_batch(&to_free),
                }
                let mut alloc = FRAME_ALLOCATOR.lock();
                crate::memory::space::map_demand_range(cr3, s, e, prot_to_flags(prot), &mut *alloc);
                drop(alloc);
            }
            0
        }
        MADV_WILLNEED | MADV_POPULATE_READ | MADV_POPULATE_WRITE => {
            let _ = crate::memory::space::validate_user_read_range(start, (end - start) as usize);
            0
        }
        _ => 0,
    }
}

/// `mseal(2)`: seal [addr, addr+len) so VMA-attribute changes
/// (mprotect, munmap, mremap, MAP_FIXED mmap, destructive madvise) fail
/// with EPERM. Idempotent; there is no unseal. exec/exit/fork are not
/// blocked (Linux mseal.rst).
pub(super) fn sys_mseal(addr: u64, len: usize, flags: u64) -> u64 {
    if flags != 0 {
        return EINVAL;
    }
    if addr % PAGE_SIZE != 0 {
        return EINVAL;
    }
    let aligned = align_up(len as u64, PAGE_SIZE);
    // align_up wraps to exactly 0 when len's page-rounding overflows.
    if len != 0 && aligned == 0 {
        return EINVAL;
    }
    let end = match addr.checked_add(aligned) {
        Some(e) => e,
        None => return EINVAL,
    };
    if end == addr {
        return 0;
    }
    // mm-write first: seal_range mutates the VMA list (AGENTS §1 order
    // mm_lock -> process.lock -> vmas). Metadata only, no page-table
    // change, so no huge-PMD split hook is needed.
    let mm_arc = with_current_process(|p| p.mm_lock.clone());
    let _mm_guard = mm_arc.write();
    with_current_process(|p| {
        let mut vg = p.mm.vmas.lock();
        // Any unmapped byte -> ENOMEM, no partial update (Linux mseal.c
        // checks can_modify_mm over the range before sealing).
        if !vg.covers(addr, end) {
            return ENOMEM;
        }
        vg.seal_range(addr, end);
        0
    })
}

pub(super) fn sys_mincore(addr: u64, length: usize, vec_ptr: u64) -> u64 {
    if addr % PAGE_SIZE != 0 {
        return EINVAL;
    }
    if length == 0 {
        return EINVAL;
    }
    let end = align_up(addr + length as u64, PAGE_SIZE);
    let npages = ((end - addr) / PAGE_SIZE) as usize;
    if !validate_user_write_range(vec_ptr, npages) {
        return EFAULT;
    }
    // Collect residency under the process lock; ENOMEM if any page
    // has no covering VMA (Linux semantics).
    let resident: Option<alloc::vec::Vec<u8>> = with_current_process(|p| {
        let mut out = alloc::vec::Vec::with_capacity(npages);
        let mut page = addr;
        while page < end {
            if p.mm.vmas.lock().find(page).is_none() {
                return None;
            }
            let present = crate::memory::space::probe_leaf_pte(p.cr3, page)
                .map(|(f, _)| f & 1 != 0)
                .unwrap_or(false);
            out.push(present as u8);
            page += PAGE_SIZE;
        }
        Some(out)
    });
    match resident {
        None => ENOMEM,
        Some(bytes) => {
            let user_buf = unsafe { core::slice::from_raw_parts_mut(vec_ptr as *mut u8, bytes.len()) };
            user_buf.copy_from_slice(&bytes);
            0
        }
    }
}

pub(super) fn sys_msync(addr: u64, length: usize, flags: i32) -> u64 {
    const MS_ASYNC: i32 = 1;
    const MS_SYNC: i32 = 4;
    if flags & !(MS_ASYNC | 2 | MS_SYNC) != 0 {
        return EINVAL;
    }
    if (flags & MS_SYNC) != 0 && (flags & MS_ASYNC) != 0 {
        return EINVAL;
    }
    if (flags & MS_SYNC) == 0 && (flags & MS_ASYNC) == 0 {
        return EINVAL;
    }
    if addr % PAGE_SIZE != 0 {
        return EINVAL;
    }
    if length == 0 {
        return EINVAL;
    }
    let start = align_down(addr, PAGE_SIZE);
    let end = align_up(addr + length as u64, PAGE_SIZE);
    // Collect file infos for overlapping VMAs, then write back their
    // cached frames in range (shared dirty pages persist to the file).
    let targets: alloc::vec::Vec<(alloc::sync::Arc<SpinLock<crate::fs::vfs::OpenFile>>, u64, u64, u64)> =
        with_current_process(|p| {
            let mut out = alloc::vec::Vec::new();
            if !range_covered(p, start, end) {
                return out;
            }
            for v in &p.mm.vmas.lock().vmas {
                if let crate::memory::vma::VmaKind::File { file, offset } = &v.kind {
                    let s = v.start.max(start);
                    let e = v.end.min(end);
                    if s < e {
                        out.push((file.clone(), *offset + (s - v.start), s, e));
                    }
                }
            }
            out
        });
    // Coverage gate: if targets empty but range covered by anon VMAs,
    // msync is a no-op success; if not covered at all, ENOMEM.
    let covered = with_current_process(|p| range_covered(p, start, end));
    if !covered {
        return ENOMEM;
    }
    for (file, file_start, va_start, va_end) in &targets {
        let _ = (va_start, va_end);
        let cache_id = crate::fs::vfs::vnode_cache_id(&file.lock().vnode);
        if let Some(cid) = cache_id {
            crate::memory::dsocache::writeback_range(cid, *file_start, *file_start + (va_end - va_start));
        }
    }
    0
}

/// `struct cachestat_range` (Linux uapi/linux/mman.h): `{ off, len }`;
/// `len == 0` means "to EOF".
#[repr(C)]
#[derive(Clone, Copy)]
pub struct CachestatRange {
    pub off: u64,
    pub len: u64,
}

/// `struct cachestat` (Linux uapi/linux/mman.h): five u64 counters.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Cachestat {
    pub nr_cache: u64,
    pub nr_dirty: u64,
    pub nr_writeback: u64,
    pub nr_evicted: u64,
    pub nr_recently_evicted: u64,
}

/// `cachestat(2)`: page-cache statistics for an fd's file over
/// [off, off+len) (`len == 0` means to EOF). Only DSO_CACHE-backed pages
/// (mmap'd file pages) are reported; plain read()/write() does not
/// populate that cache. nr_dirty/nr_writeback/nr_evicted/
/// nr_recently_evicted are documented untracked zeros
/// (see `dsocache::CachestatCounts`), never presented as clean-file facts.
pub(super) fn sys_cachestat(fd: u32, range_ptr: u64, cstat_ptr: u64, flags: u32) -> u64 {
    use crate::memory::uaccess;
    if flags != 0 {
        return EINVAL;
    }
    let r: CachestatRange = match uaccess::read(range_ptr) {
        Ok(r) => r,
        Err(e) => return e,
    };
    if r.len != 0 && r.off.checked_add(r.len).is_none() {
        return EINVAL;
    }
    // Resolve the fd under process.lock, then inspect the vnode only after
    // dropping it (no OpenFile lock nested inside process.lock here).
    let of = match with_current_process(|p| p.fd_table.get(fd as usize).cloned().flatten()) {
        Some(f) => f,
        None => return EBADF,
    };
    let (cache_id, size) = {
        let g = of.lock();
        (
            crate::fs::vfs::vnode_cache_id(&g.vnode),
            crate::memory::filemmap::vnode_size(&g.vnode),
        )
    };
    let inode = match cache_id {
        Some(i) => i,
        None => return EOPNOTSUPP,
    };
    let end = if r.len == 0 { size } else { r.off + r.len };
    let counts = crate::memory::dsocache::stats_for_range(inode, r.off, end);
    let out = Cachestat {
        nr_cache: counts.nr_cache,
        nr_dirty: counts.nr_dirty,
        nr_writeback: counts.nr_writeback,
        nr_evicted: counts.nr_evicted,
        nr_recently_evicted: counts.nr_recently_evicted,
    };
    match uaccess::write(cstat_ptr, &out) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

/// Caller identity snapshot (pid, uid, gid, euid) for target-credential
/// checks. Taken before any target/mmo lock is held.
fn current_identity() -> Option<(u64, u32, u32, u32)> {
    let t = crate::tasks::current_thread()?;
    let proc_tmp = t.lock().process.clone();
    let p = proc_tmp.lock();
    Some((p.pid, p.uid, p.gid, p.euid))
}

/// process_madvise(MADV_WILLNEED) on a remote target: warm the DSO cache
/// for the target's file-backed pages in [start,end) WITHOUT touching its
/// page tables (a remote PTE write would need a TLB shootdown and could
/// deadlock on the target's mm lock). MappedFile VMAs have no backing fd
/// here, so they are skipped; anon ranges are a documented no-op.
fn prefetch_target_file_range(
    mm: &alloc::sync::Arc<crate::memory::vma::Mm>,
    start: u64,
    end: u64,
) {
    let targets: Vec<(alloc::sync::Arc<SpinLock<OpenFile>>, u64, u64)> = {
        let g = mm.vmas.lock();
        let mut out = Vec::new();
        for v in &g.vmas {
            if v.end <= start || v.start >= end {
                continue;
            }
            if let VmaKind::File { file, offset } = &v.kind {
                let s = v.start.max(start);
                let e = v.end.min(end);
                out.push((file.clone(), offset.saturating_add(s - v.start), e - s));
            }
        }
        out
    }; // vmas lock dropped before file I/O
    for (file, off, len) in targets {
        crate::memory::filemmap::prefetch_file_range(&file, off, len);
    }
}

/// `process_madvise(2)`: apply `advice` to each iovec range of the
/// process named by `pidfd`.
///
/// * Self target (pidfd names the caller): fully delegate each iovec to
///   `sys_madvise`, inheriting all real advice semantics.
/// * Remote target: read-only mm access under the target's mm READ lock.
///   Linux's remote-valid set is {COLD, PAGEOUT, WILLNEED, COLLAPSE};
///   DONTNEED/DONTNEED_LOCKED are EINVAL exactly as upstream (remote
///   DONTNEED would need a cr3-parameterized unmap + TLB shootdown).
///   WILLNEED prefetches file pages into DSO_CACHE; COLD/PAGEOUT/COLLAPSE
///   are documented no-ops (no LRU/swap, THP collapse off).
/// * Credentials: the process_vm ptrace-read rule plus euid 0 as the
///   CAP_SYS_NICE stand-in (DragOS has no Linux capability bits).
pub(super) fn sys_process_madvise(
    pidfd: i32,
    vec: u64,
    vlen: usize,
    advice: i32,
    flags: u32,
) -> u64 {
    const IOV_MAX: usize = 1024;
    const MADV_WILLNEED: i32 = 3;
    const MADV_COLD: i32 = 20;
    const MADV_PAGEOUT: i32 = 21;
    const MADV_COLLAPSE: i32 = 25;
    use crate::memory::uaccess;

    if flags != 0 {
        return EINVAL;
    }
    if vlen > IOV_MAX {
        return EINVAL;
    }
    if vlen == 0 {
        return 0;
    }
    // Snapshot the iovec array first: Linux validates the whole array
    // before doing any advice and stops at the first bad element.
    let mut iov: Vec<(u64, u64)> = Vec::with_capacity(vlen);
    let mut sum: u64 = 0;
    for i in 0..vlen {
        let el_addr = match vec.checked_add((i * 16) as u64) {
            Some(a) => a,
            None => return EFAULT,
        };
        let pair: [u64; 2] = match uaccess::read(el_addr) {
            Ok(p) => p,
            Err(e) => return e,
        };
        sum = match sum.checked_add(pair[1]) {
            Some(t) if t <= i64::MAX as u64 => t,
            _ => return EINVAL,
        };
        iov.push((pair[0], pair[1]));
    }
    let _total = sum;

    let (me_pid, me_uid, me_gid, me_euid) = match current_identity() {
        Some(x) => x,
        None => return ESRCH,
    };
    let target_pid = match super::proc::pidfd_target(pidfd) {
        Ok(p) => p,
        Err(e) => return e,
    };

    // Self target: delegate to the real madvise implementation.
    if target_pid == me_pid {
        let mut done = 0u64;
        for (base, len) in iov {
            if len == 0 {
                continue;
            }
            let r = sys_madvise(base, len as usize, advice);
            if r != 0 {
                return if done == 0 { r } else { done };
            }
            done += len;
        }
        return done;
    }

    // Remote target.
    let target = match super::misc::process_for_vm(
        target_pid as i64,
        me_pid,
        me_uid,
        me_gid,
        me_euid,
    ) {
        Ok(p) => p,
        Err(e) => return e,
    };
    // CAP_SYS_NICE stand-in: DragOS has no Linux capability bits, so a
    // non-root caller is refused even if the ptrace-read creds matched.
    if me_euid != 0 {
        return EPERM;
    }
    if !matches!(advice, MADV_WILLNEED | MADV_COLD | MADV_PAGEOUT | MADV_COLLAPSE) {
        return EINVAL;
    }
    // Capture everything under ONE target lock, then drop it.
    let (mm, mm_lock, dead) = {
        let p = target.lock();
        (
            p.mm.clone(),
            p.mm_lock.clone(),
            p.status == crate::tasks::ProcessStatus::Zombie,
        )
    };
    if dead {
        return ESRCH;
    }
    // Read-only mm access: shared read lock; the Arc above keeps the Mm
    // alive even if the target execs or exits (teardown needs mm-write).
    let _mm_guard = mm_lock.read();
    let mut done = 0u64;
    for (base, len) in iov {
        if len == 0 {
            continue;
        }
        let end = match base.checked_add(len) {
            Some(e) => e,
            None => return if done == 0 { EINVAL } else { done },
        };
        let s = align_down(base, PAGE_SIZE);
        let e = match end.checked_add(PAGE_SIZE - 1) {
            Some(x) => x & !(PAGE_SIZE - 1),
            None => return if done == 0 { EINVAL } else { done },
        };
        if !mm.vmas.lock().covers(s, e) {
            return if done == 0 { ENOMEM } else { done };
        }
        if advice == MADV_WILLNEED {
            prefetch_target_file_range(&mm, base, end);
        }
        done += len;
    }
    done
}
