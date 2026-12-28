use crate::memory::frame::BootInfoFrameAllocator;

pub mod dma;
pub mod frame;
pub mod dsocache;
pub mod mmio;
pub mod space;
pub mod swap;
pub mod vma;
pub mod filemmap;
pub mod oom;
pub mod vmalloc;
pub mod uaccess;

/// Buddy lock: RawSpinLock (preemptible holder) + FrameNoPreempt
/// sections. A tier-1 (irqsave) conversion was TRIED and REVERTED
/// (51ae21b): demand paging re-enters the buddy allocator on the same
/// CPU from inside a FRAME section (PF during install), so irqsave
/// (cli) semantics self-deadlock; do not retry without proving every
/// section fault-free. The ffh_v38 guard-leak class is instead
/// covered by FrameNoPreempt around alloc/dealloc (a tick cannot
/// deschedule a holder mid-section) and by the RAWSPIN same-tid
/// reentry detector naming both sites. Sections must stay short and
/// allocation-free on their own behalf (HHDM meta touches only).
/// Wrapper that makes every `FRAME_ALLOCATOR` hold non-preemptible for the
/// whole lifetime of its guard, including the acquire and release edges.
///
/// A raw `RawSpinLock` restores IF on acquire and leaves the holder
/// preemptible; a tick can then deschedule the holder while it still owns
/// the lock, and a page-fault handler on the same CPU spins on it forever
/// with IF=0 (`RAW SPIN DEADLOCK`, holder_cpu == my_cpu). Scattering
/// `FrameNoPreempt` after each `.lock()` left the acquire/epilogue window
/// open (and reversed drop order un-pins before unlock). Pinning before the
/// CAS and dropping the lock guard before un-pinning closes the class.
///
/// Field order matters: `guard` is declared first so it is dropped (and the
/// lock released) before `_np` decrements `no_preempt`.
pub struct FrameAllocLock {
    // IRQ-masked SpinLock (plus FrameNoPreempt) because FRAME_ALLOCATOR is
    // taken from both process context (IF=1, e.g. slab/GlobalAlloc) and
    // IRQ/page-fault handlers (IF=0, e.g. cow_write_fault). As a RawSpinLock
    // it left IF=1 during the hold, causing lockdep IRQ inversions and
    // same-CPU reentry deadlocks (LOCKDEP-IRQ-AUDIT.md).
    inner: crate::sync::spinlock::SpinLock<BootInfoFrameAllocator>,
}

pub struct FrameAllocGuard<'a> {
    guard: crate::sync::spinlock::SpinLockGuard<'a, BootInfoFrameAllocator>,
    _np: crate::memory::frame::FrameNoPreempt,
}

impl core::ops::Deref for FrameAllocGuard<'_> {
    type Target = BootInfoFrameAllocator;
    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

impl core::ops::DerefMut for FrameAllocGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.guard
    }
}

impl FrameAllocLock {
    pub const fn named(name: &'static str, data: BootInfoFrameAllocator) -> Self {
        Self {
            inner: crate::sync::spinlock::SpinLock::named(name, data),
        }
    }

    #[track_caller]
    pub fn lock(&self) -> FrameAllocGuard<'_> {
        let np = crate::memory::frame::FrameNoPreempt::new();
        let guard = self.inner.lock();
        FrameAllocGuard { guard, _np: np }
    }

    #[track_caller]
    pub fn try_lock(&self) -> Option<FrameAllocGuard<'_>> {
        let np = crate::memory::frame::FrameNoPreempt::new();
        self.inner.try_lock().map(|guard| FrameAllocGuard { guard, _np: np })
    }

    pub fn is_locked(&self) -> bool {
        self.inner.is_locked()
    }

    pub fn is_locked_by_current_cpu(&self) -> bool {
        self.inner.is_locked_by_current_cpu()
    }

    pub fn holder_tid(&self) -> u64 {
        self.inner.holder_tid()
    }

    pub fn holder_cpu(&self) -> u8 {
        self.inner.holder_cpu()
    }

    pub fn holder_rsp(&self) -> u64 {
        self.inner.holder_rip()
    }

    pub fn holder_line(&self) -> u32 {
        self.inner.holder_line()
    }

    /// SAFETY: panic-only; the caller must know the allocator state is lost.
    pub unsafe fn force_unlock(&self) {
        unsafe { self.inner.force_unlock() }
    }
}

pub static FRAME_ALLOCATOR: FrameAllocLock =
    FrameAllocLock::named("FRAME_ALLOCATOR", BootInfoFrameAllocator::new());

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
