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

/// Per-page metadata (Ferrite `PageMeta` / Linux `struct page` shape):
/// one small record per frame in a static array, indexed by pfn.
/// `state`/`order` are buddy-internal (only touched under the
/// FRAME_ALLOCATOR lock); `refcount` counts references (buddy owner +
/// PTE mappings + DSO-cache residency — wired up in the refcount
/// unification step; alloc sets 1, free requires 1 today).
///
/// BSS-zero-initialized: META_FREE=0 is the zero state, and `init`
/// marks every covered page RESERVED before decomposition so stale
/// FREE+order0 interiors can never alias a coalesce probe. Coverage
/// is the first 8 GiB (1<<21 pages, same as the old bitmap); pages
/// beyond are unguarded (documented limit).
#[repr(C)]
pub struct PageMeta {
    pub refcount: core::sync::atomic::AtomicU32,
    pub order: u8,
    /// Buddy state (FREE/ALLOC/RESERVED). Atomic because put_page
    /// reads it outside the FRAME lock (teardown paths); buddy ops
    /// still only mutate it under the lock.
    pub state: core::sync::atomic::AtomicU8,
    pub _pad: [u8; 2],
}

pub const META_FREE: u8 = 0;
pub const META_ALLOC: u8 = 1;
pub const META_RESERVED: u8 = 2;
const META_PAGES: usize = 1 << 21;
const META_ZERO: PageMeta = PageMeta {
    refcount: core::sync::atomic::AtomicU32::new(0),
    order: 0,
    state: core::sync::atomic::AtomicU8::new(META_FREE),
    _pad: [0; 2],
};
static mut PAGE_META: [PageMeta; META_PAGES] = [const { META_ZERO }; META_PAGES];

fn meta_of(pfn: usize) -> Option<&'static PageMeta> {
    if pfn >= META_PAGES {
        return None;
    }
    // SAFETY: static array, never moves; pfn bounds-checked above.
    // Shared ref used only for buddy-lock-serialized reads of
    // order/state and atomic refcount access.
    Some(unsafe { &*(core::ptr::addr_of!(PAGE_META) as *const PageMeta).add(pfn) })
}

fn meta_of_mut(pfn: usize) -> Option<&'static mut PageMeta> {
    if pfn >= META_PAGES {
        return None;
    }
    // SAFETY: as meta_of; callers hold FRAME_ALLOCATOR (all buddy ops
    // serialized), so no concurrent &mut exists.
    Some(unsafe { &mut *(core::ptr::addr_of_mut!(PAGE_META) as *mut PageMeta).add(pfn) })
}

/// Current refcount for a frame (0 beyond meta coverage: unguarded).
pub fn page_refcount(frame_pfn: u64) -> u32 {
    match meta_of(frame_pfn as usize) {
        Some(m) => m.refcount.load(core::sync::atomic::Ordering::Relaxed),
        None => 0,
    }
}

/// Add references to a frame (one per new PTE mapping / cache hold).
pub fn page_ref_add(frame_pfn: u64, delta: u32) {
    if let Some(m) = meta_of(frame_pfn as usize) {
        m.refcount
            .fetch_add(delta, core::sync::atomic::Ordering::Relaxed);
    }
}

/// Drop one PTE/owner reference (Linux put_page): returns true iff
/// the count hit zero (caller deallocs after its TLB flush).
/// Non-buddy frames (state != ALLOC) are ignored -- there is no
/// reference to drop (non-RAM PTE bits, free/reserved frames).
pub fn put_page(frame_pfn: u64) -> bool {
    let Some(m) = meta_of(frame_pfn as usize) else {
        return false;
    };
    if m.state.load(core::sync::atomic::Ordering::Relaxed) != META_ALLOC {
        return false;
    }
    m.refcount
        .fetch_sub(1, core::sync::atomic::Ordering::AcqRel)
        == 1
}

/// Drop one reference; returns true iff this was the last (now 0).
pub fn page_ref_sub(frame_pfn: u64) -> bool {
    match meta_of(frame_pfn as usize) {
        Some(m) => {
            m.refcount
                .fetch_sub(1, core::sync::atomic::Ordering::AcqRel)
                == 1
        }
        None => false,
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
        // Mark every covered page RESERVED before decomposition so
        // free-block interiors never alias a FREE+order0 coalesce
        // probe (BSS zero state is FREE=0/order=0).
        let max_pfn = memory_map
            .iter()
            .map(|r| (r.start.as_u64() + r.length as u64) >> 12)
            .max()
            .unwrap_or(0) as usize;
        for pfn in 0..max_pfn.min(META_PAGES) {
            if let Some(m) = meta_of_mut(pfn) {
                m.state.store(META_RESERVED, core::sync::atomic::Ordering::Relaxed);
            }
        }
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
        if let Some(m) = meta_of_mut((addr >> 12) as usize) {
            m.order = order as u8;
            m.state.store(META_FREE, core::sync::atomic::Ordering::Relaxed);
        }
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
        // Head meta intentionally left FREE here: alloc_pages' guard
        // loop sets ALLOC per page (and would false-panic on a
        // pop-time ALLOC set). All under the FRAME lock, so no
        // coalesce probe can observe the transient FREE head.
        self.counts[order] -= 1;
        self.free_blocks -= 1;
        addr
    }

    /// Unlink `target` from order's list in O(1) via its prev/next
    /// words. Returns true iff the block was free (magic present).
    fn remove_block(&mut self, target: u64, order: usize) -> bool {
        // Coalesce probe (Ferrite PageMeta check): only a head page
        // marked FREE at exactly this order may merge.
        match meta_of((target >> 12) as usize) {
            Some(m)
                if m.state.load(core::sync::atomic::Ordering::Relaxed) == META_FREE
                    && m.order == order as u8 => {}
            _ => return false,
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
        if let Some(m) = meta_of_mut((target >> 12) as usize) {
            m.state.store(META_RESERVED, core::sync::atomic::Ordering::Relaxed);
        }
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
            let pfn = ((addr >> 12) + i) as usize;
            if let Some(m) = meta_of_mut(pfn) {
                if m.state.load(core::sync::atomic::Ordering::Relaxed) == META_ALLOC {
                    panic!("BUDDY DOUBLE ALLOC addr={:#x} page={}", addr, i);
                }
                m.state.store(META_ALLOC, core::sync::atomic::Ordering::Relaxed);
                m.refcount.store(1, core::sync::atomic::Ordering::Relaxed);
            }
        }
        Ok(PhysAddr(addr))
    }

    fn dealloc_pages(&mut self, addr: PhysAddr, pages: usize) {
        self.dealloc_count += pages as u64;
        for i in 0..pages as u64 {
            let pfn = ((addr.as_u64() >> 12) + i) as usize;
            if let Some(m) = meta_of_mut(pfn) {
                if m.state.load(core::sync::atomic::Ordering::Relaxed) == META_ALLOC {
                    let rc = m.refcount.load(core::sync::atomic::Ordering::Relaxed);
                    if rc > 1 {
                        panic!(
                            "BUDDY DEALLOC WITH REFS addr={:#x} page={} refs={}",
                            addr.as_u64(),
                            i,
                            rc
                        );
                    }
                }
                if m.state.load(core::sync::atomic::Ordering::Relaxed) != META_ALLOC {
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
                m.state.store(META_RESERVED, core::sync::atomic::Ordering::Relaxed);
                m.refcount.store(0, core::sync::atomic::Ordering::Relaxed);
            }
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
