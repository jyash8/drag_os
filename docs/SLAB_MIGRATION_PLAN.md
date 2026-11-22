# DragOS Kernel Allocator Migration Plan: BootInfo → SLAB/SLUB

**Date:** 2026-10-18  
**Status:** Draft  
**Motivation:** OOM under sustained load (foot rendering 700+ frames, vulkansmoke) — frames allocated by file demand paging are retained forever in `dsocache` (no eviction) and the bump-style `BootInfoFrameAllocator` never reclaims them. A slab/slub allocator with per-CPU caches, object caching, and partial-page reclamation would fix both the leak and fragmentation.

---

## 1. Current State

### 1.1 Base Physical Page Allocator: `BootInfoFrameAllocator`
**File:** `crates/kernel/src/memory/frame.rs`

- Bump allocator over the boot memory map (`next_region` / `next_frame_offset`)
- Free list: `free[(addr, count)]` with `MAX_FREE_RUNS` entries
- `alloc_pages`: scan free list, then bump into next usable region
- `dealloc_pages`: push to free list (with coalescing fix applied in current tree)
- **Defects:**
  - No object caching — every `alloc_pages(1, ...)` returns a fresh page even for identical-size recurring allocations
  - No per-CPU caches — all allocation goes through the global `FRAME_ALLOCATOR` spinlock → contention under SMP
  - No reclaim/eviction — once pages leave the bump region they can only be reused if explicitly `dealloc_page`d
  - `MAX_FREE_RUNS` cap means the free list can saturate and silently leak (historical OOM cause)

### 1.2 Frame Allocator Trait
**File:** `crates/shared/src/memory/allocator.rs`

```rust
pub trait FrameAllocator {
    fn alloc_pages(&mut self, pages: usize, alignment: u64) -> Result<PhysAddr, AllocError>;
    fn dealloc_pages(&mut self, addr: PhysAddr, pages: usize);
}
```

Single global instance:
```rust
pub static FRAME_ALLOCATOR: SpinLock<BootInfoFrameAllocator> =
    SpinLock::named("FRAME_ALLOCATOR", BootInfoFrameAllocator::new());
```
**File:** `crates/kernel/src/memory/mod.rs`

### 1.3 Consumers of `FRAME_ALLOCATOR`
| Consumer | File | Usage |
|----------|------|-------|
| File demand paging | `crates/kernel/src/memory/filemmap.rs` | `alloc_pages(1, PAGE_SIZE)` per faulted page |
| Page table tree | `crates/kernel/src/memory/space.rs` | Allocate PML4/PDPT/PD/PT pages |
| COW | `crates/kernel/src/memory/space.rs` | `get_or_init_zero_frame` |
| DMA | `crates/kernel/src/memory/dma.rs` | Contiguous DMA buffers |
| MMIO | `crates/kernel/src/memory/mmio.rs` | MMIO page frames |
| Heap init | `crates/kernel/src/memory/heap.rs` | Backing pages for kernel heap |
| VirtIO-GPU | `crates/kernel/src/drivers/virtio/gpu.rs` | Scanout/resource backing pages |
| DSO cache retain | `crates/kernel/src/memory/dsocache.rs` | Allocates but never returns (no eviction) |

### 1.4 Existing Slab Allocator (object level, not page level)
**File:** `crates/kernel/src/memory/slab.rs`

- `BLOCK_SIZES = [16, 32, 64, 128, 256, 512, 1024, 2048]`
- Per-size free lists (`list_heads`)
- Allocations > 2048 fall to `fallback_alloc` → `LinkedListAllocator` bump allocator on the kernel heap
- `HEAP_START = 0xFFFF_9000_0000_0000` (256 MiB)
- **This is a small-object slab, not a page allocator.** It sits *on top of* the heap, not in place of the page allocator.

### 1.5 Known OOM Path (confirmed by testing)
1. `vulkansmoke` + `foot` run → 700+ frames rendered
2. Each foot frame faults in texture pages via `filemmap::file_demand_paging_fault`
3. Each page: `FRAME_ALLOCATOR.lock().alloc_pages(1, ...)` → bump-allocates a fresh page
4. Page is inserted into `DSO_CACHE` (never evicted, refs held for kernel lifetime)
5. When foot exits, pages are unmapped but `dsocache::release` returns frames only if refs hit 0 — **nothing calls `dealloc_pages` on normal unmap**
6. After ~256-4096 unique pages, bump allocator exhausts usable RAM → `OutOfMemory` panic
7. CPU 0 holds `FRAME_ALLOCATOR` in `dealloc_pages`, CPU 1 starves → spin deadlock

---

## 2. Design Decision: SLAB vs SLUB

| Criterion | SLAB | SLUB |
|-----------|------|------|
| Per-CPU caches | Yes (explicit `kmem_cache_cpu`) | Yes (implicit via `page->slab_cache`) |
| Object caching | Cache per object type + size | Same |
| Page allocation | Allocates full pages, carves objects | Same |
| Metadata overhead | `struct slab` per slab + per-object in slab | Minimal (in-page `struct page`) |
| Complexity | Higher (slab lists: partial/full/free) | Lower (just per-cpu + partial/full lists) |
| Fragmentation control | Good (per-cache) | Good |
| Lock contention | Per-cache spinlocks | Per-node spinlocks + per-CPU |
| DragOS fit | More code, more control | Simpler, less code |

### Recommendation: SLUB-like page allocator

DragOS is a small monolithic kernel (~9286 KiB image). SLUB's simpler metadata and per-CPU page caches fit better. We do **not** need full `struct slab` management.

**Scope of migration:** Replace `BootInfoFrameAllocator` as the *page allocator* backing `FRAME_ALLOCATOR`. The existing small-object slab (`slab.rs`) remains for sub-page allocations — it can be layered on top later.

---

## 3. Migration Phases

### Phase 0: Baseline & Instrumentation (prerequisite)

**Goal:** Measure current memory behavior before changing anything.

1. Add `FRAME_ALLOCATOR` stats: `alloc_count`, `alloc_failures`, `free_count`, `free_list_len`, `bytes_allocated`, `bytes_free`
2. Add a `/proc/meminfo`-style readout (or serial debug command) showing total/used/free frames
3. Instrument `dsocache::retain`/`release` to log cache size and refcount transitions
4. Run `foot` + `vulkansmoke` test; capture the frame-exhaustion curve
5. **Exit criteria:** Reproduce OOM deterministically; have baseline numbers for alloc/free rates

**Files:**
- `crates/kernel/src/memory/frame.rs` — add stats fields
- `crates/kernel/src/memory/dsocache.rs` — add size/refcount logging (temporary)

**Estimate:** 1 day

---

### Phase 1: SLUB Page Allocator (core)

**Goal:** Replace `BootInfoFrameAllocator` with a SLUB-style page allocator that supports per-CPU caches and partial-page reclamation.

#### 3.1 Data structures

**File:** `crates/kernel/src/memory/slub.rs` (new)

```rust
// Per-CPU cache of free pages (page-sized objects initially)
pub struct CpuPageCache {
    pages: [PhysAddr; PER_CPU_PAGE_CACHE_SIZE],  // e.g. 64
    count: usize,
}

// Per-node page metadata (like Linux struct page, but minimal)
pub struct Page {
    flags: PageFlags,   // allocated, free, slab, etc.
    refcount: AtomicU32, // for page-level sharing
    lru: ListNode,      // for reclaim scanning
}

// Global SLUB state
pub struct SlubAllocator {
    cpu_caches: [CpuPageCache; MAX_CPUS],
    partial: SpinLock<ListHead>,   // pages with some free objects
    full: SpinLock<ListHead>,      // fully allocated pages
    free: SpinLock<ListHead>,      // completely free pages
    total_pages: usize,
    free_pages: AtomicUsize,
}
```

#### 3.2 Allocation path

```
alloc_pages(n, align):
  1. If n == 1 and align <= PAGE_SIZE:
       a. Try per-CPU cache (lock-free / per-cpu spinlock)
       b. Else try partial list
       c. Else try free list
       d. Else allocate from boot map (bump) as fallback
  2. If n > 1 or alignment > PAGE_SIZE:
       a. Allocate contiguous pages from boot map or coalesce free pages
```

**Key difference from BootInfo:** freed pages go to per-CPU cache / partial list and are immediately reusable — no bump-pointer exhaustion.

#### 3.3 Deallocation path

```
dealloc_pages(addr, n):
  1. Return pages to appropriate free list (per-cpu cache if n==1)
  2. Coalesce adjacent free pages into larger runs
  3. Wake any reclaim waiters
```

#### 3.4 Trait implementation

Implement `FrameAllocator` for `SlubAllocator`:
- `alloc_pages` → SLUB alloc
- `dealloc_pages` → SLUB free

Swap `FRAME_ALLOCATOR` static from `BootInfoFrameAllocator` to `SlubAllocator`.

**Files:**
- `crates/kernel/src/memory/slub.rs` — new
- `crates/kernel/src/memory/mod.rs` — swap static type
- `crates/shared/src/memory/allocator.rs` — trait already fine, no change needed

**Estimate:** 3-4 days

---

### Phase 2: DSO Cache Eviction (required to prevent OOM)

**Goal:** Make `dsocache` actually return frames to the allocator when memory pressure is high.

The root cause of the observed OOM is `dsocache` never evicting. Even with SLUB, if frames are never freed, we exhaust memory.

1. Add an LRU / aging list to `DSO_CACHE`
2. When `FRAME_ALLOCATOR.free_pages < threshold`, scan LRU and evict cold entries:
   - `dsocache::release(inode, offset)` → returns frame → `FRAME_ALLOCATOR.dealloc_pages(frame, 1)`
3. Only evict pages with `refs == 0`
4. Track eviction stats for observability

**Files:**
- `crates/kernel/src/memory/dsocache.rs` — add LRU + eviction
- `crates/kernel/src/memory/filemmap.rs` — ensure unmap path calls `dsocache::release` + `dealloc_pages`

**Estimate:** 2 days

---

### Phase 3: Page Table / COW Integration

**Goal:** Ensure `space.rs` COW and page table allocation/deallocation use the new allocator correctly.

1. Audit `space.rs` `free_leaf` — ensure it calls `dealloc_pages` for freed page table pages
2. Audit `get_or_init_zero_frame` — ensure zero page is allocated once, not per-fault
3. COW frame accounting: when COW count drops to 0, dealloc the frame
4. Verify `write_cr3` context switches don't leak page tables

**Files:**
- `crates/kernel/src/memory/space.rs`

**Estimate:** 1-2 days

---

### Phase 4: Kernel Heap + Slab Layering

**Goal:** The existing small-object slab (`slab.rs`) uses `LinkedListAllocator` fallback on the heap. Consider layering it on SLUB pages.

This is optional — the heap-backed slab works today. Defer to post-migration.

**Files:** `crates/kernel/src/memory/slab.rs`, `crates/kernel/src/memory/heap.rs`

**Estimate:** Deferred

---

### Phase 5: VirtIO-GPU / Driver Integration

**Goal:** Ensure GPU resource pages are allocated/freed through SLUB.

1. Audit `virtio/gpu.rs` `detach_backing_and_unref` — frames freed here go back to allocator (already does via `FRAME_ALLOCATOR` in `gem_close`)
2. Scanout buffer allocation — page-backed, should use SLUB
3. Verify no double-free between GPU resource tracking and frame allocator

**Files:**
- `crates/kernel/src/drivers/virtio/gpu.rs`
- `crates/kernel/src/drivers/drm/virtgpu.rs` (resource tracking)

**Estimate:** 1 day

---

### Phase 6: Testing & Validation

**Goal:** Prove the OOM is fixed and no regressions.

| Test | Pass criteria |
|------|---------------|
| `foot` × 700 frames | No OOM, stable frame count |
| `vulkansmoke` | `vkCreateInstance -> 0`, exit 0 |
| `foot` + `vulkansmoke` concurrent | No OOM, no deadlock |
| `cargo run -p tools -- test` | All existing tests pass |
| Memory stats | `free_pages` stabilizes, doesn't monotonically decline |

**Files:** `scratch/run_exp.py`, test serial logs

**Estimate:** 2 days

---

## 4. API Contract (unchanged)

The `FrameAllocator` trait in `crates/shared/src/memory/allocator.rs` remains the boundary. All callers use `FRAME_ALLOCATOR.lock()` — swapping the underlying type behind the `SpinLock` is transparent to callers.

**Rule:** No caller may hold `FRAME_ALLOCATOR` across a scheduling boundary (per AGENTS.md invariant 2). SLUB's per-CPU caches reduce lock hold time, making this easier to satisfy.

---

## 5. Risk Assessment

| Risk | Likelihood | Impact | Mitigation |
|------|------------|--------|------------|
| Per-CPU cache corruption on CPU hotplug | Low | High | Disable hotplug; caches are static `[MAX_CPUS]` |
| SLUB page metadata memory overhead | Low | Low | `Page` struct is small (16-32 bytes); one per physical page |
| Contiguous allocation (>1 page) slower | Medium | Medium | Keep boot-map bump fallback for `n > 1` |
| Deadlock: FRAME_ALLOCATOR held across yield | Low | Critical | Same as today; SLUB reduces hold time |
| DSO cache eviction frees in-use page | Low | High | Only evict `refs == 0` entries; refcount checked under lock |

---

## 6. Files to Modify / Create

| File | Action |
|------|--------|
| `crates/kernel/src/memory/slub.rs` | **Create** — SLUB page allocator |
| `crates/kernel/src/memory/mod.rs` | Swap `FRAME_ALLOCATOR` static type |
| `crates/kernel/src/memory/frame.rs` | Keep `BootInfoFrameAllocator` as boot-time fallback |
| `crates/kernel/src/memory/dsocache.rs` | Add LRU + eviction + dealloc-on-release |
| `crates/kernel/src/memory/filemmap.rs` | Ensure unmap path releases + deallocs frames |
| `crates/kernel/src/memory/space.rs` | Audit free_leaf / COW deallocation |
| `crates/kernel/src/memory/heap.rs` | No change (optional slab layering later) |
| `crates/kernel/src/drivers/virtio/gpu.rs` | Audit page free paths |
| `crates/shared/src/memory/allocator.rs` | No change (trait sufficient) |
| `SLAB_MIGRATION_PLAN.md` | This document |

---

## 7. Estimated Total Effort

~10-12 developer days, phased as above. Phase 0 (instrumentation) should be done first to validate the OOM hypothesis before writing SLUB code.

---

## 8. Immediate Next Step (not part of migration)

The OOM observed in testing is caused by `dsocache` never evicting frames. Before or alongside the SLUB migration, add a **DSO cache eviction path** so `dsocache::release` actually returns frames to `FRAME_ALLOCATOR`. This alone may resolve the OOM without changing the page allocator at all.
