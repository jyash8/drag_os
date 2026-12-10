//! Physical frame allocator: binary buddy over all usable RAM
//! (Ferrite mm/frame.rs shape).
//!
//! Replaces the previous bump + sorted-free-run allocator, whose
//! double-free guard (`range_is_free_overlap`) scanned up to 4096
//! free runs on EVERY alloc/free under the FRAME_ALLOCATOR lock —
//! under fault/clone storms that convoy stretched to seconds
//! (observed RAW SPIN DEADLOCK panics on FRAME_ALLOCATOR). Buddy
//! alloc/free is O(log n) split/coalesce with no scans; the buddy
//! invariant (a block is either free or allocated, never both)
//! replaces the overlap guard by construction.
//!
//! Free blocks are chained intrusively: the first 8 bytes of a free
//! frame hold the next pointer (HHDM-mapped RAM, valid from init).
//! Largest block is 2^16 pages = 256 MiB (the kernel heap carve is
//! one contiguous 256 MiB allocation).

use shared::{
    boot::{MemoryRegion, MemoryRegionKind},
    memory::{
        address::{PAGE_SIZE, PhysAddr},
        allocator::FrameAllocator,
        error::AllocError,
    },
};

pub const MAX_ORDER: usize = 16;
const NONE: u64 = u64::MAX;

/// Per-page allocation reference counts (guard bitmap): 1 while a
/// page is handed out, 0 while free. Buddy operations are serialized
/// by the FRAME_ALLOCATOR lock, so plain accesses are exact — a
/// double-free or double-alloc panics HERE instead of silently
/// cycling a freelist (the previous allocator's overlap scan caught
/// these loudly; buddy must too). Covers the first 8 GiB of RAM;
/// pages beyond are unguarded (documented limit).
const REF_PAGES: usize = 1 << 21;
struct RefBitmap(core::cell::UnsafeCell<[u8; REF_PAGES]>);
// SAFETY: every access is under the FRAME_ALLOCATOR RawSpinLock
// (all BootInfoFrameAllocator entry points are called with it held
// via the FRAME_ALLOCATOR static or LockedFrameAllocator).
unsafe impl Sync for RefBitmap {}
static PAGE_REFS: RefBitmap = RefBitmap(core::cell::UnsafeCell::new([0; REF_PAGES]));

fn ref_get(idx: u64) -> u8 {
    if idx >= REF_PAGES as u64 {
        return 1; // unguarded: treat as allocated (free allowed)
    }
    // SAFETY: serialized by FRAME_ALLOCATOR lock (see above).
    unsafe { (*PAGE_REFS.0.get())[idx as usize] }
}

fn ref_set(idx: u64, v: u8) {
    if idx >= REF_PAGES as u64 {
        return;
    }
    // SAFETY: serialized by FRAME_ALLOCATOR lock (see above).
    unsafe {
        (*PAGE_REFS.0.get())[idx as usize] = v;
    }
}

pub struct BootInfoFrameAllocator {
    memory_map: &'static [MemoryRegion],
    /// Freelist heads per order (phys addr of first block, NONE empty).
    heads: [u64; MAX_ORDER + 1],
    /// Block count per order.
    counts: [u64; MAX_ORDER + 1],
    /// Total free blocks across orders (diagnostic parity with the
    /// old free-run count).
    free_blocks: u64,
    /// Total pages allocated via alloc_pages (leak detection).
    alloc_count: u64,
    /// Total pages deallocated via dealloc_pages.
    dealloc_count: u64,
    /// Initrd range eligible for adoption on first free: the initrd
    /// frames are excluded from decomposition (never allocated, refs
    /// stay 0) and clear_initrd() returns them to the pool after a
    /// successful ext4 mount. A dealloc into this range adopts the
    /// page (marks it allocated-then-free) instead of tripping the
    /// double-free guard; any other refs==0 free still panics.
    adopt: Option<(u64, u64)>,
}

impl BootInfoFrameAllocator {
    pub const fn new() -> Self {
        Self {
            memory_map: &[],
            heads: [NONE; MAX_ORDER + 1],
            counts: [0; MAX_ORDER + 1],
            free_blocks: 0,
            alloc_count: 0,
            dealloc_count: 0,
            adopt: None,
        }
    }

    /// `exclude` ranges (phys start,end) are carved out of usable
    /// regions and never handed out: the initrd tarball (referenced
    /// by InitrdFile vnodes for the system's lifetime) and the kernel
    /// image. The old bump allocator only reached such frames after
    /// ~2 GiB of allocation, hiding the bug; buddy decomposition
    /// makes every usable frame available immediately.
    pub unsafe fn init(&mut self, memory_map: &'static [MemoryRegion], exclude: &[(u64, u64)], adopt: Option<(u64, u64)>) {
        self.memory_map = memory_map;
        self.adopt = adopt;
        // Decompose each usable region into aligned buddy blocks.
        for region in memory_map.iter() {
            if region.kind != MemoryRegionKind::Usable {
                continue;
            }
            let start = region.start.as_u64();
            let mut addr = start.div_ceil(PAGE_SIZE) * PAGE_SIZE;
            let end = start.saturating_add(region.length as u64) & !(PAGE_SIZE - 1);
            while addr < end {
                // Jump over exclusion ranges; cap blocks at their start.
                let mut limit = end;
                let mut jumped = false;
                for &(es, ee) in exclude {
                    if addr >= es && addr < ee {
                        addr = ee.div_ceil(PAGE_SIZE) * PAGE_SIZE;
                        jumped = true;
                    }
                    if es > addr && es < limit {
                        limit = es;
                    }
                }
                if jumped {
                    continue;
                }
                if addr >= limit {
                    break;
                }
                let remaining = limit - addr;
                // Largest block allowed by alignment (lowbit; addr==0
                // is aligned to anything) and by remaining size.
                let by_align = if addr == 0 { u64::MAX } else { addr & addr.wrapping_neg() };
                let by_size = largest_pow2_le(remaining);
                let max_block = (PAGE_SIZE << MAX_ORDER) as u64;
                let size = by_align.min(by_size).min(max_block);
                let order = (size.trailing_zeros() - 12) as usize;
                self.push_block(addr, order);
                addr += size;
            }
        }
    }

    /// Returns a reference to the memory map (for diagnostics).
    pub fn memory_map(&self) -> &'static [MemoryRegion] {
        self.memory_map
    }

    /// Returns total allocations and deallocations (for leak detection).
    pub fn alloc_stats(&self) -> (u64, u64) {
        (self.alloc_count, self.dealloc_count)
    }

    /// Number of blocks currently on the free lists.
    pub fn free_count(&self) -> usize {
        self.free_blocks as usize
    }

    pub fn free_frames(&self) -> u64 {
        let mut total = 0u64;
        for o in 0..=MAX_ORDER {
            total += self.counts[o] << o;
        }
        total
    }

    pub fn memory_stats(&self) -> (u64, u64) {
        let mut total_pages = 0;
        let mut usable_pages = 0;
        for region in self.memory_map.iter() {
            total_pages += region.page_count();
            if region.kind == MemoryRegionKind::Usable {
                usable_pages += region.page_count();
            }
        }
        let total_bytes = total_pages as u64 * PAGE_SIZE;
        let usable_bytes = usable_pages as u64 * PAGE_SIZE;

        (total_bytes, usable_bytes)
    }

    // Doubly-linked intrusive freelists: offset 0 = next,
    // offset 8 = prev, offset 16 = FREE_MAGIC while free. O(1)
    // unlink keeps coalescing walks off the FRAME lock's critical
    // path (batch teardown frees are O(1) each, not O(list)).
    // SAFETY (all list ops): `addr` is a free buddy block inside a
    // Usable region; HHDM maps all RAM (AGENTS §16.5), so writing
    // the intrusive links at its first 24 bytes is sound. Block
    // contents are otherwise dead (free frames hold no live data —
    // teardown clears PTEs and flushes TLBs before dealloc).
    /// Free-block marker word (offset 16) with the block order
    /// encoded in the low bits: FREE_MAGIC + order. Coalesce must
    /// only merge with a buddy free AT THE SAME ORDER (Ferrite
    /// PageMeta.order check); a bare magic match merged across
    /// order boundaries and corrupted both freelists (unlinking a
    /// block from the wrong order's list via its prev/next words).
    const FREE_MAGIC: u64 = 0xB0DD_1E55_FEE1_F00D;

    fn set_word(&self, addr: u64, off: u64, v: u64) {
        unsafe {
            *((addr + shared::boot::boot_info::HHDM_BASE.0 + off) as *mut u64) = v;
        }
    }

    fn get_word(&self, addr: u64, off: u64) -> u64 {
        unsafe { *((addr + shared::boot::boot_info::HHDM_BASE.0 + off) as *const u64) }
    }

    fn push_block(&mut self, addr: u64, order: usize) {
        let head = self.heads[order];
        self.set_word(addr, 0, head);
        self.set_word(addr, 8, NONE);
        self.set_word(addr, 16, Self::FREE_MAGIC + order as u64);
        if head != NONE {
            self.set_word(head, 8, addr);
        }
        self.heads[order] = addr;
        self.counts[order] += 1;
        self.free_blocks += 1;
    }

    /// Pop the head block of `order`. Caller checked non-empty.
    fn pop_block(&mut self, order: usize) -> u64 {
        let addr = self.heads[order];
        debug_assert!(addr != NONE);
        let next = self.get_word(addr, 0);
        self.heads[order] = next;
        if next != NONE {
            self.set_word(next, 8, NONE);
        }
        self.set_word(addr, 16, 0);
        self.counts[order] -= 1;
        self.free_blocks -= 1;
        addr
    }

    /// Unlink `target` from order's list in O(1) via its prev/next
    /// words. Returns true iff the block was free (magic present).
    fn remove_block(&mut self, target: u64, order: usize) -> bool {
        if self.get_word(target, 16) != Self::FREE_MAGIC + order as u64 {
            return false;
        }
        let prev = self.get_word(target, 8);
        let next = self.get_word(target, 0);
        if prev == NONE {
            debug_assert!(self.heads[order] == target);
            self.heads[order] = next;
        } else {
            self.set_word(prev, 0, next);
        }
        if next != NONE {
            self.set_word(next, 8, prev);
        }
        self.set_word(target, 16, 0);
        self.counts[order] -= 1;
        self.free_blocks -= 1;
        true
    }
}

fn largest_pow2_le(mut n: u64) -> u64 {
    if n == 0 {
        return 0;
    }
    let mut p: u64 = 1;
    while p <= n / 2 {
        p <<= 1;
    }
    // p is the largest power of two <= n (n>=1); for n==1 the loop
    // does not run and p==1.
    let _ = &mut n;
    p
}

fn order_for_pages(pages: usize) -> Option<usize> {
    if pages == 0 || pages > (1usize << MAX_ORDER) {
        return None;
    }
    let mut o = 0usize;
    while (1usize << o) < pages {
        o += 1;
    }
    Some(o)
}

impl FrameAllocator for BootInfoFrameAllocator {
    fn alloc_pages(&mut self, count: usize, _align: u64) -> Result<PhysAddr, AllocError> {
        // _align ignored (as before): buddy blocks are naturally
        // aligned to their size, which covers page alignment.
        let target = order_for_pages(count).ok_or(AllocError::OutOfMemory)?;
        let mut order = target;
        while order <= MAX_ORDER && self.counts[order] == 0 {
            order += 1;
        }
        if order > MAX_ORDER {
            return Err(AllocError::OutOfMemory);
        }
        let mut addr = self.pop_block(order);
        // Split down to the target order, parking buddies on their lists.
        while order > target {
            order -= 1;
            let buddy = addr + ((PAGE_SIZE as u64) << order);
            self.push_block(buddy, order);
        }
        self.alloc_count += count as u64;
        for i in 0..count as u64 {
            let idx = (addr >> 12) + i;
            if ref_get(idx) != 0 {
                panic!("BUDDY DOUBLE ALLOC addr={:#x} page={}", addr, i);
            }
            ref_set(idx, 1);
        }
        Ok(PhysAddr(addr))
    }

    fn dealloc_pages(&mut self, addr: PhysAddr, pages: usize) {
        self.dealloc_count += pages as u64;
        for i in 0..pages as u64 {
            let idx = (addr.as_u64() >> 12) + i;
            if ref_get(idx) == 0 {
                // Adopt-on-first-free for the initrd reclaim path
                // (clear_initrd): excluded frames were never marked
                // allocated; adopting marks them so the normal
                // coalesce/push below takes ownership exactly once.
                let phys = addr.as_u64() + i * PAGE_SIZE as u64;
                match self.adopt {
                    Some((a, b)) if phys >= a && phys < b => {}
                    _ => panic!("BUDDY DOUBLE FREE addr={:#x} page={}", addr.as_u64(), i),
                }
            }
            ref_set(idx, 0);
        }
        let Some(mut order) = order_for_pages(pages) else {
            return;
        };
        let mut addr = addr.as_u64();
        // Coalesce with buddies while the buddy block is free.
        while order < MAX_ORDER {
            let buddy = addr ^ ((PAGE_SIZE as u64) << order);
            if !self.remove_block(buddy, order) {
                break;
            }
            addr = addr.min(buddy);
            order += 1;
        }
        self.push_block(addr, order);
    }
}
