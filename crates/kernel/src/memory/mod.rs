use crate::{arch::sync::spinlock::SpinLock, memory::frame::BootInfoFrameAllocator};

pub mod dma;
pub mod frame;
pub mod heap;
pub mod dsocache;
pub mod mmio;
pub mod space;
pub mod vma;
pub mod filemmap;
pub mod vmalloc;
pub mod uaccess;

/// Tier-1 (irqsave, non-preemptible) buddy lock. Converted from
/// RawSpinLock after the ffh_v38/1cpu_2 guard-leak class: a
/// preemptible holder preempted mid-section (e.g. inside clone's
/// stack allocation) could starve indefinitely behind fresh
/// higher-priority work while every other CPU spun on it, and
/// guards abandoned across exec-morph/exit stack switches leaked
/// forever (dealloc phase=5 with lock still held). Non-preemptible
/// sections are short and fault-free by audit (HHDM meta touches
/// only, no allocation, no parking); a fault inside one now
/// reentry-panics loudly instead of leaking silently.
pub static FRAME_ALLOCATOR: crate::arch::sync::spinlock::RawSpinLock<BootInfoFrameAllocator> =
    crate::arch::sync::spinlock::RawSpinLock::named("FRAME_ALLOCATOR", BootInfoFrameAllocator::new());

/// A `FrameAllocator` that acquires the global `FRAME_ALLOCATOR` lock **per call**.
///
/// `load_elf` and its helpers take `&mut impl FrameAllocator` and call
/// `alloc_pages`/`dealloc_pages` thousands of times while building a mapping.
/// Holding the guard across the whole `load_elf` call (`&mut *FRAME_ALLOCATOR.lock()`)
/// leaves the global spinlock contended for the entire multi-page load: on SMP,
/// another core that needs any frame in a syscall (e.g. `mem.rs`) spins past its
/// budget and the kernel panics with `SPIN DEADLOCK (FRAME_ALLOCATOR)`. This
/// wrapper bounds each hold to a single allocation.
///
/// Correctness note: the enclosing load must not already hold `FRAME_ALLOCATOR`
/// when it calls through this wrapper (the spinlock is non-reentrant).
///
/// PCP intercept: single-page alloc/free are routed to the per-CPU
/// page cache BEFORE taking `FRAME_ALLOCATOR` (lock order
/// PCP → FRAME_ALLOCATOR; frame.rs `pcp_alloc_one`/`pcp_free_one`),
/// because the buddy trait impls run with FRAME_ALLOCATOR held and
/// must never lock a PCP. Order-9 block alloc/free
/// (`frame::PCP_HUGE_PAGES`) route to the huge list on the same
/// per-CPU PCP (`pcp_alloc_huge`/`pcp_free_huge`, alloc only when
/// the requested alignment is satisfiable by a 2 MiB block). The
/// wrapper must likewise not be called with a PCP held (no caller
/// holds one across calls). Everything else takes
/// FRAME_ALLOCATOR per call as before.
pub struct LockedFrameAllocator;

impl shared::memory::allocator::FrameAllocator for LockedFrameAllocator {
    fn alloc_pages(&mut self, pages: usize, alignment: u64) -> Result<shared::memory::address::PhysAddr, shared::memory::error::AllocError> {
        if pages == 1 {
            return frame::pcp_alloc_one();
        }
        if pages == frame::PCP_HUGE_PAGES && alignment <= frame::PCP_HUGE_BYTES {
            return frame::pcp_alloc_huge();
        }
        FRAME_ALLOCATOR.lock().alloc_pages(pages, alignment)
    }
    fn dealloc_pages(&mut self, addr: shared::memory::address::PhysAddr, pages: usize) {
        if pages == 1 {
            frame::pcp_free_one(addr);
            return;
        }
        if pages == frame::PCP_HUGE_PAGES {
            frame::pcp_free_huge(addr);
            return;
        }
        FRAME_ALLOCATOR.lock().dealloc_pages(addr, pages);
    }
}
pub mod slab;
