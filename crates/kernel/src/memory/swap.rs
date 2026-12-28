//! Anonymous-page swap over a preallocated ext4 file.
//!
//! Swap entries are non-present PTEs with the `SWAP` software bit (bit 55)
//! and the swap slot in the address field. Only private anonymous pages
//! owned by a single PTE are swapped out; shared/COW/file/device mappings
//! are left alone.
//!
//! I/O is issued through the filesystem's raw `SectorReader` (not the ext4
//! block cache or journal), so swap-out does not allocate cache entries or
//! touch filesystem metadata under memory pressure. No lock is held across
//! the device transfer: the slot table is locked only to allocate/free a
//! slot, and the leaf page-table lock is held only for the PTE swap.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use shared::boot::boot_info::HHDM_BASE;
use shared::memory::address::{PhysAddr, VirtAddr, PAGE_SIZE};
use shared::memory::allocator::FrameAllocator;
use shared::memory::flags::PageTableFlags;

use crate::arch::{Arch, Current};
use crate::fs::reader::SectorReader;
use crate::memory::space;
use crate::memory::vma::{Mm, VmaKind, MAP_SHARED};
use crate::memory::FRAME_ALLOCATOR;
use crate::smp::ProcArc;
use crate::sync::spinlock::SpinLock;

const SLOT_FREE: u8 = 0;
const SLOT_BUSY: u8 = 1;
const SLOT_READY: u8 = 2;

/// A validated swap backing file (reader + physical block list supplied by
/// ext4 at `swapon` time).
pub struct SwapGeometry {
    pub reader: Arc<dyn SectorReader>,
    /// One physical 4 KiB block per swap slot.
    pub blocks: Vec<u64>,
    pub block_size: usize,
    pub path: String,
}

struct SwapDevice {
    reader: Arc<dyn SectorReader>,
    blocks: Vec<u64>,
    state: Vec<u8>,
    sectors_per_block: u64,
    path: String,
}

impl SwapDevice {
    fn free_count(&self) -> u64 {
        self.state.iter().filter(|&&s| s == SLOT_FREE).count() as u64
    }
}

static SWAP: SpinLock<Option<SwapDevice>> = SpinLock::new(None);
static SWAP_ACTIVE: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// Enable a swap file. Returns 0 or a negative errno (as u64).
pub fn enable(geom: SwapGeometry) -> u64 {
    if geom.block_size != PAGE_SIZE as usize {
        return crate::syscalls::EINVAL;
    }
    if geom.blocks.is_empty() {
        return crate::syscalls::EINVAL;
    }
    let sectors_per_block = (geom.block_size / 512) as u64;
    let slots = geom.blocks.len();
    let log_path = geom.path.clone();
    let mut g = SWAP.lock();
    if g.is_some() {
        return crate::syscalls::EBUSY;
    }
    *g = Some(SwapDevice {
        reader: geom.reader,
        blocks: geom.blocks,
        state: alloc::vec![SLOT_FREE; slots],
        sectors_per_block,
        path: geom.path,
    });
    drop(g);
    SWAP_ACTIVE.store(true, core::sync::atomic::Ordering::Release);
    crate::dprintln!("[swap] enabled slots={} path={}", slots, log_path);
    0
}

/// Disable swap. Refuses while pages remain swapped out (EBUSY).
pub fn disable() -> u64 {
    let mut g = SWAP.lock();
    let Some(dev) = g.as_ref() else {
        return crate::syscalls::EINVAL;
    };
    if dev.state.iter().any(|&s| s != SLOT_FREE) {
        return crate::syscalls::EBUSY;
    }
    let path = dev.path.clone();
    *g = None;
    SWAP_ACTIVE.store(false, core::sync::atomic::Ordering::Release);
    drop(g);
    crate::dprintln!("[swap] disabled path={}", path);
    0
}

/// (total slots, free slots) in 4 KiB pages.
pub fn stats() -> (u64, u64) {
    match SWAP.try_lock() {
        Some(g) => match g.as_ref() {
            Some(dev) => (dev.blocks.len() as u64, dev.free_count()),
            None => (0, 0),
        },
        None => (0, 0),
    }
}

pub fn is_enabled() -> bool {
    SWAP_ACTIVE.load(core::sync::atomic::Ordering::Acquire)
}

#[derive(Clone)]
struct SlotIo {
    reader: Arc<dyn SectorReader>,
    sector: u64,
    n_sectors: usize,
}

fn alloc_slot() -> Option<(u64, SlotIo)> {
    let mut g = SWAP.lock();
    let dev = g.as_mut()?;
    let idx = dev.state.iter().position(|&s| s == SLOT_FREE)?;
    dev.state[idx] = SLOT_BUSY;
    let sector = dev.blocks[idx].checked_mul(dev.sectors_per_block)?;
    Some((
        idx as u64,
        SlotIo {
            reader: dev.reader.clone(),
            sector,
            n_sectors: dev.sectors_per_block as usize,
        },
    ))
}

fn slot_io(slot: u64, require_ready: bool) -> Option<SlotIo> {
    let g = SWAP.lock();
    let dev = g.as_ref()?;
    let idx = usize::try_from(slot).ok()?;
    let &state = dev.state.get(idx)?;
    if require_ready {
        if state != SLOT_READY {
            return None;
        }
    } else if state == SLOT_FREE {
        return None;
    }
    let sector = dev.blocks[idx].checked_mul(dev.sectors_per_block)?;
    Some(SlotIo {
        reader: dev.reader.clone(),
        sector,
        n_sectors: dev.sectors_per_block as usize,
    })
}

fn mark_ready(slot: u64) {
    let mut g = SWAP.lock();
    if let Some(dev) = g.as_mut() {
        if let Some(s) = dev.state.get_mut(slot as usize) {
            if *s == SLOT_BUSY {
                *s = SLOT_READY;
            }
        }
    }
}

fn free_slot(slot: u64) {
    let mut g = SWAP.lock();
    if let Some(dev) = g.as_mut() {
        if let Some(s) = dev.state.get_mut(slot as usize) {
            *s = SLOT_FREE;
        }
    }
}

/// Release a swap slot referenced by a non-present swap PTE (teardown/unmap).
pub fn free_slot_by_slot(slot: u64) {
    free_slot(slot);
}

/// Copy a ready swap slot to a fresh slot for fork. Uses 512-byte sector
/// buffers so it does not allocate or put 4 KiB on the kernel stack.
pub fn duplicate_slot(old_slot: u64) -> Option<u64> {
    let old_io = slot_io(old_slot, true)?;
    let (new_slot, new_io) = alloc_slot()?;
    if old_io.n_sectors != PAGE_SIZE as usize / 512 || new_io.n_sectors != old_io.n_sectors {
        free_slot(new_slot);
        return None;
    }
    let mut sector = [0u8; 512];
    for i in 0..old_io.n_sectors {
        if old_io.reader.read_sector(old_io.sector + i as u64, &mut sector).is_err()
            || new_io
                .reader
                .write_sector(new_io.sector + i as u64, &sector)
                .is_err()
        {
            free_slot(new_slot);
            return None;
        }
    }
    mark_ready(new_slot);
    Some(new_slot)
}

fn flush_page(proc: &ProcArc, va: u64) -> bool {
    crate::smp::flush_tlb_page_mm(proc, va)
}

/// Swap out one private anonymous page at `va` in `proc`. Returns true only
/// if a present page was written to swap and its frame released.
pub fn swap_out_page(proc: &ProcArc, cr3: PhysAddr, va: u64) -> bool {
    if va & (PAGE_SIZE - 1) != 0 {
        return false;
    }
    let Some((slot, io)) = alloc_slot() else {
        return false;
    };
    let orig;
    let pfn;
    {
        let Some((ptl, entry)) = space::ptl_lock_leaf_entry(cr3, va, HHDM_BASE.0) else {
            free_slot(slot);
            return false;
        };
        let flags = entry.flags();
        if !entry.is_present()
            || !flags.contains(PageTableFlags::USER)
            || !flags.contains(PageTableFlags::WRITABLE)
            || flags.contains(PageTableFlags::COW)
            || flags.contains(PageTableFlags::FILE_CACHE)
            || flags.contains(PageTableFlags::SHARED)
            || flags.contains(PageTableFlags::COUNTED_SHARED)
            || flags.contains(PageTableFlags::MMIO)
        {
            drop(ptl);
            free_slot(slot);
            return false;
        }
        pfn = entry.address().as_u64() >> 12;
        if crate::memory::frame::page_refcount(pfn) != 1 {
            drop(ptl);
            free_slot(slot);
            return false;
        }
        orig = *entry;
        let keep = flags
            & !(PageTableFlags::PRESENT
                | PageTableFlags::COW
                | PageTableFlags::DEMAND_PAGING
                | PageTableFlags::FILE_CACHE);
        entry.clear();
        entry.set_address(PhysAddr(slot << 12));
        entry.set_flags(keep | PageTableFlags::SWAP);
        drop(ptl);
    }
    if !flush_page(proc, va) {
        // Frozen remote CPU may keep the old translation; restore the PTE
        // and leak nothing into the swap slot.
        if let Some((ptl, entry)) = space::ptl_lock_leaf_entry(cr3, va, HHDM_BASE.0) {
            if !entry.is_present()
                && entry.flags().contains(PageTableFlags::SWAP)
                && (entry.address().as_u64() >> 12) == slot
            {
                *entry = orig;
            }
            drop(ptl);
        }
        let _ = crate::smp::flush_tlb_page(va);
        free_slot(slot);
        return false;
    }
    // PTE is gone from every TLB; this frame is now exclusively ours.
    let src = unsafe {
        core::slice::from_raw_parts(
            (HHDM_BASE.0 + (pfn << 12)) as *const u8,
            PAGE_SIZE as usize,
        )
    };
    let ok = io.n_sectors == (PAGE_SIZE as usize / 512)
        && io.reader.write_sectors(io.sector, src).is_ok();
    if !ok {
        if let Some((ptl, entry)) = space::ptl_lock_leaf_entry(cr3, va, HHDM_BASE.0) {
            if !entry.is_present()
                && entry.flags().contains(PageTableFlags::SWAP)
                && (entry.address().as_u64() >> 12) == slot
            {
                *entry = orig;
            }
            drop(ptl);
        }
        let _ = crate::smp::flush_tlb_page(va);
        free_slot(slot);
        return false;
    }
    mark_ready(slot);
    if crate::memory::frame::put_page(pfn) {
        FRAME_ALLOCATOR
            .lock()
            .dealloc_pages(PhysAddr(pfn << 12), 1);
    }
    crate::dprintln!("[swap] out va={:#x} slot={} pfn={:#x}", va, slot, pfn << 12);
    true
}

/// Handle a page fault on a non-present swap PTE. Returns true if the page
/// was installed (or became resident by a racing installer).
pub fn swap_in_fault(
    proc: Option<&ProcArc>,
    mm: Option<&Arc<Mm>>,
    va: u64,
    is_write: bool,
    phys_offset: u64,
) -> bool {
    if va & (PAGE_SIZE - 1) != 0 {
        return false;
    }
    let cr3 = match proc {
        Some(p) => p.lock().cr3,
        None => Current::root(),
    };
    let (slot, saved_flags) = {
        let Some(entry) = space::leaf_entry_current(VirtAddr(va), phys_offset) else {
            return false;
        };
        let flags = entry.flags();
        if entry.is_present() || !flags.contains(PageTableFlags::SWAP) {
            return false;
        }
        (entry.address().as_u64() >> 12, flags)
    };
    let Some(io) = slot_io(slot, true) else {
        return false;
    };
    // A valid anonymous VMA must cover this page; never fault a swap entry
    // into a hole left by concurrent teardown.
    if let Some(mm) = mm {
        let vg = mm.vmas.lock();
        let Some(vma) = vg.find(va) else {
            return false;
        };
        if matches!(
            vma.kind,
            VmaKind::File { .. } | VmaKind::MappedFile { .. } | VmaKind::Device { .. }
        ) {
            return false;
        }
    }
    let new_frame = match alloc_page_reclaiming() {
        Some(f) => f,
        None => return false,
    };
    let dst = unsafe {
        core::slice::from_raw_parts_mut(
            (new_frame + phys_offset).as_mut_ptr::<u8>(),
            PAGE_SIZE as usize,
        )
    };
    if io.n_sectors != (PAGE_SIZE as usize / 512)
        || io.reader.read_sectors(io.sector, dst).is_err()
    {
        FRAME_ALLOCATOR.lock().dealloc_pages(new_frame, 1);
        return false;
    }
    let Some((ptl, entry)) = space::ptl_lock_leaf_entry(cr3, va, phys_offset) else {
        FRAME_ALLOCATOR.lock().dealloc_pages(new_frame, 1);
        return false;
    };
    let still_swap = !entry.is_present()
        && entry.flags().contains(PageTableFlags::SWAP)
        && (entry.address().as_u64() >> 12) == slot;
    if !still_swap {
        let present = entry.is_present();
        drop(ptl);
        FRAME_ALLOCATOR.lock().dealloc_pages(new_frame, 1);
        return present;
    }
    let mut restore = saved_flags & !PageTableFlags::SWAP;
    restore.insert(PageTableFlags::PRESENT);
    restore.insert(PageTableFlags::USER);
    if is_write {
        restore.insert(PageTableFlags::WRITABLE);
    }
    entry.set_address(new_frame);
    entry.set_flags(restore);
    drop(ptl);
    space::invlpg(va);
    free_slot(slot);
    crate::dprintln!(
        "[swap] in va={:#x} slot={} pfn={:#x}",
        va,
        slot,
        new_frame.as_u64() >> 12
    );
    true
}

/// Allocate one 4 KiB frame, reclaiming a swapped-out anonymous page once
/// if the buddy allocator is empty. The caller must not hold FRAME_ALLOCATOR.
pub fn alloc_one_or_reclaim() -> Result<PhysAddr, shared::memory::error::AllocError> {
    let mut last_err = shared::memory::error::AllocError::OutOfMemory;
    for _ in 0..256 {
        // Keep the FRAME_ALLOCATOR guard in its own block: a `match` scrutinee
        // temporary lives to the end of the match, so holding it into the
        // reclaim arm would re-enter the allocator through slab/Vec allocation.
        let first = { FRAME_ALLOCATOR.lock().alloc_pages(1, PAGE_SIZE) };
        match first {
            Ok(f) => return Ok(f),
            Err(e) => last_err = e,
        }
        // Reclaim two pages: one for the faulting data page and one in
        // case map_4k also needs a page-table frame. Another CPU can consume
        // the reclaimed frame before our retry, so loop while swap has pages.
        let (got, contended) = reclaim_pages_status(2);
        if got == 0 {
            let retry = { FRAME_ALLOCATOR.lock().alloc_pages(1, PAGE_SIZE) };
            if let Ok(f) = retry {
                return Ok(f);
            }
            if contended {
                core::hint::spin_loop();
                continue;
            }
            let mut freed = false;
            for _ in 0..8 {
                if crate::memory::dsocache::evict_clean_and_free() {
                    freed = true;
                } else {
                    break;
                }
            }
            if freed {
                if let Ok(f) = FRAME_ALLOCATOR.lock().alloc_pages(1, PAGE_SIZE) {
                    return Ok(f);
                }
                continue;
            }
            break;
        }
    }
    Err(last_err)
}

fn alloc_page_reclaiming() -> Option<PhysAddr> {
    for _ in 0..256 {
        let first = { FRAME_ALLOCATOR.lock().alloc_pages(1, PAGE_SIZE) };
        if let Ok(f) = first {
            return Some(f);
        }
        let (got, contended) = reclaim_pages_status(2);
        if got == 0 {
            if let Ok(f) = FRAME_ALLOCATOR.lock().alloc_pages(1, PAGE_SIZE) {
                return Some(f);
            }
            if contended {
                core::hint::spin_loop();
                continue;
            }
            let mut freed = false;
            for _ in 0..8 {
                if crate::memory::dsocache::evict_clean_and_free() {
                    freed = true;
                } else {
                    break;
                }
            }
            if freed {
                if let Ok(f) = FRAME_ALLOCATOR.lock().alloc_pages(1, PAGE_SIZE) {
                    return Some(f);
                }
                continue;
            }
            break;
        }
    }
    None
}

struct SwapRange {
    proc: ProcArc,
    cr3: PhysAddr,
    start: u64,
    end: u64,
}

const MAX_RECLAIM_RANGES: usize = 64;

fn push_proc_swap_ranges(
    proc: &ProcArc,
    out: &mut [Option<SwapRange>; MAX_RECLAIM_RANGES],
    n: &mut usize,
    contended: &mut bool,
) {
    let p = match proc.try_lock() {
        Some(g) => g,
        None => {
            *contended = true;
            return;
        }
    };
    if p.pid <= 1 || p.status == crate::tasks::ProcessStatus::Zombie {
        return;
    }
    let cr3 = p.cr3;
    let vm = p.mm.vmas.try_lock();
    let Some(vg) = vm else {
        *contended = true;
        return;
    };
    for v in vg.vmas.iter().rev() {
        if *n >= MAX_RECLAIM_RANGES {
            break;
        }
        if (v.flags & MAP_SHARED) != 0 {
            continue;
        }
        if !matches!(v.kind, VmaKind::Anonymous | VmaKind::Heap | VmaKind::Stack) {
            continue;
        }
        if (v.prot & crate::memory::vma::PROT_READ) == 0
            || (v.prot & crate::memory::vma::PROT_WRITE) == 0
        {
            continue;
        }
        if v.start < v.end {
            out[*n] = Some(SwapRange {
                proc: proc.clone(),
                cr3,
                start: v.start,
                end: v.end,
            });
            *n += 1;
        }
    }
}

fn snapshot_swap_ranges(
) -> ([Option<SwapRange>; MAX_RECLAIM_RANGES], usize, bool) {
    // Fixed-size stack storage: reclaim runs when frame allocation has
    // failed, so a Vec/slab allocation here would panic on OOM.
    let mut out: [Option<SwapRange>; MAX_RECLAIM_RANGES] =
        core::array::from_fn(|_| None);
    let mut n = 0usize;
    let mut contended = false;
    // Reclaim from the faulting process itself. Swapping another process's
    // live stack while it is running can deadlock its page-in when RAM and
    // swap are both full; keep pressure local to the allocator.
    if let Some(cur) = crate::tasks::fault_capture_proc() {
        push_proc_swap_ranges(&cur, &mut out, &mut n, &mut contended);
        return (out, n, contended);
    }
    let Some(table) = crate::tasks::PROCESS_TABLE.try_lock() else {
        return (out, 0, true);
    };
    // No faulting process (kernel context): newest processes first.
    for proc in table.values().rev() {
        if n >= MAX_RECLAIM_RANGES {
            break;
        }
        push_proc_swap_ranges(proc, &mut out, &mut n, &mut contended);
    }
    (out, n, contended)
}

fn reclaim_pages_status(need: usize) -> (usize, bool) {
    if need == 0 || !is_enabled() {
        return (0, false);
    }
    let (ranges, n, contended) = snapshot_swap_ranges();
    if n == 0 {
        return (0, contended);
    }
    let mut done = 0usize;
    let mut attempts = 0usize;
    'outer: for idx in 0..n {
        let Some(r) = ranges[idx].as_ref() else {
            continue;
        };
        let mut va = r.start & !(PAGE_SIZE - 1);
        while va < r.end {
            if attempts >= 65536 {
                break 'outer;
            }
            attempts += 1;
            if swap_out_page(&r.proc, r.cr3, va) {
                done += 1;
                if done >= need {
                    break 'outer;
                }
            }
            va += PAGE_SIZE;
        }
    }
    (done, contended)
}

/// Reclaim up to `need` anonymous pages across processes by swapping them
/// out. Returns the number of pages actually swapped out.
pub fn reclaim_pages(need: usize) -> usize {
    reclaim_pages_status(need).0
}

/// `MADV_PAGEOUT` for the current process range: swap out present private
/// anonymous pages in `[start, end)`. Returns pages swapped out.
pub fn pageout_current_range(start: u64, end: u64) -> usize {
    if !is_enabled() {
        return 0;
    }
    let Some(proc) = space::current_proc_arc() else {
        return 0;
    };
    let (cr3, pieces) = {
        let p = match proc.try_lock() {
            Some(g) => g,
            None => return 0,
        };
        let cr3 = p.cr3;
        let vm = match p.mm.vmas.try_lock() {
            Some(g) => g,
            None => return 0,
        };
        let mut pieces: Vec<(u64, u64)> = Vec::new();
        for v in &vm.vmas {
            if (v.flags & MAP_SHARED) != 0 {
                continue;
            }
            if !matches!(v.kind, VmaKind::Anonymous | VmaKind::Heap | VmaKind::Stack) {
                continue;
            }
            let s = v.start.max(start) & !(PAGE_SIZE - 1);
            let e = v.end.min(end);
            if s < e {
                pieces.push((s, e));
            }
        }
        (cr3, pieces)
    };
    let mut done = 0usize;
    for (s, e) in pieces {
        let mut va = s;
        while va < e {
            if swap_out_page(&proc, cr3, va) {
                done += 1;
            }
            va += PAGE_SIZE;
        }
    }
    done
}
