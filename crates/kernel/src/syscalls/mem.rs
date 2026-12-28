use super::*;

const MAP_32BIT_MMAP: u64 = 0x40;
const MAP_POPULATE_MMAP: u64 = 0x8000;
const MAP_HUGETLB_MMAP: u64 = 0x40000;
const MAP_FIXED_NOREPLACE_MMAP: u64 = 0x100000;
static LOW_MMAP_BASE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0x4000_0000);

/// Overflow-checked page rounding (`align_up` wraps: `x + PAGE_SIZE - 1`
/// is done in wrapping u64 arithmetic). Every user-supplied
/// `addr + len` goes through this before it becomes a half-open range: a
/// wrapped end inverts the range, and an inverted range makes the range
/// mutators silently no-op (the guards in `memory/vma.rs`) or, at the
/// callers that write VMA fields directly, corrupts the table.
fn checked_page_up(x: u64) -> Option<u64> {
    x.checked_add(PAGE_SIZE - 1).map(|v| v & !(PAGE_SIZE - 1))
}

/// Advance a backing kind's offset by `delta` when mremap moves a range
/// that starts inside its VMA (Linux `move_vma`'s `new_pgoff`). Mirrors the
/// private `shifted_kind` in `memory/vma.rs`.
fn shifted_kind(kind: &VmaKind, delta: u64) -> VmaKind {
    match kind {
        VmaKind::File { file, offset } => VmaKind::File {
            file: file.clone(),
            offset: offset.saturating_add(delta),
        },
        VmaKind::MappedFile { inode, offset } => VmaKind::MappedFile {
            inode: *inode,
            offset: offset.saturating_add(delta),
        },
        VmaKind::Device { phys } => VmaKind::Device {
            phys: phys.saturating_add(delta),
        },
        other => other.clone(),
    }
}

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
    // Linux do_mmap: `switch (flags & MAP_TYPE) { ... default: -EINVAL }`
    // (MAP_TYPE = 0x3, valid: MAP_SHARED / MAP_PRIVATE /
    // MAP_SHARED_VALIDATE). Checked here as well as in `mmap_file` so the
    // anonymous path answers EINVAL for flags == 0 too.
    if flags & 0x3 == 0 {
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
    // Page-rounded length must not wrap (Linux answers ENOMEM for an
    // unrepresentable length); a wrapped length would make every
    // `addr + aligned_len` below an inverted range.
    let aligned_len = match checked_page_up(len as u64) {
        Some(v) if v != 0 => v,
        _ => return ENOMEM,
    };
    // Checked end of the requested range. The fixed-address paths below
    // (sealed/remove/overlap checks) must never see `[addr, addr_end)` with
    // addr_end <= addr: the sealed check would return false and remove_range
    // would remove nothing while the insert then rejects the wrapped VMA.
    let addr_end = addr.checked_add(aligned_len);
    let fixed_end = if (flags & MAP_FIXED) != 0 {
        match addr_end {
            Some(e) => Some(e),
            None => return ENOMEM,
        }
    } else {
        None
    };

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
        let check_end = match addr_end {
            Some(e) => e,
            None => return ENOMEM,
        };
        let overlaps = with_current_process(|p| {
            p.mm.vmas.lock().vmas.iter().any(|v| v.start < check_end && addr < v.end)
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
    // mseal: MAP_FIXED replaces the range; a sealed VMA in it is EPERM
    // (Linux can_modify_mm), checked before any removal -- and before the
    // huge-PMD split below so a rejected mmap leaves the tables untouched.
    // mm-write is held and seals cannot be cleared, so this read is
    // authoritative (the closure below re-checks under the VMA lock).
    if let Some(fixed_end) = fixed_end {
        if with_current_process(|p| p.mm.vmas.lock().range_sealed(addr, fixed_end)) {
            return EPERM;
        }
    }
    // MAP_FIXED replaces a user-chosen range and the install below is a 4K
    // demand walk (huge-blind by construction): split every huge PMD over
    // the range FIRST, while failure can still return ENOMEM with nothing
    // mutated (AGENTS §16.14). If the split is deferred to
    // unmap_user_range, a PT-frame OOM there can keep the PMD on a partial
    // cover, map_demand_range then skips that chunk, and mmap reports
    // success with no mapping installed.
    if let Some(fixed_end) = fixed_end {
        // Never walk the kernel half (AGENTS §16.5): a fixed address at or
        // above USER_TOP cannot get a VMA (insert rejects it -> ENOMEM
        // below), and splitting there would touch the shared kernel tables.
        if addr >= crate::memory::vma::USER_TOP {
            return ENOMEM;
        }
        let cr3 = with_current_process(|p| p.cr3);
        let split_end = fixed_end.min(crate::memory::vma::USER_TOP);
        if !crate::memory::space::split_huge_range(cr3, addr, split_end, HHDM_BASE.0) {
            return ENOMEM;
        }
    }
    let (vaddr, end, need_unmap, cr3) = match with_current_process(|p| -> Result<(u64, u64, bool, shared::memory::address::PhysAddr), u64> {
        let mut vg = p.mm.vmas.lock();
        let (vaddr, need_unmap) = if (flags & MAP_FIXED) != 0 {
            let fixed_end = match fixed_end {
                Some(e) => e,
                None => return Err(ENOMEM),
            };
            // mseal: MAP_FIXED replaces the range; a sealed VMA in it is
            // EPERM (Linux can_modify_mm), checked before any removal.
            if vg.range_sealed(addr, fixed_end) {
                return Err(EPERM);
            }
            let removed = vg.remove_range(addr, fixed_end);
            (addr, !removed.is_empty())
        } else if (flags & MAP_32BIT_MMAP) != 0 {
            // Low (<4GiB) bump range in 64MiB steps from 0x40000000;
            // insert retries walk past occupied slots.
            let mut chosen = None;
            for _ in 0..64 {
                let cand = LOW_MMAP_BASE.fetch_add(aligned_len, core::sync::atomic::Ordering::Relaxed);
                let cand_end = match cand.checked_add(aligned_len) {
                    Some(e) if e <= 0x1_0000_0000 => e,
                    _ => break,
                };
                let probe = Vma {
                    start: cand,
                    end: cand_end,
                    prot,
                    flags,
                    kind: VmaKind::Anonymous,
                };
                if vg.insert(probe).is_ok() {
                    chosen = Some((cand, cand_end));
                    break;
                }
            }
            let (cand, cand_end) = match chosen {
                Some(c) => c,
                None => return Err(ENOMEM),
            };
            // VMA already inserted by the probe above.
            return Ok((cand, cand_end, false, p.cr3));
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

        let end = match vaddr.checked_add(aligned_len) {
            Some(e) => e,
            None => return Err(ENOMEM),
        };
        let vma = Vma {
            start: vaddr,
            end,
            prot,
            flags,
            kind: VmaKind::Anonymous,
        };

        if vg.insert(vma).is_err() {
            return Err(ENOMEM);
        }
        // Direct VMA-table mutations in this file bypass VmaList's own
        // post-mutation check (vma.rs validates only inside its methods):
        // validate the whole table before the lock is dropped. No-op in a
        // plain release build; panics at the mutation that corrupted it.
        vg.validate();
        Ok((vaddr, end, need_unmap, p.cr3))
    }) {
        Ok(x) => x,
        Err(e) => return e,
    };

    if need_unmap {
        // mm-write already held (acquired above, before the VMA-list
        // mutation); unmap_user_range's contract is mm-write first.
        // Flush-before-free: remote stale entries must be gone before
        // the collected frames become reusable.
        let to_free = unmap_user_range(vaddr, end, HHDM_BASE.0);
        match crate::memory::space::current_proc_arc() {
            Some(p) => { let _ = crate::memory::space::flush_then_free(&p, &to_free); },
            None => crate::memory::space::free_frame_batch(&to_free),
        }
    }

    // Deadlock fix F3 (artifacts/deadlock-rca3 §1.7): the per-call wrapper
    // takes FRAME_ALLOCATOR for one table allocation at a time instead of
    // holding it across the whole range walk (same reason exec.rs does).
    //
    // Eager-placeholder budget (oom-mass-rca §7 fix 1): PROT_NONE cannot
    // fault for access and the VMA is the contract, so its placeholders are
    // pure table cost - install them lazily on the first mprotect/fault.
    // For the rest, cap the eager walk so one huge reservation cannot hold
    // page tables (one PT per 2 MiB) for its whole span.
    if prot != 0 {
        const EAGER_DEMAND_LIMIT: u64 = 16 * 1024 * 1024;
        let eager_end = end.min(vaddr.saturating_add(EAGER_DEMAND_LIMIT));
        map_demand_range(cr3, vaddr, eager_end, prot_to_flags(prot), &mut crate::memory::LockedFrameAllocator);
    }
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
    #[cfg(feature = "trace_syscalls")]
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
    // Checked rounding: a wrapped length would alias a zero-length range.
    let aligned_len = match checked_page_up(len as u64) {
        Some(v) if v != 0 => v,
        _ => return ENOMEM,
    };

    let (vaddr, cr3) = match with_current_process(|p| {
        let mut vg = p.mm.vmas.lock();
        let vaddr = vg
            .find_range(p.mmap_base.0, aligned_len)
            .unwrap_or(p.mmap_base.0);
        let end = match vaddr.checked_add(aligned_len) {
            Some(nb) => nb,
            None => return Err(()),
        };
        p.mmap_base = VirtAddr(end);
        let vma = Vma {
            start: vaddr,
            end,
            prot,
            flags,
            kind: VmaKind::Device { phys: start },
        };
        if vg.insert(vma).is_err() {
            return Err(());
        }
        // Validate under the same lock: direct table use in this file
        // bypasses VmaList's internal post-mutation check.
        vg.validate();
        Ok((vaddr, p.cr3))
    }) {
        Ok(x) => x,
        Err(_) => return ENOMEM,
    };

    let pt_flags = prot_to_flags(prot);
    let mut mapper = mapper_for(cr3);
    if mapper
        .map_range(
            &mut crate::memory::LockedFrameAllocator,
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
    // `[cowfail] vma-ro` diagnostic ring key: this address space's
    // `Mm*`. Captured once (one brief `process.lock()` via
    // `with_current_process`, before any other lock is held) so EVERY
    // exit below -- including the early EINVALs and the success exit
    // after the TLB flush -- records exactly one entry. See
    // `mprotect_ring_record` in `memory/space.rs` for storage/locking.
    let mm_key = with_current_process(|p| alloc::sync::Arc::as_ptr(&p.mm) as u64);
    let tid = crate::tasks::fault_tid();
    // Linux do_mprotect_pkey validates addr alignment before anything
    // else: `if (start & ~PAGE_MASK) return -EINVAL;`. Never silently
    // round down -- mprotect01 checks the unaligned case.
    if addr % PAGE_SIZE != 0 {
        crate::memory::space::mprotect_ring_record(mm_key, tid, addr, addr, prot, EINVAL);
        return EINVAL;
    }
    let start = addr;
    // Checked end (Linux: an overflowing `start + len` is ENOMEM): a
    // wrapped sum would invert the range, and an inverted range makes
    // every walk below silently no-op.
    let end = match addr.checked_add(len as u64).and_then(checked_page_up) {
        Some(e) => e,
        None => {
            crate::memory::space::mprotect_ring_record(mm_key, tid, start, addr.wrapping_add(len as u64), prot, ENOMEM);
            return ENOMEM;
        }
    };
    // Linux: `if (!len) return 0;` -- a zero-length mprotect is a
    // successful no-op (`end == start`), not EINVAL (mprotect02's
    // length-0 case expects success).
    if start >= end {
        crate::memory::space::mprotect_ring_record(mm_key, tid, start, end, prot, 0);
        return 0;
    }
    if prot & !0x7u64 != 0 {
        crate::memory::space::mprotect_ring_record(mm_key, tid, start, end, prot, EINVAL);
        return EINVAL;
    }
    // PROT_WRITE on a MAP_SHARED file mapping whose descriptor is not
    // open for writing is EACCES (Linux mprotect: `(newflags &
    // ~(newflags >> 4)) & VM_ACCESS_FLAGS` -- VMA_MAYWRITE was cleared at
    // mmap time when f_mode lacked FMODE_WRITE; mprotect01 checks it).
    // The OpenFile lock is taken with NO mm lock held: an OpenFile holder
    // may fault (needing mm read) while we would hold mm write and wait
    // for its lock -- that inversion is a deadlock. The VMA list is read
    // under its own lock only; a racing unmap can make us answer EACCES
    // for a range that is about to disappear (Linux races the same way).
    if (prot & 2) != 0 {
        const O_ACCMODE: u64 = 0o3;
        let shared_files: alloc::vec::Vec<alloc::sync::Arc<crate::sync::spinlock::SpinLock<crate::fs::vfs::OpenFile>>> =
            with_current_process(|p| {
                p.mm.vmas.lock().vmas.iter()
                    .filter(|v| v.start < end && v.end > start
                        && (v.flags & crate::memory::vma::MAP_SHARED) != 0)
                    .filter_map(|v| match &v.kind {
                        crate::memory::vma::VmaKind::File { file, .. } => Some(file.clone()),
                        _ => None,
                    })
                    .collect()
            });
        for f in shared_files {
            if f.lock().flags & O_ACCMODE == 0 {
                crate::memory::space::mprotect_ring_record(mm_key, tid, start, end, prot, EACCES);
                return EACCES;
            }
        }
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

    // PROT_NONE means "no user access". update_prot_4k always sets USER
    // from the flags it is handed, and on x86 a present+user PTE is
    // readable -- so PROT_NONE must pass NONE, clearing USER (Linux
    // encodes this as _PAGE_PROTNONE). The PTE stays PRESENT: the frame is
    // kept and a later mprotect restores it; a user access faults as a
    // protection violation and the handler raises SIGSEGV (mprotect02).
    let pt_flags = if prot == 0 {
        PageTableFlags::NONE
    } else {
        prot_to_flags(prot)
    };
    // Page-level write-sharing classification. A private page that some
    // other PTE (fork sibling, DSO cache, shared install) also references
    // must never gain a WRITABLE PTE in place: the write would mutate the
    // sibling's page. Such leaves stay read-only and carry the COW
    // sentinel, so the store faults into `cow_write_fault`, which copies
    // (and only flips in place when the refcount proves sole ownership).
    // MAP_SHARED ranges (and Shm/Device kinds, whose VMAs carry no
    // MAP_SHARED bit) are genuinely shared and stay writable: every
    // mapper must observe the stores (Wayland client buffers).
    let vma_snapshot: alloc::vec::Vec<(u64, u64, bool, bool)> = with_current_process(|p| {
        p.mm.vmas.lock().vmas.iter()
            .filter(|v| v.start < end && v.end > start)
            .map(|v| {
                let shared_like = (v.flags & crate::memory::vma::MAP_SHARED) != 0
                    || matches!(
                        v.kind,
                        crate::memory::vma::VmaKind::Shm { .. }
                            | crate::memory::vma::VmaKind::Device { .. }
                    );
                let file_backed = matches!(
                    v.kind,
                    crate::memory::vma::VmaKind::File { .. }
                        | crate::memory::vma::VmaKind::MappedFile { .. }
                );
                (v.start, v.end, shared_like, file_backed)
            })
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
        let mut flags = pt_flags;
        if flags.contains(PageTableFlags::WRITABLE) {
            let (shared_like, file_backed) = vma_snapshot
                .iter()
                .find(|&&(s, e, _, _)| page >= s && page < e)
                .map(|&(_, _, sh, fb)| (sh, fb))
                .unwrap_or((false, false));
            if !shared_like {
                let leaf = crate::memory::space::probe_leaf_pte(cr3, page);
                // Private file pages stay RO even when exclusively owned:
                // ld.so's RELRO READ->RW->READ dance must never let
                // relocation stores land in the DSO cache frame.
                let mut keep_ro = file_backed;
                if let Some((fbits, phys)) = leaf {
                    if fbits & PageTableFlags::PRESENT.bits() != 0
                        && fbits & PageTableFlags::SHARED.bits() == 0
                    {
                        let refcount = crate::memory::frame::page_refcount(phys >> 12);
                        if fbits
                            & (PageTableFlags::COW.bits()
                                | PageTableFlags::COUNTED_SHARED.bits()
                                | PageTableFlags::FILE_CACHE.bits())
                            != 0
                            || refcount > 1
                        {
                            keep_ro = true;
                        }
                    }
                }
                if keep_ro {
                    flags &= !PageTableFlags::WRITABLE;
                    // Mark the COW sentinel on a present leaf: the next
                    // store faults into cow_write_fault's copy branch
                    // instead of the !has_cow flip-in-place arm.
                    if let Some((fbits, _)) = leaf {
                        if fbits & PageTableFlags::PRESENT.bits() != 0 {
                            flags |= PageTableFlags::COW;
                        }
                    }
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
    // Overflow-checked end (Linux do_munmap: `start + len <= start` is
    // EINVAL). Before the vma.rs guards, a wrapped sum inverted the range
    // and remove_range split a VMA into overlapping kept pieces; even with
    // them, munmap would return success while unmapping nothing.
    let end = match addr.checked_add(len as u64).and_then(checked_page_up) {
        Some(e) => e,
        None => return EINVAL,
    };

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
    #[cfg(feature = "trace_syscalls")]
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
    let mut video_release: alloc::vec::Vec<u64> = alloc::vec::Vec::new();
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
            // The intermediate tables used to be left in place here: they are
            // shared with sibling mappings, so a blind free would be fatal.
            // The bottom-up reclaim below is not blind -- it detaches a table
            // only when every one of its entries is non-present and
            // address-free (a present sibling entry keeps it) and the address
            // space is sole-owned -- so the tables this unmap empties are now
            // returned too instead of accumulating across device
            // mmap/munmap churn.
            //
            // Split any huge PMD first (docs/thp-maprange-audit.md row 15,
            // sketch 5): `map_range` coalesces aligned >=2MiB device spans
            // into 2M leaves, and `unmap_4k` below silently no-ops over a
            // huge PMD -- the VMA would be gone while the device PTEs stayed
            // mapped (later teardown then walks them with no VMA to classify
            // them). Frames are not freed either way: they belong to the
            // device. `split_huge_range` locks FRAME_ALLOCATOR internally,
            // so drop ours across it.
            drop(alloc);
            crate::memory::space::split_huge_range(cr3, v.start, v.end, HHDM_BASE.0);
            alloc = FRAME_ALLOCATOR.lock();
            let mut mapper = mapper_for(cr3);
            let mut page = v.start;
            while page < v.end {
                if mapper.unmap_4k(VirtAddr(page)).is_ok() {
                    invlpg(page);
                }
                page += PAGE_SIZE;
            }
            // Video capture buffer mapping? Defer the registry release:
            // releasing the last mapping frees frames, which takes
            // FRAME_ALLOCATOR -- still held here. Collected and released after
            // the loop's final flush (flush-before-free ordering).
            video_release.push(phys);
            // Decrement the dumb buffer's live-mmap count. The frames are not
            // freed here: they belong to the DRM device, which returns them to
            // the allocator in `handle_destroy_dumb` only once `map_count`
            // reaches zero (so a buffer destroyed while still mapped is not
            // handed back while userspace PTEs still point at it).
            // Deadlock fix F1 (artifacts/deadlock-rca3 §1.7): never take
            // GLOBAL_DRM (or retry_deferred_close, which re-takes it) while
            // holding FRAME_ALLOCATOR - the DRM destroy path takes them in
            // the opposite order. Release FRAME for this bookkeeping only.
            let dev_phys = phys;
            drop(alloc);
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
            crate::dprintln!(
                "[munmap dev] {:#x}..{:#x} phys={:#x} PTEs cleared (frames left to the DRM device)",
                v.start, v.end, dev_phys
            );
            // The PTE clears above may have emptied whole PT/PD/PDPT pages:
            // detach them bottom-up into the same post-flush batch as
            // `unmap_user_range` (sole-owner check and the huge-PMD rule live
            // in the helper). FRAME_ALLOCATOR is deliberately not held: the
            // helper only detaches and batches, but its put path takes
            // GLOBAL_ZERO_FRAME and FRAME must never nest around that.
            crate::memory::space::reclaim_empty_tables_range(
                cr3,
                v.start,
                v.end,
                HHDM_BASE.0,
                &mut pending_free,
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
        Some(p) => { let _ = crate::memory::space::flush_then_free(&p, &pending_free); },
        None => crate::memory::space::free_frame_batch(&pending_free),
    }
    // Video mappings unmapped above: PTEs are cleared and the remote flush
    // has run, so the registry entries can go (the last release frees the
    // v4l2 frames). No lock is held here.
    for phys in video_release {
        crate::drivers::media::v4l2::release_mapping(phys);
    }
    0
}

/// Source-VMA snapshot for `sys_mremap` (the `vma_lookup` result fields
/// this kernel needs). Taken and re-taken under the mm lock.
struct MremapVma {
    prot: u64,
    flags: u64,
    kind: VmaKind,
    cr3: shared::memory::address::PhysAddr,
    sealed: bool,
    start: u64,
    end: u64,
}

/// `vma_lookup` shape: the VMA containing `addr`, mid-VMA accepted.
fn mremap_vma_lookup(addr: u64) -> Option<MremapVma> {
    with_current_process(|p| {
        let vg = p.mm.vmas.lock();
        let vma = vg.find(addr)?;
        Some(MremapVma {
            prot: vma.prot,
            flags: vma.flags,
            kind: vma.kind.clone(),
            cr3: p.cr3,
            sealed: vma.is_sealed(),
            start: vma.start,
            end: vma.end,
        })
    })
}

pub(super) fn sys_mremap(
    old_addr: u64,
    old_size: usize,
    new_size: usize,
    flags: u64,
    new_addr: u64,
) -> u64 {
    const MREMAP_MAYMOVE: u64 = 1;
    const MREMAP_FIXED: u64 = 2;
    const MREMAP_DONTUNMAP: u64 = 4;

    // Flag rules, Linux v6.12 mm/mremap.c SYSCALL_DEFINE5: unknown bits,
    // FIXED without MAYMOVE, and DONTUNMAP that resizes or cannot move are
    // all EINVAL.
    if flags & !(MREMAP_MAYMOVE | MREMAP_FIXED | MREMAP_DONTUNMAP) != 0 {
        return EINVAL;
    }
    if (flags & MREMAP_FIXED) != 0 && (flags & MREMAP_MAYMOVE) == 0 {
        return EINVAL;
    }
    if (flags & MREMAP_DONTUNMAP) != 0
        && ((flags & MREMAP_MAYMOVE) == 0 || old_size != new_size)
    {
        return EINVAL;
    }
    if old_addr % PAGE_SIZE != 0 {
        return EINVAL;
    }
    // `old_size == 0` is Linux's shared-mapping "duplicate" special case;
    // this kernel has no equivalent path (documented gap).
    if old_size == 0 || new_size == 0 {
        return EINVAL;
    }

    // Page-rounded sizes must not wrap (a wrapped size aliases 0).
    let old_aligned_size = match checked_page_up(old_size as u64) {
        Some(v) if v != 0 => v,
        _ => return EINVAL,
    };
    let new_aligned_size = match checked_page_up(new_size as u64) {
        Some(v) if v != 0 => v,
        _ => return EINVAL,
    };
    // The old range bounds the split, the copy and the unmap, and it must
    // stay in the user half (past USER_TOP are the shared kernel tables:
    // the move path's `unmap_4k` would clear live kernel PTEs).
    let old_end = match old_addr.checked_add(old_aligned_size) {
        Some(e) if e <= crate::memory::vma::USER_TOP => e,
        _ => return EINVAL,
    };
    let fixed = (flags & MREMAP_FIXED) != 0;
    let dontunmap = (flags & MREMAP_DONTUNMAP) != 0;
    // Bytes actually moved: a FIXED remap first shrinks the source tail to
    // new_len when new_len is smaller (Linux mremap_to), so the VMA-backed
    // range is min(old, new). `move_end <= old_end`: no overflow.
    let move_len = old_aligned_size.min(new_aligned_size);
    let move_end = old_addr + move_len;
    // FIXED destination: page-aligned, representable, user half, and not
    // overlapping the source (Linux mremap_to rejects overlap with EINVAL).
    let fixed_end = if fixed {
        if new_addr % PAGE_SIZE != 0 {
            return EINVAL;
        }
        match new_addr.checked_add(new_aligned_size) {
            Some(e) if e <= crate::memory::vma::USER_TOP => {
                if old_end > new_addr && e > old_addr {
                    return EINVAL;
                }
                Some(e)
            }
            _ => return EINVAL,
        }
    } else {
        None
    };

    let mm_arc = with_current_process(|p| p.mm_lock.clone());

    // Phase 1: validate the source BEFORE any destructive FIXED teardown.
    // Linux's syscall does vma_lookup + can_modify_vma first (no VMA ->
    // EFAULT, sealed -> EPERM) and mremap_to only then unmaps the
    // destination; the moved range is also bounded here so an invalid
    // source cannot destroy the destination.
    let (shrink_end, vma_end) = {
        let _mm_guard = mm_arc.write();
        let Some(vma) = mremap_vma_lookup(old_addr) else {
            return EFAULT;
        };
        // mseal: any modification of a sealed VMA is EPERM (Linux can_modify_vma).
        if vma.sealed {
            return EPERM;
        }
        // Linux's DONTUNMAP zero-refault semantics are private-anon only
        // here: no other kind has a safe demand-install (documented subset).
        if dontunmap
            && (!matches!(&vma.kind, VmaKind::Anonymous)
                || (vma.flags & crate::memory::vma::MAP_SHARED) != 0)
        {
            return EINVAL;
        }
        // Same length: the lookup above (plus the mseal check) is the whole
        // validation, as in Linux.
        if !fixed && !dontunmap && old_aligned_size == new_aligned_size {
            return old_addr;
        }
        let shrink = !fixed && !dontunmap && new_aligned_size < old_aligned_size;
        // The range to move must be VMA-backed (Linux vma_to_resize:
        // beyond vm_end - addr is EFAULT).
        if !shrink && move_end > vma.end {
            return EFAULT;
        }
        // A shrink unmaps the source tail [old+new, old_end). Clamp it to
        // the VMA end exactly like Linux vma_to_resize clamps old_len to
        // vm_end - addr: an over-long old_size must never unmap the VMA
        // that follows the source. `None` means the shrink target already
        // reaches the VMA end; fall through to the move path, which bounds
        // it (move_end > vm_end -> EFAULT) instead of unmapping past it.
        let shrink_end = if shrink {
            let e = vma.end.min(old_end);
            if e > old_addr + new_aligned_size {
                Some(e)
            } else {
                None
            }
        } else {
            None
        };
        (shrink_end, vma.end)
    };
    if let Some(shrink_end) = shrink_end {
        let tail_start = old_addr + new_aligned_size;
        let r = sys_munmap(tail_start, (shrink_end - tail_start) as usize);
        return if r != 0 { r } else { old_addr };
    }

    // Phase 2: FIXED teardown, only after the source validated. sys_munmap
    // takes the mm lock itself and owns the device-frame teardown, so no
    // guard is held here. The destination was checked not to overlap the
    // source above; the source tail is clamped to the source VMA so an
    // over-long old_size can never unmap the VMA that follows it.
    if fixed_end.is_some() {
        let r = sys_munmap(new_addr, new_aligned_size as usize);
        if r != 0 {
            return r;
        }
        if old_aligned_size > new_aligned_size && vma_end > move_end {
            let tail_end = vma_end.min(old_end);
            if tail_end > move_end {
                let r = sys_munmap(move_end, (tail_end - move_end) as usize);
                if r != 0 {
                    return r;
                }
            }
        }
    }

    // Phase 3: retake mm-write and revalidate the snapshot before any
    // insert/copy (phase 2 released the lock). A concurrent change between
    // the phases fails here; the FIXED teardown is then already done, the
    // same window Linux has between its do_munmap and vma_to_resize.
    let _mm_guard = mm_arc.write();
    let vma = match mremap_vma_lookup(old_addr) {
        Some(v) => v,
        None => return EFAULT,
    };
    if vma.sealed {
        return EPERM;
    }
    if dontunmap
        && (!matches!(&vma.kind, VmaKind::Anonymous)
            || (vma.flags & crate::memory::vma::MAP_SHARED) != 0)
    {
        return EINVAL;
    }
    if move_end > vma.end {
        return EFAULT;
    }
    let (vma_prot, vma_flags, vma_kind, cr3, vma_start) =
        (vma.prot, vma.flags, vma.kind, vma.cr3, vma.start);

    // Expand in place when the range ends at the VMA end and the grown
    // range is free (Linux vma_expandable + vma_merge_extend). The VMA end
    // is written directly below, so the range must end at/below USER_TOP.
    if !fixed && !dontunmap {
        if let Some(expand_end) = old_addr
            .checked_add(new_aligned_size)
            .filter(|&e| e <= crate::memory::vma::USER_TOP)
        {
            let can_expand_in_place = vma.end == move_end
                && with_current_process(|p| {
                    !p.mm.vmas.lock().vmas.iter().any(|v| v.start < expand_end && v.end > move_end)
                });
            if can_expand_in_place {
                let inserted = with_current_process(|p| {
                    let mut vg = p.mm.vmas.lock();
                    let found = match vg.vmas.iter_mut().find(|v| v.contains(old_addr)) {
                        Some(vma) => {
                            vma.end = expand_end;
                            true
                        }
                        None => false,
                    };
                    // Direct field write: VmaList validates only inside its
                    // own methods, so validate here under the same lock.
                    if found {
                        vg.validate();
                    }
                    found
                });
                if inserted {
                    map_demand_range(cr3, move_end, expand_end, prot_to_flags(vma_prot), &mut crate::memory::LockedFrameAllocator);
                    return old_addr;
                }
            }
        }
    }

    if (flags & MREMAP_MAYMOVE) == 0 {
        return ENOMEM;
    }

    // Split any 2MiB huge PMDs in the moved range BEFORE probing/copying/
    // unmapping (mm-write held): probe_leaf_pte then reports real 4K
    // leaves and the unmap loop can actually clear the source. Split
    // failure (PT-frame OOM) would strand a stale huge PMD at old_addr
    // now also mapped at new_base -- fail ENOMEM before any mutation.
    if !crate::memory::space::split_huge_range(cr3, old_addr, move_end, HHDM_BASE.0) {
        return ENOMEM;
    }

    // Destination base and end: the FIXED address (already unmapped
    // above), or a gap-search range from mmap_base.
    let (new_base, new_vma_end) = match fixed_end {
        Some(end) => (new_addr, end),
        None => match with_current_process(|p| {
            let vg = p.mm.vmas.lock();
            let base = vg
                .find_range(p.mmap_base.0, new_aligned_size)
                .unwrap_or(p.mmap_base.0);
            match base.checked_add(new_aligned_size) {
                Some(end) => {
                    p.mmap_base = VirtAddr(end);
                    Ok((base, end))
                }
                None => Err(()),
            }
        }) {
            Ok(x) => x,
            Err(_) => return ENOMEM,
        },
    };

    // The moved range keeps its backing identity, shifted by how far into
    // the old VMA it started (Linux move_vma's new_pgoff).
    let new_kind = shifted_kind(&vma_kind, old_addr - vma_start);
    let inserted = with_current_process(|p| {
        let mut vg = p.mm.vmas.lock();
        let ok = vg
            .insert(Vma {
                start: new_base,
                end: new_vma_end,
                prot: vma_prot,
                flags: vma_flags,
                kind: new_kind,
            })
            .is_ok();
        if ok {
            vg.validate();
        }
        ok
    });
    if !inserted {
        return ENOMEM;
    }

    // Destination huge-PMD guard (§16.14): the destination is VMA-free, but
    // a huge PMD can outlive its VMA (the documented device-munmap /
    // fixed-shmat exceptions). Split before the 4K copy so map_range never
    // walks a huge entry; on OOM drop the new VMA and fail without touching
    // the old range.
    if !crate::memory::space::split_huge_range(cr3, new_base, new_base + move_len, HHDM_BASE.0) {
        let _ = with_current_process(|p| p.mm.vmas.lock().remove_range(new_base, new_vma_end));
        return ENOMEM;
    }

    // Move existing populated pages from old_addr to new_base. On failure
    // roll the destination back and fail with the old range fully intact:
    // `unmap_4k` only clears PTEs (it drops no frame reference), and every
    // reference still belongs to the old range, so clearing the new PTEs
    // restores the pre-mremap state exactly (never unmap source pages whose
    // destination copy failed).
    let mut copy_failed_at = None;
    for page_idx in 0..(move_len / PAGE_SIZE) {
        let src_va = old_addr + page_idx * PAGE_SIZE;
        let dst_va = new_base + page_idx * PAGE_SIZE;

        if let Some((pte_flags, phys_addr)) = crate::memory::space::probe_leaf_pte(cr3, src_va) {
            let page_flags = PageTableFlags::from_bits(pte_flags);
            // Only a present leaf or a demand placeholder carries state.
            // An all-zero (never faulted) entry must not be copied:
            // map_range(phys 0, flags 0) would install a PRESENT supervisor
            // mapping to physical 0 instead of leaving the page
            // demand-fillable. Other non-present words (COW sentinel) are
            // transient under mm-write and left to the unmap below.
            if !page_flags.contains(PageTableFlags::PRESENT)
                && !page_flags.contains(PageTableFlags::DEMAND_PAGING)
            {
                continue;
            }
            let mut mapper = mapper_for(cr3);
            if mapper
                .map_range(
                    &mut crate::memory::LockedFrameAllocator,
                    VirtAddr(dst_va),
                    PhysAddr(phys_addr),
                    PAGE_SIZE as usize,
                    page_flags,
                )
                .is_err()
            {
                copy_failed_at = Some(dst_va);
                break;
            }
            // The destination can be a reused gap: drop any stale TLB
            // translation for the page just installed.
            invlpg(dst_va);
        }
    }
    if let Some(failed_at) = copy_failed_at {
        let mut mapper = mapper_for(cr3);
        let mut va = new_base;
        while va < failed_at {
            let _ = mapper.unmap_4k(VirtAddr(va));
            invlpg(va);
            va += PAGE_SIZE;
        }
        let _ = with_current_process(|p| p.mm.vmas.lock().remove_range(new_base, new_vma_end));
        return ENOMEM;
    }

    // Demand map remaining space in new region.
    if new_aligned_size > move_len {
        let rem_start = new_base + move_len;
        let rem_end = new_vma_end;
        map_demand_range(cr3, rem_start, rem_end, prot_to_flags(vma_prot), &mut crate::memory::LockedFrameAllocator);
    }

    // Unmap the old range without releasing physical frames that were
    // moved: `unmap_4k` clears the PTE and drops no reference; the
    // destination PTE now owns it.
    {
        // Scoped so the Mapper's `&mut` view of the root is gone before
        // the demand reinstall below creates its own.
        let mut mapper = mapper_for(cr3);
        for page_idx in 0..(move_len / PAGE_SIZE) {
            let src_va = old_addr + page_idx * PAGE_SIZE;
            let _ = mapper.unmap_4k(VirtAddr(src_va));
            invlpg(src_va);
        }
    }

    if dontunmap {
        // Linux MREMAP_DONTUNMAP: the old VMA stays; its moved pages are
        // gone, so accesses fault fresh zero pages. Reinstall demand
        // placeholders (private anon only, checked above).
        map_demand_range(cr3, old_addr, move_end, prot_to_flags(vma_prot), &mut crate::memory::LockedFrameAllocator);
    } else {
        // Remove the moved range from the old VMA(s).
        let _ = with_current_process(|p| p.mm.vmas.lock().remove_range(old_addr, move_end));
    }

    // Remote siblings may hold stale translations for the old range (PTEs
    // just cleared) and for the destination (a reused gap can have mapped a
    // different frame). Nothing is freed on this path, so flushing now --
    // still under mm-write -- is enough; any later release of these frames
    // must not run before this flush (coherence audit F3).
    if let Some(p) = crate::memory::space::current_proc_arc() {
        let _ = crate::memory::space::flush_then_free(&p, &[]);
    }

    new_base
}

pub(super) fn sys_brk(addr: u64) -> u64 {
    // cgroup v2 memory controller: growth charge (failure returns the
    // current brk, per brk(2) semantics).
    if addr != 0 {
        let (cur, cg) = with_current_process(|p| (p.heap_brk.0, p.cgroup.clone()));
        if cur != 0 && addr > cur {
            // `addr` may still be past USER_TOP here (rejected below):
            // checked rounding so a huge value cannot overflow-panic a
            // debug build inside `align_up`.
            let add = checked_page_up(addr)
                .unwrap_or(0)
                .saturating_sub(align_up(cur, PAGE_SIZE));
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

        // Linux returns the current brk for brk > TASK_SIZE. Here it also
        // keeps every `align_up(addr)` below from wrapping: a wrapped
        // end_page used to store an unrepresentable brk, and the next shrink
        // then aligned that back to 0, removed nothing, and wrote
        // `heap.end = addr` -- an inverted heap VMA (debug validate panic;
        // corrupt scans in release).
        if addr > crate::memory::vma::USER_TOP {
            return (current_brk, Vec::new());
        }

        let mut shrink_ranges = Vec::new();
        if addr > current_brk {
            // `addr <= USER_TOP` here, so neither rounding can wrap.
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
                    // Validate under the same lock: the table is mutated
                    // directly here, outside VmaList's own methods.
                    vg.validate();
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
            // Direct field write (bypasses VmaList's own validate): the
            // removal above already dropped everything at/below `addr`'s
            // page, so `addr > v.start` here; clamp anyway so no path can
            // write an empty/inverted heap VMA.
            if let Some(v) = vg.heap_mut() {
                // Shrink-only: `addr > v.start` alone let this EXTEND a heap
                // VMA over a later one when the heap is split across several
                // VMAs (observed live: VmaList overlap panic). Never write an
                // end beyond the current one here.
                if addr > v.start && addr < v.end {
                    v.end = addr;
                }
            }
            vg.validate();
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
            Some(p) => { let _ = crate::memory::space::flush_then_free(&p, &pending_free); },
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
    const MADV_PAGEOUT: i32 = 21;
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
    // Checked end (Linux madvise: an overflowing `addr + len` is EINVAL);
    // a wrapped sum could otherwise turn a huge request into a one-page one.
    let end = match addr.checked_add(length as u64).and_then(checked_page_up) {
        Some(e) => e,
        None => return EINVAL,
    };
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
            // refault from the file. Take mm-write BEFORE snapshotting
            // VMAs so concurrent mmap/munmap/mprotect cannot race the
            // pieces list (TOCTOU could wipe a newly mapped live page).
            let mm_arc = with_current_process(|p| p.mm_lock.clone());
            let _mm_guard = mm_arc.write();
            if with_current_process(|p| range_madvise_seal_denied(p, start, end, advice)) {
                return EPERM;
            }
            let pieces: alloc::vec::Vec<(u64, u64, u64)> = with_current_process(|p| {
                let mut out = alloc::vec::Vec::new();
                for v in &p.mm.vmas.lock().vmas {
                    // Linux MADV_DONTNEED keeps MAP_SHARED content: shared
                    // pages (anon/tmpfs or dirty file-backed) are owned by
                    // the mapping, not this process, so unmapping and
                    // reinstalling demand entries would silently wipe live
                    // shared buffers (Chromium's IPC/allocator relies on
                    // this). Private mappings are discarded as before.
                    if v.flags & crate::memory::vma::MAP_SHARED != 0 {
                        static NSK: core::sync::atomic::AtomicU32 =
                            core::sync::atomic::AtomicU32::new(0);
                        let n = NSK.fetch_add(
                            ((v.end - v.start) / 4096 + 1) as u32,
                            core::sync::atomic::Ordering::Relaxed,
                        );
                        if n < 32 {
                            crate::dprintln!(
                                "[madvise] DONTNEED skip shared vma {:#x}-{:#x}",
                                v.start, v.end
                            );
                        }
                        continue;
                    }
                    let s = v.start.max(start);
                    let e = v.end.min(end);
                    if s < e {
                        out.push((s, e, v.prot));
                    }
                }
                out
            });
            for (s, e, prot) in pieces {
                let to_free = crate::memory::space::unmap_user_range(s, e, HHDM_BASE.0);
                match crate::memory::space::current_proc_arc() {
                    Some(p) => { let _ = crate::memory::space::flush_then_free(&p, &to_free); },
                    None => crate::memory::space::free_frame_batch(&to_free),
                }
                let pt_flags = if prot == 0 {
                    PageTableFlags::NONE
                } else {
                    prot_to_flags(prot)
                };
                crate::memory::space::map_demand_range(cr3, s, e, pt_flags, &mut crate::memory::LockedFrameAllocator);
            }
            0
        }
        MADV_PAGEOUT => {
            crate::memory::swap::pageout_current_range(start, end);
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
    // Checked rounding: `align_up` itself overflow-panics in a debug
    // build for len near u64::MAX (release wraps to 0 and the check
    // below would catch it).
    let aligned = match checked_page_up(len as u64) {
        Some(v) => v,
        None => return EINVAL,
    };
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
    // Checked end: a wrapped sum underflows `end - addr` into a huge
    // npages (capacity-overflow panic or bogus EFAULT). Linux answers
    // ENOMEM for a range it cannot represent.
    let end = match addr.checked_add(length as u64).and_then(checked_page_up) {
        Some(e) => e,
        None => return ENOMEM,
    };
    let npages = ((end - addr) / PAGE_SIZE) as usize;
    // `is_user_range` alone accepts a null pointer (0 < USER_ADDR_LIMIT);
    // the destination must be non-null for the slice construction below.
    if vec_ptr == 0 || !validate_user_write_range(vec_ptr, npages) {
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
            // SAFETY: vec_ptr is non-null (checked above) and u8 has
            // alignment 1; validate_user_write_range confirmed every page
            // covering [vec_ptr, vec_ptr + npages) is PRESENT, USER and
            // WRITABLE in the current address space, so the npages-byte
            // slice lies entirely inside a valid user mapping.
            let user_buf = unsafe { core::slice::from_raw_parts_mut(vec_ptr as *mut u8, bytes.len()) };
            user_buf.copy_from_slice(&bytes);
            0
        }
    }
}

pub(super) fn sys_msync(addr: u64, length: usize, flags: i32) -> u64 {
    // Linux uapi: MS_ASYNC=1, MS_INVALIDATE=2, MS_SYNC=4.
    const MS_ASYNC: i32 = 1;
    const MS_INVALIDATE: i32 = 2;
    const MS_SYNC: i32 = 4;
    // Linux msync validation order (mm/msync.c): unknown flags, then
    // alignment, then ASYNC|SYNC together, then the zero-length success.
    // Notably Linux does NOT require MS_ASYNC or MS_SYNC to be present:
    // MS_INVALIDATE alone (and flags == 0) is a valid walk, and len == 0
    // returns 0. Only MS_ASYNC|MS_SYNC together is EINVAL.
    if flags & !(MS_ASYNC | MS_INVALIDATE | MS_SYNC) != 0 {
        return EINVAL;
    }
    if addr % PAGE_SIZE != 0 {
        return EINVAL;
    }
    if (flags & MS_ASYNC) != 0 && (flags & MS_SYNC) != 0 {
        return EINVAL;
    }
    if length == 0 {
        return 0;
    }
    let start = addr;
    // Checked end (Linux msync: an overflowing range is ENOMEM): a wrapped
    // sum could round to `start` and make msync succeed without syncing.
    let end = match addr.checked_add(length as u64).and_then(checked_page_up) {
        Some(e) => e,
        None => return ENOMEM,
    };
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
    // Only MS_SYNC performs writeback (Linux: vfs_fsync_range on shared file
    // mappings); MS_ASYNC starts no I/O and MS_INVALIDATE only drops cached
    // pages. The write is clamped to the file's size -- writeback never
    // extends a file (LTP mmap01: writes past EOF stay out of the file).
    if (flags & MS_SYNC) != 0 {
        for (file, file_start, va_start, va_end) in &targets {
            let cache_id = crate::fs::vfs::vnode_cache_id(&file.lock().vnode);
            if let Some(cid) = cache_id {
                crate::memory::filemmap::msync_writeback_range(cid, *file_start, *file_start + (va_end - va_start));
            }
        }
    }
    // MS_INVALIDATE on a VM_LOCKED mapping is EBUSY in Linux; mlock is a
    // no-op here, so there is no locked mapping to report.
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
    let of = match with_current_process(|p| p.files.lock().fd_table.get(fd as usize).cloned().flatten()) {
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
    // Read-only mm access, scoped to the VMA check only: the Arc above
    // keeps the Mm alive even if the target execs or exits (teardown needs
    // mm-write), and MADV_WILLNEED's prefetch does file I/O that can PARK -
    // holding the mm read across that park is the documented leak window
    // (AGENTS §16.16, mm-hold-fix §6.1).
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
        let covered = {
            let _g = mm_lock.read();
            mm.vmas.lock().covers(s, e)
        };
        if !covered {
            return if done == 0 { ENOMEM } else { done };
        }
        if advice == MADV_WILLNEED {
            prefetch_target_file_range(&mm, base, end);
        }
        done += len;
    }
    done
}
