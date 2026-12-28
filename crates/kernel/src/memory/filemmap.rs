//! File-backed mmap (design: docs/superpowers/specs/2026-08-12-smp-scheduler-design.md)
//!
//! ## Demand-paging model
//!
//! `mmap_file()` records a VMA and returns the reserved address range WITHOUT
//! installing any page-table entries.  The first access to any page in the range
//! triggers a page fault which calls `file_demand_paging_fault()` to:
//!   1. find the covering File VMA,
//!   2. calculate the file offset (with overflow checks),
//!   3. consult the DSO cache: hit → map the cached frame; miss → read up to
//!      PAGE_SIZE bytes from the file (cursor-free) and insert the fresh frame,
//!   4. zero-fill the remainder (partial last page / beyond-EOF),
//!   5. install the PTE with the FILE_CACHE bit set.
//!
//! ## MAP_FIXED
//! MAP_FIXED replaces any existing mapping in the range: the covered VMAs are
//! removed and their PTEs torn down under the mm write lock before the new VMA
//! is inserted (mseal: a sealed overlap is EPERM and nothing is replaced).
//!
//! ## MAP_SHARED
//! MAP_SHARED file pages map the shared cached frame writable in place. Dirty
//! pages (hardware PTE DIRTY bit set by a write) are queued by the unmap /
//! teardown walks and flushed outside the mm lock (`space::drain_deferred_
//! writebacks` -> `writeback_file_page`); msync(2) writes them back
//! synchronously (`msync_writeback_range`).

use alloc::sync::Arc;
use crate::sync::spinlock::SpinLock;
use crate::fs::vfs::{vnode_cache_id, OpenFile, VNode};
use crate::memory::dsocache;
use crate::memory::space::{
    demand_paging_fault_use_frame, demand_paging_fault_with_source, mark_cow,
    unmap_user_range,
};
use crate::memory::vma::{Vma, VmaKind, MAP_PRIVATE};
use crate::memory::FRAME_ALLOCATOR;
use shared::boot::boot_info::HHDM_BASE;
use shared::memory::address::{align_down, align_up, PhysAddr, PAGE_SIZE};
use shared::memory::allocator::FrameAllocator;
use shared::memory::flags::{prot_to_flags, PageTableFlags};

/// Global side-table that keeps file-backed mmap regions alive after close(fd).
///
/// VNode types that are seekable, pageable, regular files (not dirs/pipes/dev).
fn is_regular_vnode(v: &VNode) -> bool {
    match v {
        // A directory FsNode passed this check before, so mmap(dirfd)
        // fabricated demand entries that faulted unresolvably on touch.
        VNode::FsNode { node, .. } => !node.is_dir(),
        VNode::InitrdFile { .. } | VNode::BlockFile { .. } => true,
        _ => false,
    }
}

/// Resolves an fd to its OpenFile in the current process's fd table.
/// `current_thread()` returns an Arc clone — the per-CPU current slot is not
/// disturbed; no `set_current_thread` call is needed after this.
fn openfile_from_fd(fd: u32) -> Option<alloc::sync::Arc<SpinLock<OpenFile>>> {
    let t = crate::tasks::current_thread()?;
    let proc = t.lock().process.clone();
    let p = proc.lock();
    p.files.lock().fd_table.get(fd as usize)?.clone()
}

/// Full POSIX mmap signature: `mmap(addr, len, prot, flags, fd, offset)`.
/// Returns the mapped virtual address, or an encoded errno on failure.
///
/// No physical frames or page-table entries are installed here.  The VMA is
/// recorded; PTEs are populated lazily on the first page fault.
pub fn mmap_file(
    addr: u64,
    len: usize,
    prot: u64,
    flags: u64,
    fd: u32,
    offset: u64,
) -> u64 {
    use crate::syscalls::{EINVAL, EBADF, ENOMEM, EEXIST, EPERM, EACCES};
    use crate::memory::vma::{PROT_READ, PROT_WRITE, PROT_EXEC, MAP_FIXED, MAP_SHARED};

    // ponytail: no per-mmap log (every frame/process startup spams serial).
    if len == 0 {
        return EINVAL;
    }

    // Validate prot — only defined bits are accepted.
    let valid_prot = PROT_READ | PROT_WRITE | PROT_EXEC;
    if prot & !valid_prot != 0 {
        return EINVAL;
    }
    // Linux do_mmap: `switch (flags & MAP_TYPE) { ... default: return
    // -EINVAL; }` (MAP_TYPE = 0x3). Neither MAP_SHARED nor MAP_PRIVATE
    // is EINVAL, for file-backed and anonymous mappings alike; the
    // probe's mmap06 case maps a valid fd with flags == 0.
    if flags & 0x3 == 0 {
        return EINVAL;
    }
    if flags & 0x40000 != 0 {
        // MAP_HUGETLB: no hugepages configured.
        return ENOMEM;
    }
    if offset % PAGE_SIZE as u64 != 0 {
        return EINVAL;
    }

    let aligned_len = align_up(len as u64, PAGE_SIZE);

    // Overflow-check: reject if addr + aligned_len would wrap.
    if (MAP_FIXED & flags) != 0 {
        if addr % PAGE_SIZE != 0 {
            return EINVAL;
        }
        if addr.checked_add(aligned_len).is_none() {
            return EINVAL;
        }
    }

    let file = match openfile_from_fd(fd) {
        Some(f) => f,
        None => return EBADF,
    };

    // Reject dirs / pipes / char devices.
    if !is_regular_vnode(&file.lock().vnode) {
        return EINVAL;
    }

    // mmap(2) access-mode check, matching Linux do_mmap's MAP_TYPE switch:
    // the requested protection must be backed by the descriptor's open
    // mode (f_mode). MAP_SHARED + PROT_WRITE needs FMODE_WRITE; every file
    // mapping needs FMODE_READ, because even a private writable mapping
    // reads the file to fill its pages. This is why mmap(PROT_READ) on an
    // O_WRONLY fd is EACCES at call time, not a successful mapping that
    // faults later (LTP mmap06).
    let access = {
        let f = file.lock();
        if f.is_path_handle() {
            // O_PATH has f_mode == 0: no data access at all (EBADF).
            return EBADF;
        }
        f.flags & 0o3
    };
    if (flags & MAP_SHARED) != 0 && (prot & PROT_WRITE) != 0 && access == 0 {
        // O_RDONLY fd, shared writable mapping: Linux EACCES.
        return EACCES;
    }
    if access == 1 {
        // O_WRONLY fd: no FMODE_READ -> EACCES for any file mapping.
        return EACCES;
    }

    // Record the VMA under mm-WRITE, held across the VMA-list mutation,
    // the PTE teardown of any replaced range, and the demand-placeholder
    // install below. The old order (mutate the VMA list under
    // process.lock(), only then take mm-write to unmap) left a window in
    // which a concurrent fault could snapshot the NEW VMA while the leaf
    // still held a frame installed under the OLD VMA — installs then
    // landed stale/wrong frames (or spurious-conflicted) at the VA.
    // Lock order mm_lock -> process.lock() -> FRAME_ALLOCATOR is the
    // established one (AGENTS.md §1); the guard is dropped before
    // MAP_POPULATE prefaulting, whose faults take mm-read (taking read
    // under our own write would self-deadlock).
    let t = crate::tasks::current_thread().expect("mmap with no current thread");
    let mm_arc = t.lock().mm_lock.clone();
    let _mm_guard = mm_arc.write();
    let (vaddr, need_unmap, cr3, res) = {
        let proc = t.lock().process.clone();
        let mut p = proc.lock();

        // Hold the VMA lock across the whole check/remove/insert
        // sequence (and the gap search below) so a concurrent fault
        // snapshot can never observe the half-updated list and a
        // concurrent mmap cannot steal the chosen gap (order:
        // mm-write -> process.lock() -> vmas).
        let mut vg = p.mm.vmas.lock();

        // mmap_base write is deferred until after the vg guard drops
        // below (guard borrows p.mm; process.lock is held throughout,
        // so the deferral is atomic w.r.t. other mmaps).
        let mut pending_bump: Option<u64> = None;
        let vaddr = if (flags & MAP_FIXED) != 0 {
            addr
        } else {
            // Gap allocation from mmap_base (wrap once), not a blind
            // bump: the bump marched into occupied reservations and
            // then failed every mmap with ENOMEM.
            let base = vg
                .find_range(p.mmap_base.0, aligned_len)
                .unwrap_or(p.mmap_base.0);
            let new_base = match base.checked_add(aligned_len) {
                Some(v) => v,
                None => return ENOMEM,
            };
            pending_bump = Some(new_base);
            base
        };

        // MAP_FIXED_NOREPLACE with aligned nonzero hint: EEXIST on overlap.
        if (flags & 0x100000) != 0 && (flags & MAP_FIXED) == 0 && addr != 0 && addr % PAGE_SIZE as u64 == 0 {
            let overlaps = vg.vmas.iter().any(|v| v.start < addr + aligned_len && addr < v.end);
            if overlaps {
                return EEXIST;
            }
        }

        // MAP_FIXED: silently tear down any existing mappings in the new range,
        // then (re)insert. The musl loader maps a whole DSO and then MAP_FIXEDs
        // individual segments over it, so replacement is required for POSIX.
        let need_unmap = if (flags & MAP_FIXED) != 0 {
            // mseal: replacing a sealed mapping is EPERM (Linux
            // can_modify_mm), checked before any removal.
            if vg.range_sealed(vaddr, vaddr + aligned_len) {
                return EPERM;
            }
            let removed = vg.remove_range(vaddr, vaddr + aligned_len);
            !removed.is_empty()
        } else {
            false
        };

        let vma = Vma {
            start: vaddr,
            end: vaddr + aligned_len,
            prot,
            flags,
            kind: VmaKind::File { file: file.clone(), offset },
        };

        let cr3 = p.cr3;
        let res = match vg.insert(vma) {
            Ok(_) => vaddr,
            Err(_) => ENOMEM,
        };
        drop(vg);
        if let Some(nb) = pending_bump {
            p.mmap_base = shared::memory::address::VirtAddr(nb);
        }

        (vaddr, need_unmap, cr3, res)
    };

    if need_unmap {
        // mm-write already held (acquired above, before the VMA-list
        // mutation); unmap_user_range's contract is mm-write first.
        let to_free = unmap_user_range(vaddr, vaddr + aligned_len, HHDM_BASE.0);
        match crate::memory::space::current_proc_arc() {
            Some(p) => { let _ = crate::memory::space::flush_then_free(&p, &to_free); },
            None => crate::memory::space::free_frame_batch(&to_free),
        }
    }

    if res == vaddr {
        let mut alloc = FRAME_ALLOCATOR.lock();
        crate::memory::space::map_demand_range(cr3, vaddr, vaddr + aligned_len, prot_to_flags(prot), &mut *alloc);
        drop(alloc);
        // Reload the running CR3 with its own PCID tag: a bare write_cr3(cr3)
        // zeroes the tag and with CR4.PCIDE flushes only PCID 0, leaving this
        // context's tagged entries stale while the shadow state assumes a
        // flush (audit H2).
        let _ = cr3;
        // SAFETY: reload of the running CR3, same context.
        <crate::arch::Current as crate::arch::Arch>::flush_all();
    }
    // mm-write guard drops here (end of scope): MAP_POPULATE prefaulting
    // faults take mm-read and must not run under our own write lock.
    drop(_mm_guard);

    if res == vaddr && (flags & 0x8000) != 0 {
        // MAP_POPULATE: prefault the range (errors ignored).
        let _ = crate::memory::space::validate_user_read_range(vaddr, aligned_len as usize);
    }

    res
}

/// Snapshot of the file-backed VMA covering `cr2`, taken under the
/// (captured) process lock. The fault path works from this snapshot
/// and re-verifies it after file I/O before installing (Ferrite
/// `fault_prepare` shape: same file Arc + same page index), instead
/// of re-resolving the process/VMA at every step — repeated
/// `fault_process()` calls can observe a different process if the
/// handler was preempted while waiting on the mm lock.
enum FileSnap {
    Mapped { inode: u64, vma_off: u64, page: u64 },
    File { file: Arc<SpinLock<OpenFile>>, vma_off: u64, page: u64 },
}

/// Snapshot under `Mm.vmas` lock only (Ferrite shape): callers hold the
/// mm-read lock, which excludes every VMA mutator (all take mm-write
/// before touching the list), so the blocking spinlock here is held only
/// for the list scan itself — no `process.lock()` involvement, hence no
/// spin-budget expiry and no same-CPU reentry class at all.
fn snapshot_file_vma(
    mm: &Arc<crate::memory::vma::Mm>,
    cr2: u64,
) -> Option<(FileSnap, u64, bool, u64, u64)> {
    let g = mm.vmas.lock();
    let Some(v) = g.find(cr2) else { return None };
    let (snap, prot, is_private) = match &v.kind {
        VmaKind::MappedFile { inode, offset } => (
            FileSnap::Mapped {
                inode: *inode,
                vma_off: *offset,
                page: (cr2 - v.start) / PAGE_SIZE as u64,
            },
            v.prot,
            v.flags & MAP_PRIVATE != 0,
        ),
        VmaKind::File { file, offset } => (
            FileSnap::File {
                file: file.clone(),
                vma_off: *offset,
                page: (cr2 - v.start) / PAGE_SIZE as u64,
            },
            v.prot,
            v.flags & MAP_PRIVATE != 0,
        ),
        _ => return None,
    };
    Some((snap, prot, is_private, v.start, v.end))
}

/// Re-verify after file I/O: the covering VMA is still the same file
/// at the same page index (guards against split/merge/remap races
/// that mm-read alone doesn't cover — e.g. a wrong-process fault
/// capture). Mirrors Ferrite's `same_file && same_idx` check.
fn reverified(
    mm: &Arc<crate::memory::vma::Mm>,
    cr2: u64,
    snap: &FileSnap,
) -> bool {
    let g = mm.vmas.lock();
    let Some(v) = g.find(cr2) else { return false };
    let page = (cr2 - v.start) / PAGE_SIZE as u64;
    match (&v.kind, snap) {
        (VmaKind::File { file, offset }, FileSnap::File { file: sf, vma_off, page: sp }) => {
            Arc::ptr_eq(file, sf) && *offset == *vma_off && page == *sp
        }
        (VmaKind::MappedFile { inode, offset }, FileSnap::Mapped { inode: si, vma_off, page: sp }) => {
            *inode == *si && *offset == *vma_off && page == *sp
        }
        _ => false,
    }
}

/// Size of a vnode. FsNode reports via FileNode::size; InitrdFile/
/// BlockFile from their staged storage. Used by beyond-EOF fault checks
/// and by cachestat's `len == 0` (to EOF) range.
pub(crate) fn vnode_size(v: &VNode) -> u64 {
    match v {
        VNode::FsNode { node, .. } => node.size() as u64,
        VNode::InitrdFile { data, .. } => data.len() as u64,
        VNode::BlockFile { size, .. } => *size as u64,
        _ => 0,
    }
}

/// Size of the file behind `file` for beyond-EOF fault checks.
fn file_size_of(file: &Arc<SpinLock<OpenFile>>) -> u64 {
    vnode_size(&file.lock().vnode)
}

/// Reads up to `buf.len()` bytes at absolute file offset `off` into `buf`,
/// cursor-free. Returns the number of bytes actually read.
///
/// `buf` is zero-initialised; bytes not filled by the read remain zero, giving
/// partial-last-page and beyond-EOF semantics. For InitrdFile the memcpy runs
/// under the OpenFile lock (pure memory copy — no sleep, and the `Vec` cannot
/// be snapshotted out). For BlockFile the fd cursor is never touched (the
/// read is absolute), so concurrent regular read() calls are not disturbed.
/// For Ext4Node FsNodes and BlockFiles the OpenFile lock is dropped across
/// the data read (see `read_vnode_snapshot`): `buf` is zero-initialised by
/// the caller on the first attempt and re-zeroed before a retry. All other
/// FsNodes keep the original locked read (see the gate in
/// `read_vnode_snapshot`).
///
/// Returns `None` when the read *failed*, and `Some(n)` when it succeeded
/// with `n` bytes read. The difference matters: a short read at the end of
/// the file is normal (the rest of the page is zeros), but a failed read
/// must not be turned into a page of zeros -- see the callers.
fn read_vnode_snapshot(
    file: &alloc::sync::Arc<SpinLock<OpenFile>>,
    off: usize,
    buf: &mut [u8],
    log_magic: bool,
) -> Option<usize> {
    // What can be carried out from under the OpenFile lock. An Ext4Node
    // FsNode carries the node `Arc` (identity = `Arc::ptr_eq` on
    // recheck); BlockFile carries its (start_sector, size) pair.
    // Everything else -- including non-Ext4 FsNodes -- is handled inline
    // under the lock, exactly as before.
    enum Snap {
        Fs(alloc::sync::Arc<dyn crate::fs::vfs::FileNode>),
        Block { start_sector: u64, size: usize },
        Done(Option<usize>),
    }

    for attempt in 0..2 {
        let snap = {
            let f = file.lock();
            match &f.vnode {
                VNode::FsNode { node, .. } => {
                    if node.as_any().downcast_ref::<crate::fs::ext4::Ext4Node>().is_some() {
                        Snap::Fs(node.clone())
                    } else {
                        // Locked read (pre-snapshot semantics): only
                        // Ext4Node::read_at carries generation-recheck
                        // protection for an unlocked read. Other nodes
                        // relied on same-fd OpenFile serialization vs
                        // ftruncate/write (both hold the OpenFile lock):
                        // Ext2Node drops its inode lock mid-read and
                        // re-reads the block mapping per block, and
                        // VfatFile walks the FAT chain lock-free, so a
                        // concurrent truncate reallocating blocks under
                        // an unlocked fault read could install a wrong
                        // page. Keep the OpenFile lock held across
                        // read_at for them, exactly as before.
                        match node.read_at(off, buf) {
                            Ok(n) => {
                                let end = off.saturating_add(n);
                                if n < buf.len() && end < node.size() {
                                    Snap::Done(None)
                                } else {
                                    Snap::Done(Some(n))
                                }
                            }
                            Err(_) => Snap::Done(None),
                        }
                    }
                }
                VNode::BlockFile { start_sector, size, .. } => Snap::Block {
                    start_sector: *start_sector,
                    size: *size,
                },
                // Cursor untouched: the copy is absolute-offset, and the
                // old save/restore never modified it on this path.
                VNode::InitrdFile { data, .. } => {
                    if log_magic && off < 4096 {
                        let magic = if data.len() >= 4 { alloc::format!("{:02x}{:02x}{:02x}{:02x}", data[0], data[1], data[2], data[3]) } else { alloc::format!("short") };
                        crate::println!("[filemmap] InitrdFile read off={:#x} size={} magic={}", off, data.len(), magic);
                    }
                    let start = off.min(data.len());
                    let remaining = data.len() - start;
                    let to_copy = remaining.min(buf.len());
                    if to_copy > 0 {
                        buf[..to_copy].copy_from_slice(&data[start..start + to_copy]);
                    }
                    Snap::Done(Some(to_copy))
                }
                _ => Snap::Done(Some(0)),
            }
        };

        match snap {
            Snap::Done(r) => return r,
            Snap::Block { start_sector, size } => {
                if attempt > 0 {
                    buf.fill(0);
                }
                let n = block_read_at(start_sector, size, off, buf);
                // Identity recheck: the vnode must still be the same
                // block file we snapshotted. On mismatch retry once
                // from a fresh snapshot; a second mismatch fails the
                // fault (existing fault-fail path) instead of mapping
                // suspect bytes.
                let same = {
                    let f = file.lock();
                    matches!(&f.vnode, VNode::BlockFile { start_sector: s2, size: z2, .. } if *s2 == start_sector && *z2 == size)
                };
                if same {
                    return Some(n);
                }
            }
            Snap::Fs(node) => {
                if attempt > 0 {
                    buf.fill(0);
                }
                // No OpenFile lock held across read_at: the node's own
                // locking applies (ext4 snapshots under its inode lock,
                // drops it for the data read, and rechecks its mutation
                // generation — see Ext4Node::read_at).
                let res = node.read_at(off, buf);
                let same = {
                    let f = file.lock();
                    matches!(&f.vnode, VNode::FsNode { node: n2, .. } if alloc::sync::Arc::ptr_eq(n2, &node))
                };
                match res {
                    Err(_) => return None,
                    Ok(n) => {
                        if !same {
                            continue;
                        }
                        // A read that stops in the *middle* of the page is not a
                        // page: the rest of the buffer stays zeroed and would be
                        // mapped as if it were file content, and the program would
                        // parse the zeros. Only a short read at the end of the file
                        // is legitimate (the tail of the last page is zeros).
                        let end = off.saturating_add(n);
                        if n < buf.len() && end < node.size() {
                            return None;
                        }
                        return Some(n);
                    }
                }
            }
        }
    }
    None
}

/// Reads one page of a file into `buf`. See `read_vnode_snapshot` for the
/// snapshot-drop-recheck discipline and the `None` vs `Some(0)` semantics.
fn read_file_page(
    file: &alloc::sync::Arc<SpinLock<OpenFile>>,
    off: usize,
    buf: &mut [u8],
) -> Option<usize> {
    read_vnode_snapshot(file, off, buf, true)
}

/// Ranged read for fault-around prefetch: same semantics as
/// `read_file_page` for arbitrary buffer lengths (cursor-free).
fn read_file_range(
    file: &alloc::sync::Arc<SpinLock<OpenFile>>,
    off: usize,
    buf: &mut [u8],
) -> Option<usize> {
    read_vnode_snapshot(file, off, buf, false)
}

/// Prefetch one 256 KiB cache block starting at file offset `block_off`
/// (bounded by `fsize`): read the block's missing pages in one ranged
/// read and insert them into the DSO cache. No PTEs are touched.
/// Prefetched refs are dropped immediately (entries stay resident,
/// reclaimable).
fn prefetch_block(
    file: &Arc<SpinLock<OpenFile>>,
    cache_id: u64,
    cache_node: Option<Arc<dyn crate::fs::vfs::FileNode>>,
    block_off: u64,
    fsize: u64,
    clip_end: u64,
) {
    let block_end = block_off
        .saturating_add(0x40000)
        .min(fsize)
        .min(clip_end);
    if block_off >= block_end {
        return;
    }
    // One lock pass: which of the block's pages are missing? Round up so
    // a partial last page that lies inside the mapped range is included.
    let npages = (((block_end - block_off + PAGE_SIZE as u64 - 1) / PAGE_SIZE as u64)
        .min(64)) as u32;
    if npages == 0 {
        return;
    }
    let mask = dsocache::contains_mask(cache_id, block_off, npages);
    // `1 << 64` would overflow the shift for a full block; compare the
    // full-block case against u64::MAX explicitly.
    let all_present = if npages >= 64 {
        mask == u64::MAX
    } else {
        mask == (1u64 << npages) - 1
    };
    if all_present {
        return;
    }
    let first_miss = mask.trailing_ones();
    let mut last_miss = first_miss;
    for i in first_miss..npages {
        if mask & (1 << i) == 0 {
            last_miss = i;
        }
    }
    let start = block_off + first_miss as u64 * PAGE_SIZE as u64;
    let end = (block_off + (last_miss as u64 + 1) * PAGE_SIZE as u64).min(block_end);
    let len = (end - start) as usize;
    if len == 0 {
        return;
    }
    let mut buf = alloc::vec![0u8; len];
    let _pf_read = crate::prof::span(crate::prof::P::Ext4ReadAt);
    let read_res = read_file_range(file, start as usize, &mut buf);
    drop(_pf_read);
    let Some(_nread) = read_res else {
        return;
    };
    // One contiguous chunk for all missing pages (bump allocator:
    // per-page dealloc on canonical mismatch frees back singly).
    let missing_count = (0..npages).filter(|&i| mask & (1 << i) == 0 && (block_off + i as u64 * PAGE_SIZE as u64) < end).count() as usize;
    if missing_count == 0 {
        return;
    }
    let chunk_base = {
        let mut alloc = crate::memory::LockedFrameAllocator;
        match alloc.alloc_pages(missing_count, PAGE_SIZE) {
            Ok(f) => f,
            Err(_) => return,
        }
    };
    let mut slot = 0usize;
    for i in 0..npages {
        let page_off = block_off + i as u64 * PAGE_SIZE as u64;
        if page_off >= end {
            break;
        }
        if mask & (1 << i) == 0 {
            let frame = PhysAddr(chunk_base.0 + slot as u64 * PAGE_SIZE as u64);
            slot += 1;
            let src_off = (page_off - start) as usize;
            let chunk = (PAGE_SIZE as usize).min(len - src_off);
            // SAFETY: chunk_base frames are freshly allocated; HHDM maps
            // all phys (AGENTS §16.5). A full page is completely
            // overwritten by the copy; only a partial tail needs zeroing.
            unsafe {
                let dst = (frame.0 + HHDM_BASE.0) as *mut u8;
                core::ptr::copy_nonoverlapping(
                    buf.as_ptr().add(src_off),
                    dst,
                    chunk,
                );
                if chunk < PAGE_SIZE as usize {
                    core::ptr::write_bytes(dst.add(chunk), 0, PAGE_SIZE as usize - chunk);
                }
            }
            let canonical = dsocache::insert_prefetched(cache_id, page_off, frame, cache_node.clone());
            if canonical != frame {
                let mut alloc = crate::memory::LockedFrameAllocator;
                alloc.dealloc_pages(frame, 1);
            }
        }
    }
}

/// Fault-around bulk prefetch (Ferrite/Linux filemap_fault shape): one
/// ranged read fills the whole 256 KiB block's missing DSO-cache pages,
/// so the per-neighbour installs below all take the cache-hit path
/// instead of paying a device round-trip + ext4 walk per page.
fn prefetch_fault_block(snap: &FileSnap, cr2: u64, vma_start: u64, vma_end: u64) {
    let (file, vma_off, page) = match snap {
        FileSnap::File { file, vma_off, page } => (file, *vma_off, *page),
        _ => return,
    };
    let Some(cache_id) = vnode_cache_id(&file.lock().vnode) else {
        return;
    };
    let cache_node: Option<alloc::sync::Arc<dyn crate::fs::vfs::FileNode>> =
        match &file.lock().vnode {
            VNode::FsNode { node, .. } => Some(node.clone()),
            _ => None,
        };
    let fault_page = cr2 & !(PAGE_SIZE as u64 - 1);
    // Fast path: the faulting page is already resident. It was either
    // prefetched earlier or mapped by another process sharing this file;
    // no block read is needed, and fault-around installs any cached
    // neighbours. This skips a 64-entry cache scan on every hit.
    if let Some(page_off) = page
        .checked_mul(PAGE_SIZE as u64)
        .and_then(|b| vma_off.checked_add(b))
    {
        if dsocache::contains(cache_id, page_off & !(PAGE_SIZE as u64 - 1)) {
            return;
        }
    }
    // Only prefetch pages that lie inside the VMA. A 256 KiB block can
    // extend before the VMA start or past its end; reading unmapped pages
    // wastes device bandwidth (and could pull in pages the process never
    // maps). The file offset of VA x is vma_off + (x - vma_start).
    let block_base = fault_page & !0x3FFFFu64;
    let va_start = block_base.max(vma_start);
    let va_end = block_base
        .saturating_add(0x40000)
        .min(vma_end);
    if va_start >= va_end || va_start < vma_start {
        return;
    }
    let first_page = (va_start - vma_start) / PAGE_SIZE as u64;
    let block_off = match vma_off.checked_add(first_page.saturating_mul(PAGE_SIZE as u64)) {
        Some(v) => v,
        None => return,
    };
    let clip_end = match vma_off.checked_add(va_end - vma_start) {
        Some(v) => v,
        None => return,
    };
    prefetch_block(
        file,
        cache_id,
        cache_node,
        block_off,
        file_size_of(file),
        clip_end,
    );
}

/// Prefetch the DSO-cache pages of `file` covering [offset, offset+len)
/// without touching any page table. Shared by the demand-fault
/// fault-around path and process_madvise(MADV_WILLNEED) on a remote
/// process (which must never write the target's PTEs). Reads run in
/// 256 KiB blocks; a failed read skips the block.
pub fn prefetch_file_range(file: &Arc<SpinLock<OpenFile>>, offset: u64, len: u64) {
    if len == 0 {
        return;
    }
    let Some(cache_id) = vnode_cache_id(&file.lock().vnode) else {
        return;
    };
    let cache_node: Option<alloc::sync::Arc<dyn crate::fs::vfs::FileNode>> =
        match &file.lock().vnode {
            VNode::FsNode { node, .. } => Some(node.clone()),
            _ => None,
        };
    let fsize = file_size_of(file);
    let end = offset.checked_add(len).map_or(fsize, |e| e.min(fsize));
    if offset >= end {
        return;
    }
    let mut block = offset & !0x3FFFFu64;
    while block < end {
        let clip_end = block
            .saturating_add(0x40000)
            .min(end);
        prefetch_block(file, cache_id, cache_node.clone(), block, fsize, clip_end);
        block += 0x40000;
    }
}

/// File-backed demand fault: map the faulted page.
///
/// For cacheable vnodes the DSO cache is consulted first:
///   - **Hit**: the cached frame is mapped into the PTE with FILE_CACHE set and
///     its refcount bumped (`dsocache::retain`); no file read occurs.
///   - **Miss**: the file block is read into a fresh frame, inserted into the
///     cache, and mapped with FILE_CACHE set.
/// Non-cacheable vnodes fall back to a per-process fresh frame.
///
/// MAP_PRIVATE pages are additionally marked COW so a later write makes a
/// private copy. MAP_SHARED pages map the shared cached frame writable.
///
/// File-backed demand fault: map the faulted page.
///
/// For cacheable vnodes the DSO cache is consulted first:
///   - **Hit**: the cached frame is mapped into the PTE with FILE_CACHE set and
///     its refcount bumped (`dsocache::retain`); no file read occurs.
///   - **Miss**: the file block is read into a fresh frame, inserted into the
///     cache, and mapped with FILE_CACHE set.
/// Non-cacheable vnodes fall back to a per-process fresh frame.
///
/// MAP_PRIVATE pages are additionally marked COW so a later write makes a
/// private copy. MAP_SHARED pages map the shared cached frame writable.
///
/// Returns `true` if the fault was handled (PTE installed), `false` otherwise.
/// Gives back one reference to a cached page, and frees the frame if that was
/// the last one (the cache removed the entry).
fn drop_cache_ref(inode: u64, page_offset: u64) {
    // Unified refcount: dropping the caller ref never reaches zero
    // here (the cache residency ref remains for eviction).
    crate::memory::dsocache::release(inode, page_offset);
}

/// File-THP v1 attempt (contract in `space::try_huge_file_install`):
/// resolve the DSO-cache identity of the chunk containing `cr2` from
/// the fault snapshot, prove the whole aligned chunk lies inside
/// this single VMA, and offer it to the PMD installer. Caller gates
/// `is_private`; MAP_SHARED, non-cacheable vnodes, unaligned faults
/// and any doubt decline to the 4K path. Fault kind (read/write/
/// exec) deliberately does not gate: the PMD is read-only, so a
/// write is served by splitting in `cow_write_fault` — the same
/// verdict a 4K private leaf gets, without ever writing through
/// the PMD into a cache frame.
fn try_file_huge_promotion(
    mm: &Arc<crate::memory::vma::Mm>,
    snap: &FileSnap,
    prot: u64,
    cr2: u64,
    verify: bool,
) -> bool {
    use crate::memory::vma::HUGE_PAGE_SIZE;
    if cr2 & (HUGE_PAGE_SIZE - 1) != 0 {
        return false;
    }
    let (cache_id, chunk_off) = match snap {
        FileSnap::Mapped {
            inode,
            vma_off,
            page,
        } => {
            let Some(b) = page.checked_mul(PAGE_SIZE as u64) else {
                return false;
            };
            let Some(o) = vma_off.checked_add(b) else {
                return false;
            };
            (*inode, align_down(o, PAGE_SIZE))
        }
        FileSnap::File {
            file,
            vma_off,
            page,
        } => {
            let Some(cid) = vnode_cache_id(&file.lock().vnode) else {
                return false;
            };
            let Some(b) = page.checked_mul(PAGE_SIZE as u64) else {
                return false;
            };
            let Some(o) = vma_off.checked_add(b) else {
                return false;
            };
            (cid, align_down(o, PAGE_SIZE))
        }
    };
    if verify && !reverified(mm, cr2, snap) {
        return false;
    }
    // Whole chunk inside the one covering VMA (mm-read is held by
    // the dispatch caller, so this snapshot cannot change under us).
    let in_bounds = {
        let g = mm.vmas.lock();
        match g.find(cr2) {
            Some(v)
                if matches!(
                    v.kind,
                    VmaKind::File { .. } | VmaKind::MappedFile { .. }
                ) =>
            {
                cr2.checked_add(HUGE_PAGE_SIZE)
                    .map_or(false, |e| e <= v.end)
            }
            _ => false,
        }
    };
    if !in_bounds {
        return false;
    }
    let cow = prot & crate::memory::vma::PROT_WRITE != 0;
    crate::memory::space::try_huge_file_install(mm, cr2, cache_id, chunk_off, cow, HHDM_BASE.0)
}

/// Page content prepared for one file fault WITHOUT the mm lock held.
///
/// AGENTS.md §16.16: the mm READ guard must not be held across a
/// block-device read that can park. [`preload_file_page`] runs before the
/// install phase takes the read; [`file_demand_paging_fault`] then only
/// installs.
enum Preloaded {
    /// Cacheable vnode: the preload holds ONE retained reference on
    /// `(cache_id, page_offset)`. Holding it across the install is what
    /// closes the eviction window (an evicted entry failed the fault, and an
    /// instruction-fetch fault is fatal). The successful PTE install
    /// consumes it; every other exit releases it.
    Cached {
        cache_id: u64,
        page_offset: u64,
        frame: shared::memory::address::PhysAddr,
    },
    /// Non-cacheable vnode: page bytes were read into `data[..len]`.
    Direct { data: alloc::vec::Vec<u8>, len: usize },
    /// Nothing preloaded (Mapped arm, or a fault-around neighbour
    /// install): the install phase may only take the cache-hit path.
    None,
    /// Preload failed (read error, OOM): the fault must fail.
    Failed,
    /// The faulting file offset is at/after EOF. The mapping is legal;
    /// the access is not -- Linux's filemap_fault returns VM_FAULT_SIGBUS
    /// here, so the page-fault handler must raise SIGBUS (not SIGSEGV,
    /// which is what a generic failure produces).
    Bus,
}

/// Loads the faulting page into the DSO cache (cacheable vnode) or into
/// [`Preloaded::Direct`] (non-cacheable vnode) with NO mm lock held.
///
/// This is where the file / block-device I/O happens, so it may park
/// (`read_file_page` → `BLK_DEV` → blk park); the caller installs
/// afterwards under a re-acquired mm READ with identity revalidation.
/// The only locks taken here are spinlocks (`OpenFile`, `DSO_CACHE`,
/// `FRAME_ALLOCATOR`), never held across a park.
fn preload_file_page(snap: &FileSnap, cr2: u64) -> Preloaded {
    let FileSnap::File { file, vma_off, page } = snap else {
        return Preloaded::None;
    };
    // Overflow-checked file offset: vma_off + page * PAGE_SIZE.
    let page_byte_off = match page.checked_mul(PAGE_SIZE) {
        Some(v) => v,
        None => return Preloaded::Failed,
    };
    let file_off = match vma_off.checked_add(page_byte_off) {
        Some(v) => v as usize,
        None => return Preloaded::Failed,
    };

    let Some(cache_id) = vnode_cache_id(&file.lock().vnode) else {
        // Non-cacheable vnode: read the page directly, outside the guard.
        if (file_off as u64) >= file_size_of(file) {
            return Preloaded::Bus;
        }
        let mut data = alloc::vec![0u8; 4096];
        return match read_file_page(file, file_off, &mut data) {
            Some(len) => Preloaded::Direct { data, len },
            None => Preloaded::Failed,
        };
    };
    let page_offset = align_down(file_off as u64, PAGE_SIZE);
    // Already resident (the fault-around prefetch normally filled it): no
    // I/O at all.
    if let Some(frame) = dsocache::lookup_and_retain(cache_id, page_offset) {
        return Preloaded::Cached { cache_id, page_offset, frame };
    }
    // Beyond-EOF fault: the mapping is legal, the access is not. Linux's
    // filemap_fault returns VM_FAULT_SIGBUS for a page at/after i_size,
    // and do_sigbus raises SIGBUS/BUS_ADRERR. A page starting at/after
    // EOF must not become a zero page; partial last pages still
    // zero-fill via read_file_page.
    let fsize = file_size_of(file);
    if (file_off as u64) >= fsize {
        crate::dprintln!("[filefault] beyond-eof cr2={:#x} off={:#x} fsize={:#x}", cr2, file_off, fsize);
        return Preloaded::Bus;
    }

    // Miss: read the block (may park here, no mm lock held), allocate a
    // fresh frame, and insert it into the cache. `retain` returns the
    // canonical frame; if a concurrent fault inserted the same
    // (inode, offset) first, free ours.
    let mut buf = [0u8; 4096];
    if read_file_page(file, file_off, &mut buf).is_none() {
        // The read failed. Mapping the (zeroed) buffer as if it were the
        // file's content hands the program silent garbage: the dynamic
        // loader, for one, parses the zeros and dereferences a null
        // pointer. Fail the fault instead, so the program sees the error.
        crate::dprintln!("[filefault] read failed cr2={:#x} off={:#x}", cr2, file_off);
        return Preloaded::Failed;
    }
    // FileNode used for dirty write-back; None for Initrd/BlockFile (static).
    let cache_node: Option<alloc::sync::Arc<dyn crate::fs::vfs::FileNode>> =
        match &file.lock().vnode {
            VNode::FsNode { node, .. } => Some(node.clone()),
            _ => None,
        };

    let new_frame = {
        // No-preempt across acquire+alloc+copy+guard-drop: the
        // trait guard drops at alloc_pages return, before this
        // FRAME guard drops -- a tick in that window deschedules
        // the holder with FRAME held (v122 FF deadlock shape).
        let _np = crate::memory::frame::FrameNoPreempt::new();
        let f = {
            let mut alloc = crate::memory::FRAME_ALLOCATOR.lock();
            match alloc.alloc_pages(1, PAGE_SIZE) {
                Ok(f) => f,
                Err(_) => {
                    // OOM: evict cold DSO cache entries (refs == 0) and
                    // return their frames to the allocator, then retry.
                    // Drop FRAME_ALLOCATOR first to avoid holding it across
                    // the DSO_CACHE lock (lock ordering).
                    drop(alloc);
                    let evicted = dsocache::evict_lru(256);
                    crate::dprintln!(
                        "[filemmap] OOM evicted {} DSO cache frames",
                        evicted.len()
                    );
                    let mut alloc2 = crate::memory::FRAME_ALLOCATOR.lock();
                    for fr in &evicted {
                        alloc2.dealloc_pages(*fr, 1);
                    }
                    match alloc2.alloc_pages(1, PAGE_SIZE) {
                        Ok(f) => f,
                        Err(_) => {
                            let (total, usable) = alloc2.memory_stats();
                            let (allocs, deallocs) = alloc2.alloc_stats();
                            crate::println!(
                                "[filemmap] FATAL OOM: total_bytes={} usable_bytes={} allocs={} deallocs={} dso_cache_len={} free_frames={} mmap_regions={}",
                                total, usable, allocs, deallocs,
                                dsocache::cache_len(),
                                alloc2.free_frames(),
                                alloc2.memory_map().len()
                            );
                            // Drop FRAME_ALLOCATOR before invoking the OOM
                            // killer (AGENTS.md §1 lock ordering).
                            drop(alloc2);
                            let _ = crate::memory::oom::try_oom_kill();
                            // Graceful (Ferrite shape): fail the
                            // fault -> SIGSEGV to the guest thread
                            // instead of panicking the kernel on
                            // guest memory pressure.
                            return Preloaded::Failed;
                        }
                    }
                }
            }
        };
        let dst = (f + HHDM_BASE.0).as_mut_ptr::<u8>();
        unsafe {
            core::ptr::copy_nonoverlapping(buf.as_ptr(), dst, PAGE_SIZE as usize);
        }
        f
    };

    let canonical = dsocache::retain(cache_id, page_offset, new_frame, cache_node);
    if canonical != new_frame {
        let _np = crate::memory::frame::FrameNoPreempt::new();
        let mut alloc = crate::memory::FRAME_ALLOCATOR.lock();
        alloc.dealloc_pages(new_frame, 1);
        drop(alloc);
    }
    Preloaded::Cached { cache_id, page_offset, frame: canonical }
}

/// Outcome of one file-backed page install.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FileFault {
    Handled,
    Failed,
    /// Faulting offset is at/after EOF: the mapping is legal, the access
    /// is not. Linux's filemap_fault returns VM_FAULT_SIGBUS and
    /// do_sigbus raises SIGBUS/BUS_ADRERR -- never SIGSEGV.
    Bus,
}

fn file_demand_paging_fault(
    mm: &Arc<crate::memory::vma::Mm>,
    snap: &FileSnap,
    prot: u64,
    is_private: bool,
    cr2: u64,
    verify: bool,
    pre: &Preloaded,
) -> FileFault {
    // File-THP v1 (gated identically to anon THP inside
    // `space::try_huge_file_install`, which checks THP_ENABLED
    // first): an aligned private fault may be served by one PMD
    // entry over the chunk's contiguous DSO frames. Attempted
    // before the single-page install so a win takes no per-page
    // refs here; any decline runs the unchanged path below.
    if is_private && try_file_huge_promotion(mm, snap, prot, cr2, verify) {
        if let Preloaded::Cached { cache_id, page_offset, .. } = pre {
            drop_cache_ref(*cache_id, *page_offset);
        }
        return FileFault::Handled;
    }
    if let FileSnap::Mapped { inode, vma_off, page } = snap {
        let page_byte_off = match page.checked_mul(PAGE_SIZE as u64) {
            Some(v) => v,
            None => return FileFault::Failed,
        };
        let page_offset = align_down(vma_off.saturating_add(page_byte_off), PAGE_SIZE);
        // MAP_PRIVATE pages must NEVER be installed writable on the shared
        // cache frame, not even briefly before mark_cow: a sibling thread
        // (or the same thread after a spurious retry) storing through the
        // writable window writes straight into the DSO frame, sets its
        // DIRTY bit, and teardown writes the relocated bytes back to the
        // file on disk — permanently poisoning the library (every later
        // boot double-relocates it: libgkcodecs .init_array slot read
        // 0xe000... and #GP'd in ld.so call_init). Private installs are
        // RO+COW from the start; the first write takes cow_write_fault's
        // copy branch. MAP_SHARED keeps the writable install (its dirty
        // writeback is the point of sharing).
        let cow_private = is_private && (prot & crate::memory::vma::PROT_WRITE) != 0;
        let mut flags = prot_to_flags(prot) | PageTableFlags::FILE_CACHE;
        if is_private {
            flags &= !PageTableFlags::WRITABLE;
        }
        if cow_private {
            flags |= PageTableFlags::COW;
        }

        if let Some(frame) = dsocache::lookup_and_retain(*inode, page_offset) {
            // Reverify identity before installing on the hit path too:
            // the VMA list can have been mutated under process.lock()
            // after our snapshot (deferred-unmap window in some mmap
            // paths), which would install this frame into a changed
            // mapping. Fail closed (dispatch retries/fails) rather than
            // installing into the wrong VMA.
            if verify && !reverified(mm, cr2, snap) {
                crate::dprintln!("[filefault] mapped hit reverify failed cr2={:#x}", cr2);
                drop_cache_ref(*inode, page_offset);
                return FileFault::Failed;
            }
            match demand_paging_fault_use_frame(cr2, frame, flags, HHDM_BASE.0) {
                1 => {
                    if !is_private {
                        dsocache::mark_shared(*inode, page_offset);
                    }
                    return FileFault::Handled;
                }
                // Resident private/COW frame already correct: drop our
                // cache ref and succeed (Linux finish_fault semantics).
                2 => {
                    drop_cache_ref(*inode, page_offset);
                    return FileFault::Handled;
                }
                _ => {
                    crate::dprintln!("[filefault] mapped install failed cr2={:#x}", cr2);
                    drop_cache_ref(*inode, page_offset);
                    return FileFault::Failed;
                }
            }
        }
        crate::dprintln!("[filefault] mapped cache miss cr2={:#x} inode={} off={:#x}", cr2, inode, page_offset);
        return FileFault::Failed;
    }

    let FileSnap::File { file, vma_off, page } = snap else {
        return FileFault::Failed;
    };

    // Overflow-checked file offset: vma_off + page * PAGE_SIZE.
    let page_byte_off = match page.checked_mul(PAGE_SIZE as u64) {
        Some(v) => v,
        None => return FileFault::Failed,
    };
    let file_off = match vma_off.checked_add(page_byte_off) {
        Some(v) => v as usize,
        None => return FileFault::Failed,
    };

    let cache_id = vnode_cache_id(&file.lock().vnode);
    let page_offset = align_down(file_off as u64, PAGE_SIZE);
    // See the Mapped arm above: never install MAP_PRIVATE writable on the
    // shared cache frame, even briefly. COW is set in the same install.
    let is_cow = is_private && (prot & crate::memory::vma::PROT_WRITE) != 0;
    let mut flags = prot_to_flags(prot) | PageTableFlags::FILE_CACHE;
    if is_private {
        flags &= !PageTableFlags::WRITABLE;
    }
    if is_cow {
        flags |= PageTableFlags::COW;
    }

    if let Some(cache_id) = cache_id {

        // Hit: map the cached frame. A preload reference for exactly this
        // identity is used as-is (no lookup window); otherwise look up.
        let preloaded_frame = match pre {
            Preloaded::Cached { cache_id: cid, page_offset: off, frame } if *cid == cache_id && *off == page_offset => Some(*frame),
            _ => None,
        };
        let hit = preloaded_frame.or_else(|| dsocache::lookup_and_retain(cache_id, page_offset));
        if let Some(frame) = hit {
            if verify && !reverified(mm, cr2, snap) {
                crate::dprintln!("[filefault] hit reverify failed cr2={:#x} off={:#x}", cr2, file_off);
                drop_cache_ref(cache_id, page_offset);
                return FileFault::Failed;
            }
            match demand_paging_fault_use_frame(cr2, frame, flags, HHDM_BASE.0) {
                1 => {
                    if !is_private {
                        dsocache::mark_shared(cache_id, page_offset);
                    }
                    return FileFault::Handled;
                }
                // Resident private/COW frame already correct (sibling
                // thread broke COW first): drop our ref, succeed.
                2 => {
                    drop_cache_ref(cache_id, page_offset);
                    return FileFault::Handled;
                }
                _ => {
                    crate::dprintln!("[filefault] cache install failed cr2={:#x} off={:#x}", cr2, file_off);
                    drop_cache_ref(cache_id, page_offset);
                    return FileFault::Failed;
                }
            }
        }

        // Beyond-EOF fault: the mapping is legal, the access is not.
        // Linux filemap_fault: VM_FAULT_SIGBUS -> SIGBUS/BUS_ADRERR. A
        // page starting at/after EOF must not become a zero page;
        // partial last pages still zero-fill via read_file_page.
        {
            let fsize = file_size_of(file);
            if (file_off as u64) >= fsize {
                crate::dprintln!("[filefault] beyond-eof cr2={:#x} off={:#x} fsize={:#x}", cr2, file_off, fsize);
                return FileFault::Bus;
            }
        }

        // Miss: never read the file here. The mm READ is held and a
        // device read would park under it (AGENTS.md §16.16); the read
        // happened in `preload_file_page` before the guard was
        // re-acquired. A miss now means the preloaded entry was evicted
        // in between, or this is a fault-around neighbour install
        // (best-effort: a later touch faults again as a primary).
        if let Preloaded::Cached { cache_id: cid, page_offset: off, .. } = pre {
            crate::dprintln!("[filefault] preload identity mismatch before install cr2={:#x} off={:#x}", cr2, file_off);
            drop_cache_ref(*cid, *off);
        }
        return FileFault::Failed;
    }

    // Non-cacheable vnode: the page bytes were read by
    // `preload_file_page` outside the guard; install them here under the
    // read. A neighbour install (Preloaded::None) has nothing to install.
    let Preloaded::Direct { data, len } = pre else {
        return match pre {
            Preloaded::Bus => FileFault::Bus,
            _ => FileFault::Failed,
        };
    };
    if verify && !reverified(mm, cr2, snap) {
        return FileFault::Failed;
    }
    let ok = demand_paging_fault_with_source(Some(mm), cr2, HHDM_BASE.0, Some(&data[..*len]));

    if !ok {
        return FileFault::Failed;
    }

    if is_private {
        mark_cow(cr2, HHDM_BASE.0);
    }

    FileFault::Handled
}

/// Outcome of a file-backed demand dispatch. `Failed` (a file VMA was
/// found but handling failed) must NOT fall through to the anonymous
/// path — that installed zero pages over file data (silent corruption
/// found by demand_probe). `NotFile` means no file VMA covers the
/// address and the anonymous/stack paths may proceed.
pub enum DispatchRes {
    Handled,
    NotFile,
    Failed,
}

/// Dispatch a demand fault to the file-backed path when the captured
/// `Mm` has a file VMA covering `cr2`. `mm` is captured ONCE by the
/// caller (page-fault handler) and threaded through; when None
/// (validate_user_range contexts) it is resolved via the fault stash
/// (`fault_mm_arc`). The mm-read lock is taken only around the VMA
/// snapshot and the install phase (never across the page I/O, see
/// `preload_file_page`); while held it excludes every VMA mutator, so
/// snapshots/reverification read the table under only the brief
/// `Mm.vmas` spinlock — no `process.lock()` on the fault path.
#[allow(unused_assignments)]
pub fn dispatch_demand_fault(
    mm_opt: Option<&Arc<crate::memory::vma::Mm>>,
    cr2: u64,
    _is_write: bool,
) -> DispatchRes {
    let owned;
    let mm: &Arc<crate::memory::vma::Mm> = match mm_opt {
        Some(m) => m,
        None => match crate::tasks::fault_mm_arc() {
            Some(m) => {
                owned = m;
                &owned
            }
            None => return DispatchRes::NotFile,
        },
    };
    let mm_arc = crate::memory::space::fault_mm_lock_arc();
    // Snapshot under the read lock only. The prefetch below performs file
    // I/O that can park on a device read, and holding the mm read across
    // that park is the documented leak window: a thread purged while
    // parked never unwinds, so its guard is lost forever (the [mmtrail]
    // TO-USER-RESUME evidence). Install phases re-acquire below.
    let (snap, prot, is_private, vma_start, vma_end) = {
        let _g = mm_arc.as_ref().map(|l| l.read());
        match snapshot_file_vma(mm, cr2) {
            None => return DispatchRes::NotFile,
            Some(found) => found,
        }
    };
    if prot == 0 {
        // PROT_NONE file mapping: SIGSEGV, never install.
        crate::print!("[ffsegv] prot-none pid={} cr2={:#x}\n", crate::tasks::get_current_pid(), cr2);
        return DispatchRes::Failed;
    }
    {
        let _pf_pre = crate::prof::span(crate::prof::P::Ext4Lookup);
        prefetch_fault_block(&snap, cr2, vma_start, vma_end);
        drop(_pf_pre);
    }
    // Load the faulting page into the DSO cache (or a direct buffer) with
    // NO mm lock held: this read can park on the block device, and a
    // parked reader that gets purged never unwinds its guard (AGENTS.md
    // §16.16). The install phase below re-acquires the read and
    // revalidates the snapshot identity before touching the PTE.
    let pre = preload_file_page(&snap, cr2);
    // Re-acquire for the PTE install. The VMA may have changed while
    // unlocked: revalidate the snapshot identity and fail closed instead
    // of installing into a different mapping.
    let _mm_guard = mm_arc.as_ref().map(|l| l.read());
    if !reverified(mm, cr2, &snap) {
        crate::dprintln!("[filefault] dispatch reverify failed cr2={:#x}", cr2);
        return DispatchRes::Failed;
    }
    let file_res = file_demand_paging_fault(mm, &snap, prot, is_private, cr2, true, &pre);
    if file_res == FileFault::Bus {
        // Beyond-EOF access in a legal file mapping: Linux raises SIGBUS
        // (VM_FAULT_SIGBUS from filemap_fault -> do_sigbus, si_code
        // BUS_ADRERR), never SIGSEGV. Drop the mm read guard explicitly
        // before diverging: exit_signal does not unwind this frame
        // (AGENTS.md §16.16) and the exit teardown takes mm write.
        drop(_mm_guard);
        // A real user fault gets the signal; validate_user_range contexts
        // (mm_opt None, e.g. the MAP_POPULATE prefault) just fail to
        // populate and keep running, like Linux's populate error return.
        if mm_opt.is_some() {
            crate::print!("[ffbus] pid={} cr2={:#x}\n", crate::tasks::get_current_pid(), cr2);
            crate::tasks::exit_signal(7); // SIGBUS
        }
        return DispatchRes::Failed;
    }
    if file_res == FileFault::Handled {
        // Fault-around (Linux filemap_fault / Ferrite): populate the rest
        // of the 256 KiB block containing the faulting page. Sequential
        // access (the common case) turns 64 faults + driver round-trips
        // into one; each neighbour is identity-checked against the same
        // file snap and skipped if already present or outside the VMA.
        let _pf_around = crate::prof::span(crate::prof::P::FaultAround);
        let fault_page = cr2 & !(PAGE_SIZE as u64 - 1);
        let block_base = fault_page & !0x3FFFFu64;
        let block_end = block_base + 0x40000;
        let around_start = block_base.max(vma_start);
        let around_end = block_end.min(vma_end);
        // One 4-level walk for all 64 neighbours (the block lies inside
        // one PMD). The old loop called probe_leaf_pte 64 times per
        // primary fault, even when every neighbour was already present.
        let present_mask = crate::memory::space::present_leaf_mask_256k(
            <crate::arch::Current as crate::arch::Arch>::root(),
            block_base,
        );
        for i in 0..64u64 {
            let addr = block_base + i * PAGE_SIZE as u64;
            if addr == fault_page || addr < around_start || addr >= around_end {
                continue;
            }
            // Present-probe skip: the mask was read once above under the
            // same mm-read hold; a concurrent install after the mask read
            // is handled by the resident-frame path in file_demand_paging_fault.
            if present_mask & (1u64 << i) != 0 {
                continue;
            }
            // Neighbour contention just skips this neighbour (the faulting
            // page itself was already handled above).
            // Derived snapshot (fast path): the mm-read lock is held
            // across this install phase, so the primary VMA cannot
            // change under us; neighbours inside its bounds reuse its
            // snap with an adjusted page index and skip both the VMA
            // rescan and the per-install reverify. Out-of-bounds
            // neighbours fall back to a fresh snapshot scan.
            let derived: Option<FileSnap> = if addr >= vma_start && addr < vma_end {
                match &snap {
                    FileSnap::Mapped { inode, vma_off, page } => {
                        let delta = (addr as i64 - fault_page as i64) / PAGE_SIZE as i64;
                        let npage = (*page as i64 + delta).max(0) as u64;
                        Some(FileSnap::Mapped { inode: *inode, vma_off: *vma_off, page: npage })
                    }
                    FileSnap::File { file, vma_off, page } => {
                        let delta = (addr as i64 - fault_page as i64) / PAGE_SIZE as i64;
                        let npage = (*page as i64 + delta).max(0) as u64;
                        Some(FileSnap::File { file: file.clone(), vma_off: *vma_off, page: npage })
                    }
                }
            } else {
                None
            };
            // Fast path (derived, inside primary VMA): no rescan, primary
            // prot/privacy, same file by construction, skip reverify.
            // Slow path: fresh snapshot + identity check + reverify.
            let mut owned_snap2: Option<FileSnap> = None;
            let (use_snap, prot2, is_private2, use_verify, same_file): (&FileSnap, u64, bool, bool, bool) =
                if let Some(d) = &derived {
                    (d, prot, is_private, false, true)
                } else {
                    match snapshot_file_vma(mm, addr) {
                        Some((s2, p2, pr2, _, _)) => {
                            let same = match (&snap, &s2) {
                                (FileSnap::Mapped { inode: a, .. }, FileSnap::Mapped { inode: b, .. }) => a == b,
                                (FileSnap::File { file: a, .. }, FileSnap::File { file: b, .. }) => {
                                    alloc::sync::Arc::ptr_eq(a, b)
                                }
                                _ => false,
                            };
                            owned_snap2 = Some(s2);
                            (owned_snap2.as_ref().unwrap(), p2, pr2, true, same)
                        }
                        None => continue,
                    }
                };
            if prot2 == 0 || !same_file {
                continue;
            }
            // Skip pages at/past EOF: fault-around blocks straddling EOF
            // otherwise manufactured beyond-EOF failures as pure noise. A
            // later genuine touch faults again as a primary. Present
            // neighbours were already skipped by the mask above; a racing
            // install is handled by file_demand_paging_fault's resident path.
            let past_eof = match use_snap {
                FileSnap::File { file, vma_off: off2, page: pg2 } => {
                    (*off2).saturating_add((*pg2).saturating_mul(PAGE_SIZE as u64))
                        >= file_size_of(file)
                }
                FileSnap::Mapped { .. } => false,
            };
            if !past_eof
                && file_demand_paging_fault(
                    mm,
                    use_snap,
                    prot2,
                    is_private2,
                    addr,
                    use_verify,
                    // Neighbours never preload: the mm READ is held here, so a
                    // cache miss must skip (best-effort) rather than read
                    // (AGENTS.md §16.16).
                    &Preloaded::None,
                ) != FileFault::Handled
            {
                #[cfg(feature = "dsp_verbose")]
                crate::dprintln!("[filefault] neighbour install failed pid={} addr={:#x}", crate::tasks::get_current_pid(), addr);
            }
        }
        drop(_pf_around);
        DispatchRes::Handled
    } else {
        #[cfg(feature = "dsp_verbose")]
        crate::dprintln!("[filefault] primary failed pid={} cr2={:#x}", crate::tasks::get_current_pid(), cr2);
        // COM1 too: debugcon tail is lost when QEMU is killed at test end.
        crate::print!("[ffprimary] pid={} cr2={:#x}\n", crate::tasks::get_current_pid(), cr2);
        DispatchRes::Failed
    }
}

/// Frame-based FILE_CACHE writeback (shared-dirty only; see the
/// poisoning note in the body). Drops NO reference: callers
/// put_page the PTE reference separately (unified PageMeta refcount).
///
/// NOTE (AGENTS.md §16.16): `node.write_at` below can park on the
/// journal, so callers must not hold the mm lock across this call.
/// Both current caller shapes satisfy it: `cow_write_fault` drops its
/// mm READ and the leaf ptl before calling, and the teardown/unmap
/// walks only queue the page (`space::defer_file_writeback`) --
/// the idle loop's `drain_deferred_writebacks` runs this with no mm
/// lock held.
pub fn writeback_file_page(frame: u64, dirty: bool) {
    let Some((inode, page_offset)) = crate::memory::dsocache::FRAME_TO_KEY.lock().get(&frame).copied()
    else {
        return;
    };
    // Write back only if dirty AND the page is shared-mapped. The DIRTY
    // bit alone is NOT sufficient evidence of a shared write: an
    // mprotect(PROT_WRITE) window on a MAP_PRIVATE RELRO region (ld.so
    // READ->RW->READ during relocation) makes the PTE writable in place
    // on the shared cache frame, stores set DIRTY, and the final
    // mprotect(READ) leaves FILE_CACHE|DIRTY|no-COW — flushing that to
    // the file permanently poisons the library (libgkcodecs). Linux
    // writes back only VM_SHARED pages; `shared` tracks exactly that.
    if dirty {
        // Collect under lock, write UNLOCKED (write_at sleep-waits on
        // the journal; holding DSO_CACHE across it let a same-CPU
        // demand fault reenter via prefetch contains_mask), then
        // clear the dirty flag under a fresh lock on success.
        let writeback: Option<(
            alloc::sync::Arc<dyn crate::fs::vfs::FileNode>,
            PhysAddr,
        )> = {
            let cache = crate::memory::dsocache::DSO_CACHE.lock();
            match cache.get(&(inode, page_offset)) {
                Some(entry) if entry.shared => {
                    entry.node.as_ref().map(|n| (n.clone(), entry.frame))
                }
                _ => None,
            }
        };
        if let Some((node, eframe)) = writeback {
            // Clamp the write to the file's current size: writeback never
            // extends a file (Linux block_write_full_page stops at i_size;
            // bytes past EOF in a shared mapping are discarded). The last
            // page of a file is partial, and writing the whole page back
            // grows a 12-byte file to 4096 -- LTP mmap01 requires bytes
            // past EOF not to be written back.
            let fsize = node.size() as u64;
            let n = if page_offset < fsize {
                ((fsize - page_offset) as usize).min(PAGE_SIZE as usize)
            } else {
                0
            };
            let wrote = if n > 0 {
                let buf = unsafe {
                    // SAFETY: the DSO entry's frame is live for this call
                    // (the caller holds its PTE/cache reference) and HHDM
                    // maps all physical memory (AGENTS.md §16.5).
                    core::slice::from_raw_parts((eframe.0 + HHDM_BASE.0) as *const u8, n)
                };
                node.write_at(page_offset as usize, buf).is_ok()
            } else {
                // Page wholly at/after EOF: nothing to write (and nothing
                // to retry later either).
                true
            };
            // Written back now: clear the flag so eviction does not
            // rewrite it later (e.g. after the node was truncated).
            // On failure leave it set — eviction retries the write.
            if wrote {
                if let Some(e) = crate::memory::dsocache::DSO_CACHE.lock().get_mut(&(inode, page_offset)) {
                    if e.frame == eframe {
                        e.dirty = false;
                    }
                }
            }
        } else if let Some(e) = crate::memory::dsocache::DSO_CACHE.lock().get_mut(&(inode, page_offset)) {
            // Not shared (or no backing node): never write back.
            e.dirty = false;
        }
    }
}

/// msync(MS_SYNC) writeback for the shared DSO-cache pages of `inode` in
/// `[start_off, end_off)`, clamped to the file's current size.
///
/// `dsocache::writeback_range` writes the full PAGE_SIZE through
/// `node.write_at`. That is wrong at EOF: Linux writeback never extends a
/// file. A page straddling EOF (the file's last, partial page) is written
/// only up to i_size, and a page wholly at/after EOF is not written at
/// all. Without the clamp, dirtying the tail of a mmap'd 12-byte file and
/// calling msync grows it to a full page (LTP mmap01).
pub fn msync_writeback_range(inode: u64, start_off: u64, end_off: u64) {
    let entries: alloc::vec::Vec<(u64, PhysAddr, Option<Arc<dyn crate::fs::vfs::FileNode>>)> = {
        let cache = dsocache::DSO_CACHE.lock();
        cache
            .iter()
            // msync writeback is for MAP_SHARED pages only (Linux msync
            // on a private mapping flushes nothing).
            .filter(|((ino, off), e)| *ino == inode && *off >= start_off && *off < end_off && e.shared)
            .map(|((_, off), e)| {
                // Writeback reference UNDER the cache lock (same rule as
                // dsocache::writeback_range): eviction removes an entry
                // only at refcount == 1 under this same lock.
                crate::memory::frame::page_ref_add(e.frame.0 >> 12, 1);
                (*off, e.frame, e.node.clone())
            })
            .collect()
    };
    for (off, frame, node) in entries {
        if let Some(node) = &node {
            let fsize = node.size() as u64;
            if off < fsize {
                let n = ((fsize - off) as usize).min(PAGE_SIZE as usize);
                let buf = unsafe {
                    // SAFETY: the writeback reference taken above keeps the
                    // frame allocated and unreusable for as long as it is
                    // held, and HHDM maps all of physical memory
                    // (AGENTS.md §16.5).
                    core::slice::from_raw_parts((frame.0 + HHDM_BASE.0) as *const u8, n)
                };
                let _ = node.write_at(off as usize, buf);
            }
        }
        if let Some(e) = dsocache::DSO_CACHE.lock().get_mut(&(inode, off)) {
            if e.frame == frame {
                e.dirty = false;
            }
        }
        // Drop the writeback reference only after the write completed.
        crate::memory::frame::page_ref_sub(frame.0 >> 12);
    }
}

/// Reads up to `buf.len()` bytes from a BlockFile at absolute file offset `off`.
/// Returns the number of bytes actually read (may be less at EOF).
fn block_read_at(start_sector: u64, size: usize, off: usize, buf: &mut [u8]) -> usize {
    if off >= size {
        return 0;
    }
    let to_read = core::cmp::min(size - off, buf.len());
    let mut blk_guard = crate::drivers::virtio::blk::BLK_DEV.lock();
    let Some(blk) = blk_guard.as_mut() else {
        return 0;
    };
    let mut bytes_read = 0;
    let mut bounce = [0u8; 512];
    while bytes_read < to_read {
        let current_offset = off + bytes_read;
        let sector_offset = (current_offset / 512) as u64;
        let offset_in_sector = current_offset % 512;
        let chunk = core::cmp::min(512 - offset_in_sector, to_read - bytes_read);
        if blk.read_sector(start_sector + sector_offset, &mut bounce).is_err() {
            break;
        }
        buf[bytes_read..bytes_read + chunk]
            .copy_from_slice(&bounce[offset_in_sector..offset_in_sector + chunk]);
        bytes_read += chunk;
    }
    bytes_read
}
