//! Kernel heap allocator: Bonwick-style two-magazine ("sheaf")
//! per-CPU slab over a global depot (Ferrite mm/heap.rs shape).
//!
//! The previous design serialized every allocation system-wide on
//! one IRQ-masking SpinLock (depot free lists + fallback Heap).
//! Now the fast path is the owning CPU's magazine: lock-free of
//! depot contention, taken under a per-CPU SpinLock (IRQs masked
//! for the magazine critical section, nanoseconds). Each CPU/class
//! owns two sheaves (`main` + `spare`, MAG_CAP blocks each): alloc
//! pops `main`, or swaps `main <-> spare` in O(1) when `main`
//! empties — no depot lock either way. Only when BOTH sheaves are
//! empty does alloc exchange with the depot, taking a WHOLE sheaf
//! (`Depot::take_sheaf`: a barn sheaf, else a sheaf filled from the
//! depot overflow list, else a fresh carve); only when BOTH are
//! full does dealloc exchange the FULL `main` sheaf back
//! (`Depot::put_sheaf` into the per-class barn, spilling to the
//! overflow list when the barn is full) and take an empty sheaf
//! back. Lock order magazine -> depot everywhere (the depot lock
//! is only ever taken while holding a magazine lock, never the
//! reverse). Freeing to the current CPU's magazine is always safe:
//! magazines hold raw block pointers, any block can live anywhere.
//!
//! Large layouts (`list_index` == None, i.e. max(size, align) >
//! 2048) with align <= PAGE_SIZE go straight to the buddy frame
//! allocator (pages = ceil(max(size, align) / PAGE_SIZE), same
//! count recomputed on dealloc — never through the depot/Heap).
//! The fallback Heap is retained for exactly two things, neither
//! provably unreachable: (a) align > PAGE_SIZE, which buddy
//! allocation cannot honor (`alloc_pages` ignores its align arg;
//! buddy block alignment is only its order size), and (b) the
//! chunk carve source for slab classes (`Depot::carve_chunk`).
//!
//! Invariants preserved from the previous allocator:
//! - FREE_MAGIC double-free guard (offset 8 of free blocks).
//! - HEAP_USED live-byte accounting.
//! - try_alloc never grows (magazine pop only: no exchange, no
//!   depot, no carve, no buddy).

use core::alloc::{GlobalAlloc, Layout};
use core::ptr::{self, NonNull};
use linked_list_allocator::Heap;
use shared::memory::{
    address::{PhysAddr, PAGE_SIZE},
    allocator::FrameAllocator,
};
use crate::arch::sync::spinlock::SpinLock;

const BLOCK_SIZES: &[usize] = &[16, 32, 64, 128, 256, 512, 1024, 2048];
const NCLASS: usize = BLOCK_SIZES.len();
/// Sheaf capacity per magazine (Ferrite `SHEAF_CAP`).
const MAG_CAP: usize = 32;
/// Full sheaves the per-class barn holds before spilling to the
/// depot overflow free list (Ferrite `BARN_MAX_SHEAVES`).
const BARN_MAX_SHEAVES: usize = 16;

/// Double-free guard word written at block offset 8 while the block
/// is on a free list (the ListNode `next` pointer occupies offset 0;
/// the smallest class is 16 bytes, so both fit). Cleared on
/// allocation; checked on free.
const FREE_MAGIC: u64 = 0x5AFE_F00D_DEAD_BEEF;

struct ListNode {
    next: Option<&'static mut ListNode>,
}

/// One sheaf: up to MAG_CAP free block pointers of a single class.
/// Blocks parked in a sheaf carry FREE_MAGIC at offset 8, exactly
/// like blocks on the depot free lists.
#[derive(Clone, Copy)]
struct Sheaf {
    objs: [u64; MAG_CAP],
    len: u8,
}

impl Sheaf {
    const fn new() -> Self {
        Sheaf {
            objs: [0; MAG_CAP],
            len: 0,
        }
    }

    fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn is_full(&self) -> bool {
        (self.len as usize) >= MAG_CAP
    }

    fn push(&mut self, ptr: *mut u8) {
        debug_assert!(!self.is_full());
        self.objs[self.len as usize] = ptr as u64;
        self.len += 1;
    }

    fn pop(&mut self) -> Option<*mut u8> {
        if self.len == 0 {
            return None;
        }
        self.len -= 1;
        Some(self.objs[self.len as usize] as *mut u8)
    }
}

const EMPTY_SHEAVES: [Sheaf; NCLASS] = [Sheaf::new(); NCLASS];

/// Mark a free block's guard word (parked in a sheaf or free list).
///
/// # Safety
/// `ptr` must point to a free block of >= 16 bytes owned by the
/// allocator (offset 8 in-bounds).
unsafe fn mark_free_magic(ptr: *mut u8) {
    unsafe {
        (ptr.add(8) as *mut u64).write_unaligned(FREE_MAGIC);
    }
}

/// Clear a free block's guard word (ownership passes to the caller).
///
/// # Safety
/// As `mark_free_magic`.
unsafe fn clear_free_magic(ptr: *mut u8) {
    unsafe {
        (ptr.add(8) as *mut u64).write_unaligned(0);
    }
}

/// Global depot: per-class barn of full sheaves + overflow free
/// list, and the fallback heap (carve source; over-aligned large
/// allocations). Sheaves parked in the barn are whole-sheaf
/// exchanges with the per-CPU magazines.
pub struct Depot {
    list_heads: [Option<&'static mut ListNode>; NCLASS],
    barn: [[Sheaf; BARN_MAX_SHEAVES]; NCLASS],
    barn_len: [u8; NCLASS],
    fallback_allocator: Heap,
}

impl Depot {
    const fn new() -> Self {
        const EMPTY: Option<&'static mut ListNode> = None;
        const EMPTY_BARN: [Sheaf; BARN_MAX_SHEAVES] = [Sheaf::new(); BARN_MAX_SHEAVES];
        Depot {
            list_heads: [EMPTY; NCLASS],
            barn: [EMPTY_BARN; NCLASS],
            barn_len: [0; NCLASS],
            fallback_allocator: Heap::empty(),
        }
    }

    unsafe fn init(&mut self, heap_start: *mut u8, heap_size: usize) {
        unsafe {
            self.fallback_allocator.init(heap_start, heap_size);
        }
    }

    fn fallback_alloc(&mut self, layout: Layout) -> *mut u8 {
        match self.fallback_allocator.allocate_first_fit(layout) {
            Ok(ptr) => ptr.as_ptr(),
            Err(_) => ptr::null_mut(),
        }
    }

    fn fallback_dealloc(&mut self, ptr: *mut u8, layout: Layout) {
        unsafe {
            self.fallback_allocator
                .deallocate(NonNull::new(ptr).unwrap(), layout);
        }
    }

    /// Pop one block from the depot list; magic cleared (caller owns).
    fn pop_block(&mut self, index: usize) -> Option<*mut u8> {
        let node = self.list_heads[index].take()?;
        self.list_heads[index] = node.next.take();
        let p = node as *mut ListNode as *mut u8;
        // SAFETY: free-list blocks are >=16B; offset 8 holds
        // FREE_MAGIC while free and is cleared now (caller owns it).
        unsafe {
            (p.add(8) as *mut u64).write_unaligned(0);
        }
        Some(p)
    }

    /// Push one block onto the depot list (node + magic written).
    /// Caller must have verified the block is not already free.
    fn push_block(&mut self, index: usize, ptr: *mut u8) {
        let new_node = ListNode {
            next: self.list_heads[index].take(),
        };
        let new_node_ptr = ptr as *mut ListNode;
        // SAFETY: ptr is a free block of this class (>=16B, offset 8
        // in-bounds); the caller owns it and verified it was live.
        unsafe {
            new_node_ptr.write(new_node);
            (ptr.add(8) as *mut u64).write_unaligned(FREE_MAGIC);
            self.list_heads[index] = Some(&mut *new_node_ptr);
        }
    }

    /// Fill a sheaf from the depot overflow list (optionally seeded
    /// with `first`, e.g. a fresh carve's first block), up to
    /// MAG_CAP blocks. Parked blocks are re-marked FREE_MAGIC
    /// (`pop_block` cleared it; the sheaf is a free home).
    fn sheaf_from_list(&mut self, index: usize, first: Option<*mut u8>) -> Sheaf {
        let mut s = Sheaf::new();
        if let Some(p) = first {
            // SAFETY: first is a fresh carved block of this class
            // (>= 16 B); parking it in a sheaf marks it free.
            unsafe {
                mark_free_magic(p);
            }
            s.push(p);
        }
        while !s.is_full() {
            match self.pop_block(index) {
                Some(p) => {
                    // SAFETY: p is a free block of this class;
                    // re-mark FREE_MAGIC while parked in the sheaf.
                    unsafe {
                        mark_free_magic(p);
                    }
                    s.push(p);
                }
                None => break,
            }
        }
        s
    }

    /// Whole-sheaf exchange, depot -> magazine: take a barn sheaf
    /// if the barn holds one, else fill a sheaf from the overflow
    /// list. None iff the depot holds no block of this class.
    fn take_sheaf(&mut self, index: usize) -> Option<Sheaf> {
        if self.barn_len[index] > 0 {
            self.barn_len[index] -= 1;
            let i = self.barn_len[index] as usize;
            let s = self.barn[index][i];
            self.barn[index][i] = Sheaf::new();
            return Some(s);
        }
        let s = self.sheaf_from_list(index, None);
        if s.is_empty() {
            None
        } else {
            Some(s)
        }
    }

    /// Whole-sheaf exchange, magazine -> depot: park a full sheaf
    /// in the class barn; on barn overflow spill its blocks one by
    /// one onto the depot overflow list (`push_block` rewrites the
    /// node word + FREE_MAGIC, which parked blocks already carry).
    fn put_sheaf(&mut self, index: usize, mut s: Sheaf) {
        if s.is_empty() {
            return;
        }
        if (self.barn_len[index] as usize) < BARN_MAX_SHEAVES {
            let i = self.barn_len[index] as usize;
            self.barn[index][i] = s;
            self.barn_len[index] += 1;
        } else {
            while let Some(p) = s.pop() {
                self.push_block(index, p);
            }
        }
    }

    /// Carve a fresh chunk from the fallback heap into the depot
    /// list; returns the first block (clean, caller owns it).
    fn carve_chunk(&mut self, index: usize) -> Option<*mut u8> {
        let block_size = BLOCK_SIZES[index];
        let alloc_size = if block_size > 4096 { block_size } else { 4096 };
        let alloc_align = alloc_size;
        let chunk_layout = Layout::from_size_align(alloc_size, alloc_align).unwrap();
        let chunk_ptr = self.fallback_alloc(chunk_layout);
        if chunk_ptr.is_null() {
            return None;
        }
        let num_blocks = alloc_size / block_size;
        let mut current_node = None;
        for i in (1..num_blocks).rev() {
            let block_ptr = unsafe { chunk_ptr.add(i * block_size) };
            let new_node = ListNode { next: current_node };
            let new_node_ptr = block_ptr as *mut ListNode;
            unsafe {
                new_node_ptr.write(new_node);
                // SAFETY: carved blocks are block_size (>=16) bytes;
                // offset 8 is in-bounds.
                (block_ptr.add(8) as *mut u64).write_unaligned(FREE_MAGIC);
            }
            current_node = Some(unsafe { &mut *new_node_ptr });
        }
        self.list_heads[index] = current_node;
        Some(chunk_ptr)
    }

    /// One block for `index`: depot list pop, else fresh chunk.
    fn alloc_block(&mut self, index: usize) -> *mut u8 {
        match self.pop_block(index) {
            Some(p) => p,
            None => self.carve_chunk(index).unwrap_or(ptr::null_mut()),
        }
    }
}

/// Per-CPU magazine: two sheaves (`main` + `spare`) per class.
/// Stored as u64 addresses (Send-safe, no references into blocks).
/// Alloc pops `main` or swaps `main <-> spare`; free pushes `main`
/// (swapping first when `main` is full). Depot contact happens
/// only at the whole-sheaf boundaries (both empty / both full).
pub struct Magazine {
    main: [Sheaf; NCLASS],
    spare: [Sheaf; NCLASS],
}

impl Magazine {
    const fn new() -> Self {
        Magazine {
            main: EMPTY_SHEAVES,
            spare: EMPTY_SHEAVES,
        }
    }

    /// O(1) main <-> spare swap for one class (no depot contact).
    /// Via a Copy temp: field borrows cannot be split through the
    /// SpinLockGuard's DerefMut in a single `mem::swap` call.
    fn swap_main_spare(&mut self, index: usize) {
        let saved = self.spare[index];
        self.spare[index] = self.main[index];
        self.main[index] = saved;
    }
}

pub struct PerCpuSlab {
    depot: SpinLock<Depot>,
    mags: [SpinLock<Magazine>; crate::smp::MAX_CPUS],
}

/// Live heap bytes (for leak-vs-fragmentation triage; printed periodically).
static HEAP_USED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

pub fn heap_used() -> u64 {
    HEAP_USED.load(core::sync::atomic::Ordering::Relaxed)
}

fn list_index(layout: &Layout) -> Option<usize> {
    let required_block_size = layout.size().max(layout.align());
    BLOCK_SIZES.iter().position(|&s| s >= required_block_size)
}

/// Page count for a direct buddy allocation. Uses the same
/// `max(size, align)` requirement as class selection, so alloc and
/// dealloc recompute the identical count from the Layout (the
/// GlobalAlloc contract passes the original layout to dealloc).
fn large_pages(layout: &Layout) -> usize {
    layout
        .size()
        .max(layout.align())
        .div_ceil(PAGE_SIZE as usize)
        .max(1)
}

/// Direct buddy allocation for large layouts: FRAME_ALLOCATOR
/// `alloc_pages` by page count (the buddy rounds up to its
/// power-of-two order block internally); physical frames are
/// handed out through their HHDM alias (all RAM is HHDM-mapped,
/// AGENTS 16.5) — note HHDM addresses lie BELOW HEAP_START, so
/// callers must not range-check heap pointers against the heap
/// carve. Page/order alignment covers any
/// `align <= PAGE_SIZE`. Null on OOM (including requests beyond
/// the buddy's MAX_ORDER, which `alloc_pages` rejects).
/// No slab lock is held here: the buddy lock is taken standalone.
fn buddy_alloc(layout: &Layout) -> *mut u8 {
    let pages = large_pages(layout);
    match crate::memory::FRAME_ALLOCATOR
        .lock()
        .alloc_pages(pages, PAGE_SIZE)
    {
        Ok(phys) => (shared::boot::boot_info::HHDM_BASE.0 + phys.as_u64()) as *mut u8,
        Err(_) => ptr::null_mut(),
    }
}

/// Matching buddy free: HHDM virt -> phys, same page count
/// `buddy_alloc` computed from this layout.
fn buddy_dealloc(ptr: *mut u8, layout: &Layout) {
    let pages = large_pages(layout);
    let phys = (ptr as u64).wrapping_sub(shared::boot::boot_info::HHDM_BASE.0);
    crate::memory::FRAME_ALLOCATOR
        .lock()
        .dealloc_pages(PhysAddr(phys), pages);
}

impl PerCpuSlab {
    pub const fn new() -> Self {
        PerCpuSlab {
            depot: SpinLock::new(Depot::new()),
            mags: [
                SpinLock::new(Magazine::new()),
                SpinLock::new(Magazine::new()),
                SpinLock::new(Magazine::new()),
                SpinLock::new(Magazine::new()),
            ],
        }
    }

    /// SAFETY: `heap_start..heap_start+heap_size` must be valid,
    /// unused memory (the kernel heap carve from init_heap).
    pub unsafe fn init(&self, heap_start: *mut u8, heap_size: usize) {
        unsafe {
            self.depot.lock().init(heap_start, heap_size);
        }
    }

    fn my_mag(&self) -> Option<&SpinLock<Magazine>> {
        let cpu = crate::smp::current_cpu_id() as usize;
        if cpu < crate::smp::MAX_CPUS {
            Some(&self.mags[cpu])
        } else {
            None
        }
    }

    /// Non-blocking allocation attempt: local magazine pop ONLY —
    /// never exchanges sheaves with the depot, never takes the
    /// depot lock, never carves/grows, never touches buddy. For
    /// allocation sites that must not sleep under a spinlock
    /// (scheduler dispatch).
    pub fn try_alloc(&self, layout: Layout) -> *mut u8 {
        let index = match list_index(&layout) {
            Some(i) => i,
            None => return ptr::null_mut(),
        };
        let mag = match self.my_mag() {
            Some(m) => m,
            None => return ptr::null_mut(),
        };
        let p = {
            let mut g = match mag.try_lock() {
                Some(g) => g,
                None => return ptr::null_mut(),
            };
            match g.main[index].pop().or_else(|| g.spare[index].pop()) {
                Some(p) => p,
                None => return ptr::null_mut(),
            }
        };
        // SAFETY: magazine blocks carry FREE_MAGIC while free.
        unsafe {
            clear_free_magic(p);
        }
        HEAP_USED.fetch_add(layout.size() as u64, core::sync::atomic::Ordering::Relaxed);
        p
    }
}

unsafe impl GlobalAlloc for PerCpuSlab {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // Big-alloc tracer: multi-MB heap users (exec file images, etc.).
        if layout.size() >= 1024 * 1024 {
            crate::dprintln!("[heap-big] alloc {:#x} bytes", layout.size());
        }
        let ptr = match list_index(&layout) {
            Some(index) => {
                // Fast path: local magazine (main, else spare swap).
                if let Some(mag) = self.my_mag() {
                    let mut g = mag.lock();
                    if let Some(p) = g.main[index].pop() {
                        // SAFETY: magazine blocks carry FREE_MAGIC
                        // while free; cleared now (caller owns it).
                        unsafe {
                            clear_free_magic(p);
                        }
                        HEAP_USED.fetch_add(
                            layout.size() as u64,
                            core::sync::atomic::Ordering::Relaxed,
                        );
                        return p;
                    }
                    if !g.spare[index].is_empty() {
                        g.swap_main_spare(index);
                        let p = match g.main[index].pop() {
                            Some(p) => p,
                            None => return ptr::null_mut(),
                        };
                        // SAFETY: as above (spare was non-empty).
                        unsafe {
                            clear_free_magic(p);
                        }
                        HEAP_USED.fetch_add(
                            layout.size() as u64,
                            core::sync::atomic::Ordering::Relaxed,
                        );
                        return p;
                    }
                    // Both sheaves empty: whole-sheaf exchange with
                    // the depot (magazine -> depot lock order):
                    // barn sheaf, else overflow-list sheaf, else a
                    // fresh carve filling the sheaf.
                    let sheaf = {
                        let mut d = self.depot.lock();
                        match d.take_sheaf(index) {
                            Some(s) => s,
                            None => match d.carve_chunk(index) {
                                Some(first) => d.sheaf_from_list(index, Some(first)),
                                None => Sheaf::new(),
                            },
                        }
                    };
                    if sheaf.is_empty() {
                        return ptr::null_mut();
                    }
                    g.main[index] = sheaf;
                    let p = match g.main[index].pop() {
                        Some(p) => p,
                        None => return ptr::null_mut(),
                    };
                    // SAFETY: as above (sheaf parked blocks are free).
                    unsafe {
                        clear_free_magic(p);
                    }
                    HEAP_USED.fetch_add(
                        layout.size() as u64,
                        core::sync::atomic::Ordering::Relaxed,
                    );
                    return p;
                }
                // No magazine (CPU index out of range, pre-GS):
                // depot direct path.
                let mut d = self.depot.lock();
                d.alloc_block(index)
            }
            // Large layout: direct buddy allocation. The fallback
            // Heap is kept ONLY for align > PAGE_SIZE (buddy cannot
            // honor it: `alloc_pages` ignores align, block alignment
            // is merely its order size); it also remains the carve
            // source for the slab classes above.
            None => {
                if layout.align() <= PAGE_SIZE as usize {
                    buddy_alloc(&layout)
                } else {
                    self.depot.lock().fallback_alloc(layout)
                }
            }
        };
        if !ptr.is_null() {
            HEAP_USED.fetch_add(layout.size() as u64, core::sync::atomic::Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        HEAP_USED.fetch_sub(layout.size() as u64, core::sync::atomic::Ordering::Relaxed);
        match list_index(&layout) {
            Some(index) => {
                debug_assert!(core::mem::size_of::<ListNode>() <= BLOCK_SIZES[index]);
                debug_assert!(core::mem::align_of::<ListNode>() <= BLOCK_SIZES[index]);
                // Double-free guard: a block already free still
                // carries FREE_MAGIC at offset 8.
                // SAFETY: blocks are >=16B and offset 8 is in-bounds
                // for every class; read_unaligned tolerates alignment.
                let magic = unsafe { (ptr.add(8) as *const u64).read_unaligned() };
                if magic == FREE_MAGIC {
                    // TEMP-DIAG: return-address chain to the freeing caller.
                    let rsp: u64;
                    unsafe {
                        core::arch::asm!("mov {}, rsp", out(reg) rsp, options(nomem, nostack));
                    }
                    for i in 0..12u64 {
                        let w = unsafe { ((rsp + i * 8) as *const u64).read_volatile() };
                        crate::dprintln!("  [dblfree stk+{:#x}] = {:#x}", i * 8, w);
                    }
                    panic!("SLAB DOUBLE FREE ptr={:#x} class={}", ptr as usize, BLOCK_SIZES[index]);
                }
                let mut pushed = false;
                if let Some(mag) = self.my_mag() {
                    let mut g = mag.lock();
                    if !g.main[index].is_full() {
                        // SAFETY: ptr is a live block of this class
                        // (>= 16 B); mark it free as it parks.
                        unsafe {
                            mark_free_magic(ptr);
                        }
                        g.main[index].push(ptr);
                        pushed = true;
                    } else if !g.spare[index].is_full() {
                        // Swap so the space is in `main`, then push.
                        g.swap_main_spare(index);
                        // SAFETY: as above.
                        unsafe {
                            mark_free_magic(ptr);
                        }
                        g.main[index].push(ptr);
                        pushed = true;
                    } else {
                        // Both sheaves full: whole-sheaf exchange.
                        // Take the FULL main sheaf out (an empty
                        // sheaf goes back — barn sheaves are full by
                        // construction, so there is no partial sheaf
                        // worth taking; `spare` stays full for the
                        // next allocs), park it in the depot barn
                        // (magazine -> depot lock order), then push
                        // the freed block into the fresh main.
                        let full =
                            core::mem::replace(&mut g.main[index], Sheaf::new());
                        {
                            let mut d = self.depot.lock();
                            d.put_sheaf(index, full);
                        }
                        // SAFETY: as above.
                        unsafe {
                            mark_free_magic(ptr);
                        }
                        g.main[index].push(ptr);
                        pushed = true;
                    }
                }
                if !pushed {
                    self.depot.lock().push_block(index, ptr);
                }
            }
            // Large layout: mirror of alloc's routing, recomputed
            // from the same layout (buddy iff align <= PAGE_SIZE,
            // else the fallback Heap arm alloc came from).
            None => {
                if layout.align() <= PAGE_SIZE as usize {
                    buddy_dealloc(ptr, &layout);
                } else {
                    self.depot.lock().fallback_dealloc(ptr, layout);
                }
            }
        }
    }
}
