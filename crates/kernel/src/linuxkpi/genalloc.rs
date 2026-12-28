//! Kernel-side definitions for `include/linux/genalloc.h`: the generic
//! memory pool (`gen_pool`) vboxvideo uses for its HGSMI guest heap.
//!
//! # Model
//!
//! A pool is a set of added virtual regions plus a free-chunk list, all
//! under one leaf `SpinLock`. `gen_pool_alloc` is first-fit, taking from
//! the **end** of the first fitting free chunk (the Linux genalloc
//! split direction), with sizes rounded up to `2^min_alloc_order`
//! bytes. `gen_pool_free` re-inserts the range and coalesces adjacent
//! free chunks. Physical addresses are tracked per region, so
//! `gen_pool_virt_to_phys` (and `gen_pool_dma_alloc`'s `*dma` out
//! parameter) return the offset the host-side HGSMI protocol expects.
//!
//! # Contracts pinned here
//!
//! - `gen_pool_create` returns NULL for `min_alloc_order` outside
//!   `0..=31` (the shift must stay defined for `usize`) or allocation
//!   failure.
//! - `gen_pool_add_virt` returns `-EINVAL` for NULL pool, zero size or
//!   address overflow, `-ENOMEM` when the fixed region/free tables are
//!   full, else 0.
//! - `gen_pool_alloc` returns 0 on failure (Linux convention; a pool
//!   that really contains address 0 cannot distinguish failure).
//! - `gen_pool_free` panics on NULL pool, on a range outside every added
//!   region (foreign free) and on a double free (overlap with a free
//!   chunk) -- void return, no error channel, same loud convention as
//!   the sibling KPI files.
//! - `gen_pool_virt_to_phys` panics for an address outside every region
//!   (only allocated or region addresses can be mapped).
//! - `gen_pool_destroy(NULL)` panics; outstanding allocations are not
//!   checked (Linux does not either -- destroying a pool in use is a
//!   caller bug).
//!
//! Capacity is fixed (`MAX_REGIONS` added ranges, `MAX_FREE_CHUNKS`
//! free fragments); overflow is loud (`-ENOMEM` on add, panic on free).
//! The guest-heap workload (alloc/submit/free of one HGSMI buffer at a
//! time) stays at a couple of chunks; raise the constants for drivers
//! that fragment more.
//!
//! Lock order (AGENTS.md §1): the pool lock is a leaf. It is never held
//! across a callback, a park, or another lock acquisition.

use core::ffi::{c_int, c_void};

use alloc::boxed::Box;

use crate::sync::spinlock::SpinLock;

const EINVAL: c_int = 22;
const ENOMEM: c_int = 12;

/// Maximum added regions per pool.
const MAX_REGIONS: usize = 8;
/// Maximum free fragments per pool.
const MAX_FREE_CHUNKS: usize = 64;

#[derive(Clone, Copy)]
struct Region {
    virt: usize,
    phys: u64,
    size: usize,
}

impl Region {
    const EMPTY: Self = Self {
        virt: 0,
        phys: 0,
        size: 0,
    };
}

#[derive(Clone, Copy)]
struct FreeChunk {
    virt: usize,
    size: usize,
    /// Index of the region this chunk lives in. Coalescing never crosses
    /// a region boundary: two regions can be virtually adjacent while
    /// their physical ranges are not, and a merged chunk could then hand
    /// out a buffer whose DMA address is not contiguous.
    region: usize,
}

impl FreeChunk {
    const EMPTY: Self = Self {
        virt: 0,
        size: 0,
        region: 0,
    };
}

struct PoolState {
    regions: [Region; MAX_REGIONS],
    region_len: usize,
    free: [FreeChunk; MAX_FREE_CHUNKS],
    free_len: usize,
}

impl PoolState {
    const fn new() -> Self {
        Self {
            regions: [Region::EMPTY; MAX_REGIONS],
            region_len: 0,
            free: [FreeChunk::EMPTY; MAX_FREE_CHUNKS],
            free_len: 0,
        }
    }
}

/// Kernel object behind the C `struct gen_pool *` (opaque in genalloc.h).
pub struct GenPool {
    /// log2 of the allocation alignment (gen_pool_create's order).
    min_alloc: u32,
    state: SpinLock<PoolState>,
}

impl GenPool {
    /// Round `size` up to the pool's alignment. None on overflow.
    fn aligned_size(&self, size: usize) -> Option<usize> {
        // min_alloc <= 31 (checked at create), so the shift is defined
        // for usize (64-bit target).
        let mask = (1usize << self.min_alloc) - 1;
        size.checked_add(mask).map(|sum| sum & !mask)
    }
}

fn remove_free(state: &mut PoolState, index: usize) {
    state.free_len -= 1;
    state.free[index] = state.free[state.free_len];
    state.free[state.free_len] = FreeChunk::EMPTY;
}

/// Merge every pair of adjacent free chunks (O(n^2), n small). The pair
/// comparison uses checked adds so a corrupt chunk can never wrap.
fn coalesce_all(state: &mut PoolState) {
    let mut merged = true;
    while merged {
        merged = false;
        'scan: for i in 0..state.free_len {
            for j in (i + 1)..state.free_len {
                let a = state.free[i];
                let b = state.free[j];
                if a.region != b.region {
                    continue;
                }
                let (low, high, keep, drop_index) = if a.virt.checked_add(a.size) == Some(b.virt) {
                    (a, b, i, j)
                } else if b.virt.checked_add(b.size) == Some(a.virt) {
                    (b, a, j, i)
                } else {
                    continue;
                };
                let Some(size) = low.size.checked_add(high.size) else {
                    continue;
                };
                state.free[keep] = FreeChunk {
                    virt: low.virt,
                    size,
                    region: low.region,
                };
                remove_free(state, drop_index);
                merged = true;
                break 'scan;
            }
        }
    }
}

/// First-fit from the end of the first fitting chunk. Caller holds the lock.
fn alloc_locked(state: &mut PoolState, need: usize) -> Option<usize> {
    for i in 0..state.free_len {
        let chunk = state.free[i];
        if chunk.size < need {
            continue;
        }
        let addr = chunk.virt + chunk.size - need;
        if chunk.size == need {
            remove_free(state, i);
        } else {
            state.free[i].size -= need;
        }
        return Some(addr);
    }
    None
}

pub(crate) fn require_pool(pool: *mut GenPool, who: &str) {
    if pool.is_null() {
        panic!("linuxkpi: NULL gen_pool passed to {who}");
    }
}

/// `struct gen_pool *gen_pool_create(int min_alloc_order, int nid)`
/// (genalloc.h) — create an alignment-`2^min_alloc_order` pool.
/// `nid` is accepted and ignored (single NUMA node). NULL for an
/// order outside `0..=31` (module docs).
#[unsafe(no_mangle)]
pub extern "C" fn gen_pool_create(min_alloc_order: c_int, _nid: c_int) -> *mut GenPool {
    if !(0..=31).contains(&min_alloc_order) {
        return core::ptr::null_mut();
    }
    let pool = Box::new(GenPool {
        min_alloc: min_alloc_order as u32,
        state: SpinLock::named("KPI_GENPOOL", PoolState::new()),
    });
    Box::into_raw(pool)
}

/// `int gen_pool_add_virt(struct gen_pool *pool, unsigned long virt,
/// phys_addr_t phys, size_t size, int nid)` (genalloc.h) — add a
/// region. Returns 0, `-EINVAL` or `-ENOMEM` (module docs).
///
/// # Safety (caller contract, per the header)
/// `pool` must be a live pool from `gen_pool_create`; the region must
/// not overlap a region already added (not checked: adding overlapping
/// storage would hand out aliases, a caller bug as in Linux).
#[unsafe(no_mangle)]
pub extern "C" fn gen_pool_add_virt(
    pool: *mut GenPool,
    virt: usize,
    phys: u64,
    size: usize,
    _nid: c_int,
) -> c_int {
    if pool.is_null() || size == 0 || virt.checked_add(size).is_none() {
        return -EINVAL;
    }
    // SAFETY: caller contract above: pool is live and exclusively
    // used for this add; the lock serializes against allocate/free.
    let pool_ref = unsafe { &*pool };
    let mut state = pool_ref.state.lock();
    if state.region_len >= MAX_REGIONS || state.free_len >= MAX_FREE_CHUNKS {
        return -ENOMEM;
    }
    let region = state.region_len;
    state.regions[region] = Region { virt, phys, size };
    state.region_len += 1;
    let idx = state.free_len;
    state.free[idx] = FreeChunk { virt, size, region };
    state.free_len += 1;
    coalesce_all(&mut state);
    0
}

/// `unsigned long gen_pool_alloc(struct gen_pool *pool, size_t size)`
/// (genalloc.h) — allocate `size` bytes (aligned). Returns the virtual
/// address or 0 (module docs).
#[unsafe(no_mangle)]
pub extern "C" fn gen_pool_alloc(pool: *mut GenPool, size: usize) -> usize {
    if pool.is_null() || size == 0 {
        return 0;
    }
    // SAFETY: caller contract: pool is live. The lock is a leaf held
    // only for the chunk-list operation.
    let pool_ref = unsafe { &*pool };
    let Some(need) = pool_ref.aligned_size(size) else {
        return 0;
    };
    let mut state = pool_ref.state.lock();
    alloc_locked(&mut state, need).unwrap_or(0)
}

/// `void *gen_pool_dma_alloc(struct gen_pool *pool, size_t size,
/// dma_addr_t *dma)` (genalloc.h) — allocate and report the physical
/// address. NULL on failure; `dma` may be NULL (then nothing is
/// reported).
#[unsafe(no_mangle)]
pub extern "C" fn gen_pool_dma_alloc(
    pool: *mut GenPool,
    size: usize,
    dma: *mut u64,
) -> *mut c_void {
    let addr = gen_pool_alloc(pool, size);
    if addr == 0 {
        return core::ptr::null_mut();
    }
    if !dma.is_null() {
        let phys = gen_pool_virt_to_phys(pool, addr);
        // SAFETY: `dma` was checked non-NULL; caller contract says it
        // addresses a writable dma_addr_t (u64 on this target).
        unsafe { core::ptr::addr_of_mut!(*dma).write(phys) };
    }
    addr as *mut c_void
}

/// `void gen_pool_free(struct gen_pool *pool, unsigned long addr,
/// size_t size)` (genalloc.h) — return an allocation to the pool.
/// Panics on foreign/double free or table overflow (module docs).
#[unsafe(no_mangle)]
pub extern "C" fn gen_pool_free(pool: *mut GenPool, addr: usize, size: usize) {
    require_pool(pool, "gen_pool_free");
    if size == 0 {
        return;
    }
    let Some(end) = addr.checked_add(size) else {
        panic!("linuxkpi: gen_pool_free range overflow {addr:#x}+{size:#x}");
    };
    // SAFETY: caller contract: pool is live.
    let pool_ref = unsafe { &*pool };
    let mut state = pool_ref.state.lock();
    let region = state.regions[..state.region_len]
        .iter()
        .position(|r| addr >= r.virt && r.virt.checked_add(r.size).is_some_and(|rend| end <= rend));
    let Some(region) = region else {
        panic!("linuxkpi: gen_pool_free of foreign range {addr:#x}+{size:#x}");
    };
    for chunk in &state.free[..state.free_len] {
        let chunk_end = chunk.virt + chunk.size;
        if addr < chunk_end && chunk.virt < end {
            panic!(
                "linuxkpi: gen_pool_free double free at {addr:#x}+{size:#x} \
                 (overlaps free chunk {:#x}+{:#x})",
                chunk.virt, chunk.size
            );
        }
    }
    if state.free_len >= MAX_FREE_CHUNKS {
        panic!(
            "linuxkpi: gen_pool free table full ({} chunks); \
             raise MAX_FREE_CHUNKS in linuxkpi/genalloc.rs",
            MAX_FREE_CHUNKS
        );
    }
    let idx = state.free_len;
    state.free[idx] = FreeChunk {
        virt: addr,
        size,
        region,
    };
    state.free_len += 1;
    coalesce_all(&mut state);
}

/// `phys_addr_t gen_pool_virt_to_phys(struct gen_pool *pool, unsigned
/// long addr)` (genalloc.h) — physical address of `addr`. Panics for an
/// address outside every added region (module docs).
#[unsafe(no_mangle)]
pub extern "C" fn gen_pool_virt_to_phys(pool: *mut GenPool, addr: usize) -> u64 {
    require_pool(pool, "gen_pool_virt_to_phys");
    // SAFETY: caller contract: pool is live.
    let pool_ref = unsafe { &*pool };
    let state = pool_ref.state.lock();
    for region in &state.regions[..state.region_len] {
        if addr >= region.virt && addr < region.virt + region.size {
            return region.phys + (addr - region.virt) as u64;
        }
    }
    panic!("linuxkpi: gen_pool_virt_to_phys on foreign address {addr:#x}");
}

/// `void gen_pool_destroy(struct gen_pool *pool)` (genalloc.h) — free the
/// pool object. Panics on NULL (module docs).
#[unsafe(no_mangle)]
pub extern "C" fn gen_pool_destroy(pool: *mut GenPool) {
    require_pool(pool, "gen_pool_destroy");
    // SAFETY: `pool` came from gen_pool_create's Box::into_raw and the
    // caller contract says it is not used afterwards.
    drop(unsafe { Box::from_raw(pool) });
}

/// `size_t gen_pool_size(struct gen_pool *pool)` (genalloc.h) — total
/// bytes added to the pool (0 for NULL).
#[unsafe(no_mangle)]
pub extern "C" fn gen_pool_size(pool: *mut GenPool) -> usize {
    if pool.is_null() {
        return 0;
    }
    // SAFETY: caller contract: pool is live.
    let pool_ref = unsafe { &*pool };
    let state = pool_ref.state.lock();
    state.regions[..state.region_len]
        .iter()
        .fold(0usize, |sum, r| sum.saturating_add(r.size))
}

/// `size_t gen_pool_avail(struct gen_pool *pool)` (genalloc.h) —
/// currently free bytes (0 for NULL).
#[unsafe(no_mangle)]
pub extern "C" fn gen_pool_avail(pool: *mut GenPool) -> usize {
    if pool.is_null() {
        return 0;
    }
    // SAFETY: caller contract: pool is live.
    let pool_ref = unsafe { &*pool };
    let state = pool_ref.state.lock();
    state.free[..state.free_len]
        .iter()
        .fold(0usize, |sum, c| sum.saturating_add(c.size))
}
