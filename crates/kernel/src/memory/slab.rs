//! Kernel heap allocator: Bonwick-style two-magazine ("sheaf")
//! per-CPU slab over a global depot (Ferrite mm/heap.rs shape).
//!
//! The previous design serialized every allocation system-wide on
//! one IRQ-masking SpinLock (depot free lists + fallback Heap).
//! Now the fast path is the owning CPU's magazine: lock-free of
//! depot contention, taken under a per-CPU SpinLock (IRQs masked
//! for the magazine critical section, nanoseconds). Magazines
//! refill/drain in batches of MAG_BATCH blocks against the depot;
//! large allocations and chunk carving stay on the depot path.
//! Freeing to the current CPU's magazine is always safe: magazines
//! hold raw block pointers, any block can live in any magazine.
//!
//! Invariants preserved from the previous allocator:
//! - FREE_MAGIC double-free guard (offset 8 of free blocks).
//! - HEAP_USED live-byte accounting.
//! - try_alloc never grows (magazine/depot pops only).

use core::alloc::{GlobalAlloc, Layout};
use core::ptr::{self, NonNull};
use linked_list_allocator::Heap;
use crate::arch::sync::spinlock::SpinLock;

const BLOCK_SIZES: &[usize] = &[16, 32, 64, 128, 256, 512, 1024, 2048];
const NCLASS: usize = BLOCK_SIZES.len();
const MAG_CAP: usize = 32;
const MAG_BATCH: usize = 16;

/// Double-free guard word written at block offset 8 while the block
/// is on a free list (the ListNode `next` pointer occupies offset 0;
/// the smallest class is 16 bytes, so both fit). Cleared on
/// allocation; checked on free.
const FREE_MAGIC: u64 = 0x5AFE_F00D_DEAD_BEEF;

struct ListNode {
    next: Option<&'static mut ListNode>,
}

/// Global depot: per-class free lists + fallback heap for large
/// allocations and fresh chunk carving.
pub struct Depot {
    list_heads: [Option<&'static mut ListNode>; NCLASS],
    fallback_allocator: Heap,
}

impl Depot {
    const fn new() -> Self {
        const EMPTY: Option<&'static mut ListNode> = None;
        Depot {
            list_heads: [EMPTY; NCLASS],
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

/// Per-CPU magazine: bounded stacks of free block pointers per class.
/// Stored as u64 addresses (Send-safe, no references into blocks).
pub struct Magazine {
    stacks: [[u64; MAG_CAP]; NCLASS],
    counts: [u8; NCLASS],
}

impl Magazine {
    const fn new() -> Self {
        Magazine {
            stacks: [[0; MAG_CAP]; NCLASS],
            counts: [0; NCLASS],
        }
    }

    fn push(&mut self, index: usize, ptr: *mut u8) {
        debug_assert!((self.counts[index] as usize) < MAG_CAP);
        self.stacks[index][self.counts[index] as usize] = ptr as u64;
        self.counts[index] += 1;
    }

    fn pop(&mut self, index: usize) -> Option<*mut u8> {
        if self.counts[index] == 0 {
            return None;
        }
        self.counts[index] -= 1;
        Some(self.stacks[index][self.counts[index] as usize] as *mut u8)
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

    /// Non-blocking allocation attempt: local magazine pop, else one
    /// depot pop — NEVER carves/grows. For allocation sites that must
    /// not sleep under a spinlock (scheduler dispatch).
    pub fn try_alloc(&self, layout: Layout) -> *mut u8 {
        let index = match list_index(&layout) {
            Some(i) => i,
            None => return ptr::null_mut(),
        };
        let from_mag = self.my_mag().and_then(|m| {
            let mut g = m.try_lock()?;
            let p = g.pop(index)?;
            // SAFETY: magazine blocks carry FREE_MAGIC while free.
            unsafe {
                (p.add(8) as *mut u64).write_unaligned(0);
            }
            Some(p)
        });
        let p = match from_mag {
            Some(p) => p,
            None => match self.depot.try_lock() {
                Some(mut d) => d.pop_block(index).unwrap_or(ptr::null_mut()),
                None => ptr::null_mut(),
            },
        };
        if !p.is_null() {
            HEAP_USED.fetch_add(layout.size() as u64, core::sync::atomic::Ordering::Relaxed);
        }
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
                // Fast path: local magazine.
                if let Some(mag) = self.my_mag() {
                    let mut g = mag.lock();
                    if let Some(p) = g.pop(index) {
                        // SAFETY: magazine blocks carry FREE_MAGIC
                        // while free; cleared now (caller owns it).
                        unsafe {
                            (p.add(8) as *mut u64).write_unaligned(0);
                        }
                        HEAP_USED.fetch_add(
                            layout.size() as u64,
                            core::sync::atomic::Ordering::Relaxed,
                        );
                        return p;
                    }
                    // Refill: batch-move blocks depot -> magazine.
                    let mut batch: [*mut u8; MAG_BATCH] = [ptr::null_mut(); MAG_BATCH];
                    let mut n = 0usize;
                    {
                        let mut d = self.depot.lock();
                        while n < MAG_BATCH {
                            match d.pop_block(index) {
                                Some(p) => {
                                    batch[n] = p;
                                    n += 1;
                                }
                                None => match d.carve_chunk(index) {
                                    Some(first) => {
                                        batch[n] = first;
                                        n += 1;
                                    }
                                    None => break,
                                },
                            }
                        }
                    }
                    // SAFETY (magic): depot pop_block cleared the
                    // magic; re-mark as FREE while parked in the
                    // magazine so double-free stays detectable.
                    for i in 0..n {
                        let p = batch[i];
                        unsafe {
                            (p.add(8) as *mut u64).write_unaligned(FREE_MAGIC);
                        }
                        g.push(index, p);
                    }
                    match g.pop(index) {
                        Some(p) => {
                            unsafe {
                                (p.add(8) as *mut u64).write_unaligned(0);
                            }
                            HEAP_USED.fetch_add(
                                layout.size() as u64,
                                core::sync::atomic::Ordering::Relaxed,
                            );
                            return p;
                        }
                        None => return ptr::null_mut(),
                    }
                }
                // No magazine (CPU index out of range, pre-GS):
                // depot direct path.
                let mut d = self.depot.lock();
                d.alloc_block(index)
            }
            None => self.depot.lock().fallback_alloc(layout),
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
                    if (g.counts[index] as usize) >= MAG_CAP {
                        // Drain half the magazine back to the depot.
                        let mut d = self.depot.lock();
                        for _ in 0..MAG_BATCH {
                            match g.pop(index) {
                                Some(p) => d.push_block(index, p),
                                None => break,
                            }
                        }
                        drop(d);
                    }
                    unsafe {
                        (ptr.add(8) as *mut u64).write_unaligned(FREE_MAGIC);
                    }
                    g.push(index, ptr);
                    pushed = true;
                }
                if !pushed {
                    self.depot.lock().push_block(index, ptr);
                }
            }
            None => self.depot.lock().fallback_dealloc(ptr, layout),
        }
    }
}
