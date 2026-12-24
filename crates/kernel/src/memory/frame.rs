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
//! Largest single buddy block is 2^15 pages = 128 MiB (Ferrite
//! MAX_ORDER parity); the 256 MiB kernel-heap carve is assembled
//! from one aligned pair of max-order buddies (`take_pair`).
//!
//! Single pages additionally cache in a per-CPU page cache (PCP,
//! Ferrite shape; see the PCP section below), and order-9 (2 MiB)
//! blocks cache in a huge list on the SAME per-CPU PCP (Ferrite
//! `PCP_HUGE_HIGH` shape; `pcp_alloc_huge`/`pcp_free_huge`). Lock
//! discipline is **two-phase**: the PCP lock and FRAME_ALLOCATOR are
//! never held together. The PCP is a cli `SpinLock` (IF=0 while
//! held), so nesting the buddy lock inside it would let a PCP holder
//! spin with interrupts masked on a FRAME holder the timer
//! preempted on this same CPU -- a self-sustaining starvation cycle
//! (coherence F1). Instead, refill/drain stage a batch locally under
//! the PCP lock, release it, and only then take FRAME_ALLOCATOR
//! (the free path stages the drain batch the same way; see the PCP
//! entry points). The `LockedFrameAllocator` wrapper intercepts
//! single-page alloc/free before taking FRAME_ALLOCATOR. Direct
//! FRAME_ALLOCATOR callers keep the buddy-only path (correct, just
//! uncached), but the buddy trait `dealloc_pages` panics on an
//! `in_pcp` frame, so a direct free of a PCP-resident frame fails
//! loudly instead of aliasing it in buddy + PCP (see the guard in
//! `dealloc_pages`).

use shared::{
    boot::{MemoryRegion, MemoryRegionKind},
    memory::{
        address::{PAGE_SIZE, PhysAddr},
        allocator::FrameAllocator,
        error::AllocError,
    },
};

/// Highest buddy order (inclusive in DragOS sizing: orders
/// 0..=MAX_ORDER, so the largest block is 2^15 pages = 128 MiB;
/// Ferrite's MAX_ORDER=15 names the same 128 MiB ceiling).
pub const MAX_ORDER: usize = 15;
const NONE: u64 = u64::MAX;

/// Per-page metadata (Ferrite `PageMeta` / Linux `struct page` shape):
/// one small record per frame in a dynamically placed array, indexed
/// by pfn. `state`/`order` are buddy-internal (only touched under the
/// FRAME_ALLOCATOR lock); `refcount` counts references (buddy owner +
/// PTE mappings + DSO-cache residency — AGENTS §16.10). `in_pcp`
/// marks PCP residency (state stays ALLOC with refcount 0 while
/// cached) so put_page/dealloc can tell a cached free page from a
/// live allocation without scanning any PCP list; it is an atomic
/// because PCP paths touch it under the PCP lock, not FRAME.
///
/// Placement is dynamic (Ferrite `mm/frame.rs` shape): `init`
/// reserves `NPAGES * size_of::<PageMeta>()` bytes at the start of
/// the largest usable sub-range (after the caller's exclusions are
/// subtracted), zeroes it through the HHDM direct map, and publishes
/// `META`/`NPAGES` before any decomposition. `NPAGES` is sized to
/// actual RAM (the highest page frame over all regions); if one
/// region cannot hold the full array, `NPAGES` is capped at what
/// the largest region fits and frames at/above `NPAGES` are
/// unguarded — the same beyond-coverage semantics the old static
/// 8 GiB array had (`meta_of` returns `None`). `init` marks every
/// covered page RESERVED before decomposition so stale
/// FREE+order0 interiors can never alias a coalesce probe
/// (META_FREE=0 is the zero state the memset installs).
///
/// Explicit coverage bound (Ferrite-style two-phase relocation
/// rejected — analysis at `init`): coverage is exactly
/// `min(max_pfn, largest_post_exclusion_subrange /
/// size_of::<PageMeta>())`.
/// Full coverage holds iff some sub-range of one usable region
/// (post-exclusion; adjacent regions are not merged by the scan)
/// can hold `max_pfn * size_of::<PageMeta>()` bytes (RAM/512 at
/// 8 B/meta); the capped case is precisely "no such sub-range
/// exists".
/// Beyond-coverage frames are still decomposed and handed out,
/// but refcount ops on them are no-ops (`page_refcount` reads 0).
/// Degradation is safe, never corruption: the refcount==1-gated
/// COW flip-in-place in `cow_write_fault` never fires for them
/// (counts read 0, copy branch taken instead), while the ungated
/// private-present flip (`!has_cow`) is unaffected — it keys on
/// PTE ownership, not on the count.
#[repr(C)]
pub struct PageMeta {
    pub refcount: core::sync::atomic::AtomicU32,
    pub order: u8,
    /// Buddy state (FREE/ALLOC/RESERVED). Atomic because put_page
    /// reads it outside the FRAME lock (teardown paths); buddy ops
    /// still only mutate it under the lock.
    pub state: core::sync::atomic::AtomicU8,
    /// 1 while this frame sits in a per-CPU page cache (free but
    /// not buddy-free). Cleared on PCP pop and on drain-to-buddy.
    /// The same byte covers huge residency: every page of a
    /// huge-resident order-9 block carries 1, and order-0 vs huge
    /// is discriminated by which per-CPU list holds the frame
    /// (no second flag; see the PCP section).
    pub in_pcp: core::sync::atomic::AtomicU8,
    /// Per-frame ownership flags (META_* bits). META_DEVICE_OWNED:
    /// set by fork (`space.rs`) on frames whose only PTEs are device
    /// mappings (see `put_page`). In `diag` builds, bits 1-2 also
    /// record the category of the last put that left the frame at
    /// refcount 1 (META_PUT_*; cleared on reuse by mark_alloc_range).
    pub flags: core::sync::atomic::AtomicU8,
}

/// Pins the placement arithmetic in the notes above and in `init`
/// (`meta_bytes = npages * size_of::<PageMeta>()`, full-coverage
/// bound = RAM/512): if a field is ever added to `PageMeta`, this
/// fails at compile time instead of silently changing the bound.
const _: () = assert!(core::mem::size_of::<PageMeta>() == 8);

pub const META_FREE: u8 = 0;
pub const META_ALLOC: u8 = 1;
pub const META_RESERVED: u8 = 2;

/// `flags` bit: frame is owned by a device/DRM mapping, not by any
/// PTE. Device PTEs (DRM dumb/hostmem blobs via `mmap_device`) are
/// installed WITHOUT taking a PageMeta ref -- the device layer owns
/// the frame (refcount 1 from its alloc) and frees it itself at
/// buffer release (`handle_destroy_dumb`/`release_handle` dealloc),
/// gated on its own `map_count`. A PTE-side put here would drop that
/// sole owner ref to 0 and free a live device frame into the buddy
/// while the device still scans it out (exec-destroy over-put; see
/// `put_page`). Set by `fork_address_space_with_vmas` when it copies
/// a device leaf verbatim; cleared in `mark_alloc_range` so a reused
/// frame never inherits a stale mark.
pub const META_DEVICE_OWNED: u8 = 1;

/// TEMP-DIAG (OOM owner attribution): `PageMeta.flags` bits 1-2 hold
/// the category of the LAST put that left the frame at refcount 1
/// (0 = no such put since allocation). Written only in `diag` builds;
/// `mark_alloc_range` clears them on reuse (its `fetch_and(0x80)`
/// keeps only the alloc marker bit). This is the LAST put's category,
/// NOT the original owner: a frame that changes hands is attributed
/// to whoever dropped the reference that left it at 1.
pub const META_PUT_SHIFT: u8 = 1;
pub const META_PUT_MASK: u8 = 0b110;

/// Dynamically placed PageMeta array (see the placement notes on
/// `PageMeta`): HHDM virtual base of the array and its entry count.
/// Published once by `BootInfoFrameAllocator::init` before the buddy
/// decomposes any range; read lock-free afterwards (`meta_of`).
/// `META` is null and `NPAGES` is 0 until that single publication,
/// so every lookup before init returns `None`.
static mut META: *mut PageMeta = core::ptr::null_mut();
static mut NPAGES: usize = 0;

/// TEMP-DIAG (dealloc phase): last dealloc_pages phase+index per
/// CPU, dumped by RAWSPIN-DIAG to distinguish stuck-in-loop vs
/// guard-leaked-after-return. Phases: 1=claim, 2=validate,
/// 3=finalize-page, 4=coalesce/push, 5=returned. Delete with the
/// framezero diag set after the FF audit.
pub static DEALLOC_PHASE: [core::sync::atomic::AtomicU32; 8] =
    [const { core::sync::atomic::AtomicU32::new(0) }; 8];
pub static DEALLOC_IDX: [core::sync::atomic::AtomicU32; 8] =
    [const { core::sync::atomic::AtomicU32::new(0) }; 8];
pub static DEALLOC_PAGES: [core::sync::atomic::AtomicU32; 8] =
    [const { core::sync::atomic::AtomicU32::new(0) }; 8];

/// TEMP-DIAG (OOM snapshot rate limit): count of failed buddy
/// allocations since boot. `alloc_buddy_count` runs the expensive
/// `[buddy-empty]` print + `oom_snapshot` only when this is 0 or a
/// power of two, so the diagnostic cost is O(log failures) instead
/// of O(failures) while the first (most informative) dumps are kept.
/// This matters because the dump runs under FRAME_ALLOCATOR: a long
/// holder retrying per page (map_demand_range with the buddy empty)
/// would otherwise multiply its own hold by the retry count and wedge
/// every peer waiting on FRAME. Relaxed: a counter only decides
/// whether a diagnostic runs.
static OOM_DIAG_EVENTS: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

pub fn meta_of(pfn: usize) -> Option<&'static PageMeta> {
    // SAFETY: META/NPAGES are written exactly once, during init on
    // the boot CPU before APs start or any concurrent lookup can
    // run, and the array they describe is never moved or freed.
    // The bounds check against the published NPAGES keeps the
    // derived reference inside the zeroed allocation. addr_of!
    // reads avoid creating a reference to the statics.
    let (meta, npages) = unsafe {
        (
            core::ptr::addr_of!(META).read(),
            core::ptr::addr_of!(NPAGES).read(),
        )
    };
    if meta.is_null() || pfn >= npages {
        return None;
    }
    // SAFETY: as above; pfn bounds-checked against NPAGES. Shared
    // ref used only for buddy-lock-serialized reads of order/state
    // and atomic refcount access.
    Some(unsafe { &*meta.add(pfn) })
}

fn meta_of_mut(pfn: usize) -> Option<&'static mut PageMeta> {
    // SAFETY: as meta_of (single init-time publication, bounds check
    // against the published NPAGES). Callers hold FRAME_ALLOCATOR
    // (all buddy ops serialized), so no concurrent &mut exists.
    // PCP paths never use this: they touch only the atomic fields
    // via meta_of's shared reference under the PCP lock.
    let (meta, npages) = unsafe {
        (
            core::ptr::addr_of!(META).read(),
            core::ptr::addr_of!(NPAGES).read(),
        )
    };
    if meta.is_null() || pfn >= npages {
        return None;
    }
    Some(unsafe { &mut *meta.add(pfn) })
}

/// Current refcount for a frame (0 beyond meta coverage: unguarded).
/// TEMP-DIAG (framegate stack-integrity dump): snapshot one
/// frame's PageMeta words for the resume_frame_usable rejection
/// path, to distinguish "kernel stack freed while live"
/// (state!=ALLOC / rc==0) from a wild write (words healthy).
/// Delete with the dump call site after the FF audit.
pub(crate) fn page_meta_diag_words(pfn: usize) -> Option<(u8, u32, u8, u8)> {
    meta_of(pfn).map(|m| {
        (
            m.state.load(core::sync::atomic::Ordering::Relaxed),
            m.refcount.load(core::sync::atomic::Ordering::Relaxed),
            m.in_pcp.load(core::sync::atomic::Ordering::Relaxed),
            m.flags.load(core::sync::atomic::Ordering::Relaxed),
        )
    })
}

pub fn page_refcount(frame_pfn: u64) -> u32 {
    match meta_of(frame_pfn as usize) {
        Some(m) => m.refcount.load(core::sync::atomic::Ordering::Relaxed),
        None => 0,
    }
}

/// TEMP-DIAG (T6 OOM snapshot): count present user-half leaves under
/// `cr3` (4K leaf = 1 page, huge PMD = 512, huge PDPT = 512*512) and
/// the page-table pages they hang off (every intermediate table is a
/// buddy-owned frame too). Raw HHDM walk: the caller holds the
/// owning Process lock, so the tables cannot be torn down under it,
/// and HHDM maps all RAM (AGENTS 16.5). Bounded by `budget` table
/// reads. Delete after the FF audit.
fn count_user_present_pages(cr3: u64, budget: &mut u64) -> (u64, u64) {
    const PRESENT: u64 = 1;
    const HUGE: u64 = 1 << 7;
    const ADDR: u64 = 0x000f_ffff_ffff_f000;
    let hhdm = shared::boot::boot_info::HHDM_BASE.0;
    if cr3 == 0 {
        return (0, 0);
    }
    let mut n = 0u64;
    let mut tables = 0u64;
    // SAFETY: cr3 is the live PML4 of a Process whose lock the caller
    // holds (no teardown can free these tables); every table address is
    // masked to a physical address and read through the HHDM direct
    // map, which covers all RAM. Only present entries are followed, so
    // no wild pointer is ever dereferenced.
    unsafe {
        let pml4 = (cr3 + hhdm) as *const u64;
        for i in 0..256usize {
            if *budget == 0 { return (n, tables); }
            let e = core::ptr::read_volatile(pml4.add(i));
            if e & PRESENT == 0 || e & HUGE != 0 {
                continue;
            }
            tables += 1;
            let pdpt = ((e & ADDR) + hhdm) as *const u64;
            for j in 0..512usize {
                if *budget == 0 { return (n, tables); }
                let e2 = core::ptr::read_volatile(pdpt.add(j));
                if e2 & PRESENT == 0 { continue; }
                if e2 & HUGE != 0 { n += 512 * 512; continue; }
                tables += 1;
                let pd = ((e2 & ADDR) + hhdm) as *const u64;
                for k in 0..512usize {
                    if *budget == 0 { return (n, tables); }
                    let e3 = core::ptr::read_volatile(pd.add(k));
                    if e3 & PRESENT == 0 { continue; }
                    if e3 & HUGE != 0 { n += 512; continue; }
                    tables += 1;
                    let pt = ((e3 & ADDR) + hhdm) as *const u64;
                    for l in 0..512usize {
                        if *budget == 0 { return (n, tables); }
                        *budget -= 1;
                        if core::ptr::read_volatile(pt.add(l)) & PRESENT != 0 {
                            n += 1;
                        }
                    }
                }
            }
        }
    }
    (n, tables)
}

/// Mark a frame device-owned (see META_DEVICE_OWNED). Idempotent
/// fetch-or; beyond-coverage frames have no meta and need no mark
/// (`put_page` already ignores them).
pub fn mark_device_owned(frame_pfn: u64) {
    if let Some(m) = meta_of(frame_pfn as usize) {
        m.flags
            .fetch_or(META_DEVICE_OWNED, core::sync::atomic::Ordering::Relaxed);
    }
}

/// Mark a contiguous run device-owned (1G PDPT-huge device leaf at
/// fork). Per-frame meta lookups; beyond-coverage pages skip.
pub fn mark_device_owned_range(base_pfn: u64, count: u64) {
    for i in 0..count {
        mark_device_owned(base_pfn + i);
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
#[cfg_attr(feature = "diag", track_caller)]
pub fn put_page(frame_pfn: u64) -> bool {
    let Some(m) = meta_of(frame_pfn as usize) else {
        return false;
    };
    if m.state.load(core::sync::atomic::Ordering::Relaxed) != META_ALLOC {
        return false;
    }
    // PCP-resident pages carry refcount 0 with no live reference to
    // drop; a stray put_page here would wrap the count to u32::MAX.
    if m.in_pcp.load(core::sync::atomic::Ordering::Relaxed) != 0 {
        return false;
    }
    // Device-owned frames carry NO PTE reference to drop: their sole
    // refcount is the device owner's, released by the owner's own
    // dealloc. An unconditional put here (exec teardown walks leaves
    // with no VMA list to recognise device mappings) drove the count
    // 1 -> 0 and freed live DRM blob frames under the device
    // (buddy reuse corruption, Firefox gfxtest-exec PF signature).
    // `page_ref_sub` deliberately does NOT take this guard: it is the
    // paired drop for explicit `page_ref_add`s (zero-frame installs,
    // DSO-cache releases), whose frames are never device-marked
    // (marks clear at alloc, before any such add).
    if m.flags.load(core::sync::atomic::Ordering::Relaxed) & META_DEVICE_OWNED != 0 {
        return false;
    }
    #[cfg(feature = "diag")]
    return ref_dec(m, classify_put(core::panic::Location::caller()));
    #[cfg(not(feature = "diag"))]
    return ref_dec(m);
}

/// TEMP-DIAG (OOM owner attribution): which family issued the put that
/// left a frame at refcount 1. Derived from the immediate caller's
/// source file (`#[track_caller]`, diag builds only) -- see
/// `classify_put`. The category describes the LAST put, not the
/// frame's original owner.
#[cfg(feature = "diag")]
#[derive(Clone, Copy)]
enum PutOwner {
    /// `memory/space.rs`: address-space walks (destroy/unmap/fork/COW
    /// breaker) and the deferred-cache drains they drive.
    As = 1,
    /// `memory/dsocache.rs`: DSO-cache release / writeback drops.
    Cache = 2,
    /// Every other put site (filemmap, ipc, linuxkpi, ...).
    Other = 3,
}

/// TEMP-DIAG counters: number of puts that left a frame at refcount 1,
/// per category. EVENT counts, not pages: one frame can be stamped
/// more than once over its life (each 2->1 transition). The per-page
/// stamp in `PageMeta.flags` (META_PUT_*) is the exact page-level
/// attribution at OOM; these counters show churn.
#[cfg(feature = "diag")]
static RC1_AFTER_PUT_AS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
#[cfg(feature = "diag")]
static RC1_AFTER_PUT_CACHE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
#[cfg(feature = "diag")]
static RC1_AFTER_PUT_OTHER: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// TEMP-DIAG: map a put's call site to its owner family by source file.
/// `ends_with` tolerates both relative ("crates/kernel/src/...") and
/// absolute paths in `Location::file()`.
#[cfg(feature = "diag")]
fn classify_put(loc: &core::panic::Location<'_>) -> PutOwner {
    let f = loc.file();
    if f.ends_with("memory/space.rs") {
        PutOwner::As
    } else if f.ends_with("memory/dsocache.rs") {
        PutOwner::Cache
    } else {
        PutOwner::Other
    }
}

/// TEMP-DIAG: stamp the page (last-put category) and bump the event
/// counter. Called from `ref_dec` only when the CAS just took the count
/// 2 -> 1, i.e. the post-put count is exactly 1 and no other reference
/// can free or reuse the frame until this stamp is read at OOM.
#[cfg(feature = "diag")]
fn count_rc1_after_put(m: &PageMeta, cat: PutOwner) {
    // REPLACE the category bits, never OR them: the categories are not
    // one-hot under OR (As=0b01, Cache=0b10, Other=0b11), so a Cache put
    // followed by an As put would decode as `Other` and `Other` would be
    // absorbing forever -- exactly the wrong attribution this
    // measurement exists to resolve. Preserve the other flag bits
    // (META_DEVICE_OWNED, the alloc marker).
    let bits = (cat as u8) << META_PUT_SHIFT;
    let mut cur = m.flags.load(core::sync::atomic::Ordering::Relaxed);
    loop {
        match m.flags.compare_exchange_weak(
            cur,
            (cur & !META_PUT_MASK) | bits,
            core::sync::atomic::Ordering::Relaxed,
            core::sync::atomic::Ordering::Relaxed,
        ) {
            Ok(_) => break,
            Err(v) => cur = v,
        }
    }
    let counter = match cat {
        PutOwner::As => &RC1_AFTER_PUT_AS,
        PutOwner::Cache => &RC1_AFTER_PUT_CACHE,
        PutOwner::Other => &RC1_AFTER_PUT_OTHER,
    };
    counter.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
}

/// TEMP-DIAG: (as, cache, other) event counts. Relaxed.
#[cfg(feature = "diag")]
pub fn rc1_after_put_stats() -> (u64, u64, u64) {
    use core::sync::atomic::Ordering::Relaxed;
    (
        RC1_AFTER_PUT_AS.load(Relaxed),
        RC1_AFTER_PUT_CACHE.load(Relaxed),
        RC1_AFTER_PUT_OTHER.load(Relaxed),
    )
}

/// TEMP-DIAG (OOM owner attribution): DSO-cache residency split.
/// Returns (entries, entries whose frame is at refcount 1, entries
/// pinned above 1, FRAME_TO_KEY entries, busy). try_lock only: this
/// runs from `oom_snapshot` with FRAME_ALLOCATOR held and must never
/// block (DSO_CACHE is inner to FRAME_ALLOCATOR in the AGENTS §1
/// order, but a blocking acquisition would still spin if the holder
/// is preempted on this CPU). Entries at refcount 1 are reclaimable
/// by the next eviction; >1 are pinned by a PTE/transient reference.
#[cfg(feature = "diag")]
fn dso_snapshot() -> (u64, u64, u64, u64, bool) {
    let (mut len, mut rc1, mut pinned) = (0u64, 0u64, 0u64);
    let mut busy = false;
    match crate::memory::dsocache::DSO_CACHE.try_lock() {
        Some(cache) => {
            len = cache.len() as u64;
            for e in cache.values() {
                if page_refcount(e.frame.0 >> 12) == 1 {
                    rc1 += 1;
                } else {
                    pinned += 1;
                }
            }
        }
        None => busy = true,
    }
    // Separate acquisition: evict_lru takes DSO_CACHE then
    // FRAME_TO_KEY, so never nest the reverse here.
    let f2k = match crate::memory::dsocache::FRAME_TO_KEY.try_lock() {
        Some(m) => m.len() as u64,
        None => {
            busy = true;
            0
        }
    };
    (len, rc1, pinned, f2k, busy)
}

/// Decrement-if-positive: returns true iff this dropped 1 -> 0.
/// A plain fetch_sub wraps 0 -> u32::MAX on a stray extra drop
/// (e.g. put_page racing pcp_free_one's refcount=0 store before
/// in_pcp=1 lands); the CAS loop makes the wrap impossible.
fn ref_dec(m: &PageMeta, #[cfg(feature = "diag")] cat: PutOwner) -> bool {
    let mut cur = m.refcount.load(core::sync::atomic::Ordering::Relaxed);
    loop {
        if cur == 0 {
            return false;
        }
        match m.refcount.compare_exchange_weak(
            cur,
            cur - 1,
            core::sync::atomic::Ordering::AcqRel,
            core::sync::atomic::Ordering::Relaxed,
        ) {
            Ok(_) => {
                // Post-put count is exactly 1: stamp the last-put
                // category (diag builds only; cheap compare on the CAS
                // result already in `cur`).
                #[cfg(feature = "diag")]
                if cur == 2 {
                    count_rc1_after_put(m, cat);
                }
                return cur == 1;
            }
            Err(v) => cur = v,
        }
    }
}

/// Drop one reference; returns true iff this was the last (now 0).
/// Same guards as put_page: non-ALLOC and PCP-resident frames carry
/// no live reference to drop and are ignored (never subtracted --
/// a PCP-resident frame sits at refcount 0 and would wrap).
#[cfg_attr(feature = "diag", track_caller)]
pub fn page_ref_sub(frame_pfn: u64) -> bool {
    let Some(m) = meta_of(frame_pfn as usize) else {
        return false;
    };
    if m.state.load(core::sync::atomic::Ordering::Relaxed) != META_ALLOC {
        return false;
    }
    if m.in_pcp.load(core::sync::atomic::Ordering::Relaxed) != 0 {
        return false;
    }
    #[cfg(feature = "diag")]
    return ref_dec(m, classify_put(core::panic::Location::caller()));
    #[cfg(not(feature = "diag"))]
    return ref_dec(m);
}

// ---- Per-CPU page cache (PCP; Ferrite mm/frame.rs shape) ----
//
// Order-0 pages plus one order-9 huge list, both on the same
// per-CPU PCP under its one lock (no new lock ordering): hot
// single-page alloc/free (page-table frames, fault installs,
// vmalloc pages) and 2 MiB THP block alloc/free hit only the
// local lists with no global buddy contention. PCP-resident
// frames keep state=ALLOC with refcount=0 and in_pcp=1; a PCP
// alloc sets refcount=1 (and clears in_pcp), a PCP free stores
// refcount=0 and pushes instead of buddy-freeing. A huge-resident
// block carries in_pcp=1 on ALL 512 pages, so the buddy trait
// double-free guard (which checks in_pcp per page) also panics
// on a direct dealloc of a huge-resident block or interior page.
// Refill/drain move PCP_BATCH pages (order-0) or up to
// PCP_HUGE_BATCH blocks (huge) at a time under the buddy lock.
//
// LOCK DISCIPLINE (critical, coherence F1): the PCP lock and
// FRAME_ALLOCATOR are NEVER held together (no nesting order exists).
// The PCP lock is a cli SpinLock: a holder runs with IF=0 and cannot
// be preempted, so blocking on FRAME_ALLOCATOR -- whose holder IS
// preemptible -- under it can spin forever if that holder was
// preempted on this same CPU (the timer cannot fire on a core
// spinning with IF=0). Each entry point below is therefore two-phase:
// a PCP phase (pop/push, CAS-claims, staging a refill/drain batch)
// and a buddy phase (moving the staged batch to/from the buddy) with
// the PCP guard released in between. Batches in flight keep
// in_pcp=1/state=ALLOC/refcount=0 -- exactly the PCP-resident state
// -- so the double-free claim protocol and the per-page refcount
// invariants (AGENTS 16.10) are unchanged. The LockedFrameAllocator
// wrapper (memory/mod.rs) routes single-page traffic here *before*
// taking FRAME_ALLOCATOR, and the buddy trait impls below never
// touch PCP.

use core::sync::atomic::AtomicU64;

pub const PCP_HIGH: usize = 512;
pub const PCP_BATCH: usize = 128;
/// Pages drained to the buddy when a full PCP takes one more free
/// (Ferrite drains PCP_BATCH pages, refilling headroom in bulk).
///
/// Hysteresis audit: drain fires only on a push into a FULL cache
/// and leaves HIGH-BATCH = 384 pages of headroom (3 more batches
/// before the next drain), so a free burst takes FRAME_ALLOCATOR
/// once per 128 frees, never per op; alloc/free alternation at the
/// boundary pops before it pushes and cannot bounce refill/drain.
/// Kept at PCP_BATCH (Ferrite shape) rather than draining to
/// HIGH/2: a deeper drain would hold FRAME_ALLOCATOR longer per
/// drain for no lock-rate win.
const PCP_DRAIN: usize = PCP_BATCH;

/// Order-9 (2 MiB) huge blocks cache on the same per-CPU PCP as
/// order-0 (Ferrite `PCP_HUGE_HIGH=16` shape). `PCP_HUGE_PAGES` is
/// the intercept size in `LockedFrameAllocator` (memory/mod.rs):
/// `alloc_pages(512)` / `dealloc_pages(.., 512)` route here.
pub const PCP_HUGE_ORDER: usize = 9;
pub const PCP_HUGE_PAGES: usize = 1 << PCP_HUGE_ORDER;
pub const PCP_HUGE_BYTES: u64 = (PCP_HUGE_PAGES as u64) * PAGE_SIZE;
pub const PCP_HUGE_HIGH: usize = 16;
/// Blocks pulled from the buddy per refill (fills the huge list).
pub const PCP_HUGE_BATCH: usize = PCP_HUGE_HIGH;
/// Blocks drained to the buddy when a full huge list takes one
/// more free: half the list, mirroring Ferrite `put_huge`.
const PCP_HUGE_DRAIN: usize = PCP_HUGE_HIGH / 2;

struct Pcp {
    n: usize,
    /// Physical addresses of cached order-0 frames.
    pfns: [u64; PCP_HIGH],
    nhuge: usize,
    /// Physical addresses of cached order-9 blocks (2 MiB-aligned
    /// base of each; interior pages are not listed).
    huge: [u64; PCP_HUGE_HIGH],
}

static PCPS: [crate::sync::spinlock::SpinLock<Pcp>; crate::smp::MAX_CPUS] = [
    const {
        crate::sync::spinlock::SpinLock::new(Pcp {
            n: 0,
            pfns: [0; PCP_HIGH],
            nhuge: 0,
            huge: [0; PCP_HUGE_HIGH],
        })
    };
    crate::smp::MAX_CPUS
];

/// Total PCP-resident pages across CPUs (atomic mirror so
/// free_frames can report them without locking any PCP while
/// FRAME_ALLOCATOR is held). Counted in PAGES: a huge-resident
/// block contributes PCP_HUGE_PAGES (512), keeping free_frames
/// accounting in page units across both lists.
static PCP_CACHED_PAGES: AtomicU64 = AtomicU64::new(0);

/// PCP traffic counters (diagnostic only; incremented under the
/// owning CPU's PCP lock, Relaxed). Buddy totals
/// (alloc_count/dealloc_count) already fold in refill/drain
/// transfers; these split out PCP-local hit/miss/batch behavior.
/// `miss` counts allocs that entered with an empty cache (refill
/// attempted, including the no-PCP buddy fallback), hit or miss
/// on the refill itself.
static PCP_HITS: AtomicU64 = AtomicU64::new(0);
static PCP_MISSES: AtomicU64 = AtomicU64::new(0);
static PCP_REFILL_EVENTS: AtomicU64 = AtomicU64::new(0);
static PCP_REFILL_PAGES: AtomicU64 = AtomicU64::new(0);
static PCP_DRAIN_EVENTS: AtomicU64 = AtomicU64::new(0);
static PCP_DRAIN_PAGES: AtomicU64 = AtomicU64::new(0);
static PCP_FREES: AtomicU64 = AtomicU64::new(0);

/// Huge-list traffic counters (diagnostic only; incremented under
/// the owning CPU's PCP lock, Relaxed). Refill/drain/frees are
/// counted in BLOCKS (multiply by PCP_HUGE_PAGES for pages);
/// hits/misses mirror the order-0 semantics per alloc attempt.
static PCP_HUGE_HITS: AtomicU64 = AtomicU64::new(0);
static PCP_HUGE_MISSES: AtomicU64 = AtomicU64::new(0);
static PCP_HUGE_REFILL_EVENTS: AtomicU64 = AtomicU64::new(0);
static PCP_HUGE_REFILL_BLOCKS: AtomicU64 = AtomicU64::new(0);
static PCP_HUGE_DRAIN_EVENTS: AtomicU64 = AtomicU64::new(0);
static PCP_HUGE_DRAIN_BLOCKS: AtomicU64 = AtomicU64::new(0);
static PCP_HUGE_FREES: AtomicU64 = AtomicU64::new(0);

/// (hits, misses, refill_events, refill_pages, drain_events,
/// drain_pages, frees, cached_pages) snapshot for stats paths.
pub fn pcp_stats() -> (u64, u64, u64, u64, u64, u64, u64, u64) {
    use core::sync::atomic::Ordering::Relaxed;
    (
        PCP_HITS.load(Relaxed),
        PCP_MISSES.load(Relaxed),
        PCP_REFILL_EVENTS.load(Relaxed),
        PCP_REFILL_PAGES.load(Relaxed),
        PCP_DRAIN_EVENTS.load(Relaxed),
        PCP_DRAIN_PAGES.load(Relaxed),
        PCP_FREES.load(Relaxed),
        PCP_CACHED_PAGES.load(Relaxed),
    )
}

/// (hits, misses, refill_events, refill_blocks, drain_events,
/// drain_blocks, frees) snapshot for the huge list; refill/drain/
/// frees are in blocks. Per-CPU residency is nhuge/PCP_HUGE_HIGH.
pub fn pcp_huge_stats() -> (u64, u64, u64, u64, u64, u64, u64) {
    use core::sync::atomic::Ordering::Relaxed;
    (
        PCP_HUGE_HITS.load(Relaxed),
        PCP_HUGE_MISSES.load(Relaxed),
        PCP_HUGE_REFILL_EVENTS.load(Relaxed),
        PCP_HUGE_REFILL_BLOCKS.load(Relaxed),
        PCP_HUGE_DRAIN_EVENTS.load(Relaxed),
        PCP_HUGE_DRAIN_BLOCKS.load(Relaxed),
        PCP_HUGE_FREES.load(Relaxed),
    )
}

/// One-line PCP summary to debugcon. Callable from OOM/stats paths
/// (e.g. alongside alloc_stats at the filemmap OOM dump); not wired
/// to a hot path here so plain stats getters stay side-effect free.
pub fn print_pcp_stats() {
    let (hit, miss, rev, rpg, dev, dpg, frees, cached) = pcp_stats();
    crate::dprintln!(
        "[pcp] hits={} misses={} refill_ev={} refill_pages={} drain_ev={} drain_pages={} frees={} cached={}",
        hit, miss, rev, rpg, dev, dpg, frees, cached
    );
    let (hh, hm, hrev, hrblk, hdev, hdblk, hfrees) = pcp_huge_stats();
    crate::dprintln!(
        "[pcp-huge] hits={} misses={} refill_ev={} refill_blocks={} drain_ev={} drain_blocks={} frees={}",
        hh, hm, hrev, hrblk, hdev, hdblk, hfrees
    );
    #[cfg(feature = "diag")]
    print_quarantine_stats();
}

/// Initrd adopt range, mirrored as atomics at init so pcp_free_one
/// can honor the adopt-on-first-free exception without taking
/// FRAME_ALLOCATOR before the PCP lock. Immutable after init;
/// (0,0) = no adopt range (an empty range never matches).
static ADOPT_LO: AtomicU64 = AtomicU64::new(0);
static ADOPT_HI: AtomicU64 = AtomicU64::new(0);

#[inline]
fn my_pcp() -> Option<&'static crate::sync::spinlock::SpinLock<Pcp>> {
    let cpu = crate::smp::current_cpu_id() as usize;
    if cpu < crate::smp::MAX_CPUS {
        Some(&PCPS[cpu])
    } else {
        None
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
    /// Exclusion ranges retained for carve-time decomposition
    /// (deferred segments must honor the same exclusions).
    exclude: &'static [(u64, u64)],
    /// Deferred RAM ranges [start,end) not yet decomposed (Ferrite
    /// deferred carving): large boots avoid touching every block up
    /// front; alloc carves <=64MiB chunks on miss.
    deferred: [(u64, u64); 128],
    ndeferred: usize,
    deferred_pages: u64,
    /// Placed PageMeta array range [start,end) in bytes: excluded
    /// from every decomposition path (eager and deferred carve)
    /// alongside the caller exclusions, retained for the
    /// allocator's lifetime (the array is never relocated).
    /// (0,0) until `init` places the array.
    meta_range: (u64, u64),
    /// DIAG: free tag applied to the next single-page `dealloc_pages`
    /// (one-shot; reset to OTHER when read). Lets callers that free a
    /// known frame class -- e.g. address-space teardown releasing page
    /// tables -- label the quarantine entry without changing the
    /// `FrameAllocator` trait. Unused in default builds.
    #[cfg(feature = "diag")]
    pub free_tag: u8,
}

/// Usable RAM decomposed eagerly at init up to this many pages
/// (512 MiB: covers the 256 MiB heap carve + early allocations);
/// remaining segments are deferred and carved on demand.
const DEFER_THRESHOLD_PAGES: u64 = 131_072;
/// On-demand carve chunk (Ferrite CARVE_CHUNK_PAGES = 64 MiB).
const CARVE_CHUNK_PAGES: u64 = 16_384;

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
            exclude: &[],
            deferred: [(0, 0); 128],
            ndeferred: 0,
            deferred_pages: 0,
            meta_range: (0, 0),
            #[cfg(feature = "diag")]
            free_tag: FREE_TAG_OTHER,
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
        // Mirror for pcp_free_one (see ADOPT_LO); immutable after init.
        let (alo, ahi) = adopt.unwrap_or((0, 0));
        ADOPT_LO.store(alo, core::sync::atomic::Ordering::Relaxed);
        ADOPT_HI.store(ahi, core::sync::atomic::Ordering::Relaxed);
        // ---- Dynamic PageMeta placement (Ferrite mm/frame.rs shape) ----
        // Must precede the RESERVED marking and every decomposition
        // below: both go through meta_of/meta_of_mut, which are
        // inert (None) until META/NPAGES are published here.
        let max_pfn = memory_map
            .iter()
            .map(|r| (r.start.as_u64() + r.length as u64) >> 12)
            .max()
            .unwrap_or(0) as usize;
        // Largest usable sub-range once the caller's exclusions
        // (initrd, kernel image, BootInfo/memory-map, live CR3
        // tables) are subtracted. Exclusion bounds are page-aligned
        // by the caller (lib.rs push_excl); align defensively so a
        // stray unaligned bound can never shrink the carve below a
        // page. The cursor scan tolerates overlapping/unsorted
        // exclusions without allocating (no heap exists yet).
        let mut best: (u64, u64) = (0, 0);
        for region in memory_map.iter() {
            if region.kind != MemoryRegionKind::Usable {
                continue;
            }
            let rstart = region.start.as_u64();
            let seg_start = rstart.div_ceil(PAGE_SIZE) * PAGE_SIZE;
            let seg_end = rstart.saturating_add(region.length as u64) & !(PAGE_SIZE - 1);
            let mut cur = seg_start;
            while cur < seg_end {
                let mut next = seg_end;
                let mut jump: u64 = 0;
                for &(es, ee) in exclude {
                    // Floor the start / ceil the end: the page-
                    // covering form, so an unaligned bound can only
                    // widen the exclusion. Empty ranges are skipped.
                    let es = es & !(PAGE_SIZE - 1);
                    let ee = ee.div_ceil(PAGE_SIZE) * PAGE_SIZE;
                    if ee <= es {
                        continue;
                    }
                    if cur >= es && cur < ee {
                        jump = jump.max(ee);
                    } else if es > cur && es < next {
                        next = es;
                    }
                }
                if jump > 0 {
                    cur = jump;
                    continue;
                }
                if next - cur > best.1 - best.0 {
                    best = (cur, next);
                }
                cur = next;
            }
        }
        let meta_size = core::mem::size_of::<PageMeta>() as u64;
        let largest = best.1 - best.0;
        // Size to actual RAM; cap at what the largest region fits
        // (frames >= NPAGES stay unguarded, exactly as frames
        // beyond the old static 8 GiB array did).
        //
        // Why no Ferrite-style phase 2 (`init_high` relocation):
        // Ferrite needs it because its boot page tables map only
        // RAM < 4 GiB (`LOW_LIMIT_PFN` in its mm/frame.rs), so its
        // phase-1 search space is low-only while a fitting high
        // region exists but is not yet mapped. DragOS has no such
        // mapping limit — the bootloader HHDM maps ALL RAM before
        // entry (AGENTS section 16.5) — so this single-phase
        // largest-sub-range search already finds any placement
        // inside one usable region's post-exclusion sub-ranges
        // (adjacent usable regions are not merged by the scan; a
        // phase 2 built on the same scan would not fix that
        // either). And in the capped case (above) a
        // relocation destination provably cannot exist: capped
        // means largest < want_pfn * meta_size = full meta bytes,
        // while any destination (contiguous, post-exclusion, HHDM
        // writable) would need a sub-range of at least full meta
        // bytes — larger than the largest there is. The only
        // escapes are segmented meta (rejected: `meta_of` would
        // need a segment lookup on every refcount op) or shrinking
        // `PageMeta` (the 8-byte pin above is the contract).
        // Simplicity wins: the cap above IS the explicit bound.
        let want_pfn = max_pfn as u64;
        let npages = want_pfn.min(largest / meta_size);
        if npages == 0 {
            panic!(
                "frame: no usable region fits the PageMeta array (needed {} bytes for {} pages, largest usable region {} bytes)",
                want_pfn.saturating_mul(meta_size),
                want_pfn,
                largest
            );
        }
        let meta_bytes = npages * meta_size;
        let meta_span = meta_bytes.div_ceil(PAGE_SIZE) * PAGE_SIZE;
        let meta_start = best.0;
        let meta_end = meta_start + meta_span;
        // SAFETY: meta_start..meta_end lies inside a page-aligned
        // Usable region (best has page-multiple length >= meta_span
        // by the cap above) and overlaps no exclusion (best is a
        // post-subtraction sub-range). The bootloader HHDM maps all
        // RAM before entry (AGENTS §16.5), so the HHDM alias is
        // writable now; init runs single-core before AP bring-up,
        // so no other agent can observe the array until
        // META/NPAGES publish below. Zero bytes install the
        // META_FREE=0/refcount-0 zero state.
        unsafe {
            core::ptr::write_bytes(
                (meta_start + shared::boot::boot_info::HHDM_BASE.0) as *mut u8,
                0,
                meta_bytes as usize,
            );
        }
        self.meta_range = (meta_start, meta_end);
        // SAFETY: single publication during single-core init (see
        // above); META is written before NPAGES so a concurrent
        // reader (none can exist yet) never sees a stale base with
        // a fresh count. addr_of_mut! avoids creating a reference
        // to the statics.
        unsafe {
            core::ptr::addr_of_mut!(META)
                .write((meta_start + shared::boot::boot_info::HHDM_BASE.0) as *mut PageMeta);
            core::ptr::addr_of_mut!(NPAGES).write(npages as usize);
        }
        // Mark every covered page RESERVED before decomposition so
        // free-block interiors never alias a FREE+order0 coalesce
        // probe (the memset above installed FREE=0/order=0). Pages
        // at/above NPAGES (capped placement) have no entry and are
        // skipped by meta_of_mut, as beyond the old 8 GiB array.
        for pfn in 0..max_pfn.min(npages as usize) {
            if let Some(m) = meta_of_mut(pfn) {
                m.flags.fetch_or(0x80, core::sync::atomic::Ordering::Relaxed);
                m.state.store(META_RESERVED, core::sync::atomic::Ordering::Relaxed);
            }
        }
        // Retain exclusions for carve-time decomposition (SAFETY:
        // the caller passes the 'static TABLE_EXCLUDE slice).
        self.exclude =
            unsafe { core::mem::transmute::<&[(u64, u64)], &'static [(u64, u64)]>(exclude) };
        // Decompose usable regions into aligned buddy blocks until
        // DEFER_THRESHOLD_PAGES cumulative pages; defer the rest
        // (carved on demand in alloc_pages).
        let mut decomposed: u64 = 0;
        for region in memory_map.iter() {
            if region.kind != MemoryRegionKind::Usable {
                continue;
            }
            let start = region.start.as_u64();
            let seg_start = start.div_ceil(PAGE_SIZE) * PAGE_SIZE;
            let seg_end = start.saturating_add(region.length as u64) & !(PAGE_SIZE - 1);
            if seg_end <= seg_start {
                continue;
            }
            if decomposed >= DEFER_THRESHOLD_PAGES && self.ndeferred < self.deferred.len() {
                let pages = (seg_end - seg_start) >> 12;
                self.deferred[self.ndeferred] = (seg_start, seg_end);
                self.ndeferred += 1;
                self.deferred_pages += pages;
                continue;
            }
            self.decompose_range(seg_start, seg_end, exclude);
            decomposed += (seg_end - seg_start) >> 12;
        }
        // Seed one <=64MiB chunk into the freelists (Ferrite init
        // parity) so early allocations hit hot lists even when the
        // eager 512MiB decompose above deferred everything. Goes
        // through carve_in_range → decompose_range(self.exclude),
        // so initrd/kernel/BootInfo/live-CR3 exclusions hold exactly
        // as in the eager path.
        if self.ndeferred > 0 {
            let _ = self.carve_in_range(0, u64::MAX >> 12);
        }
    }

    /// Decompose [start, end) into aligned buddy blocks honoring
    /// exclusion ranges (jump over, cap at their start) plus the
    /// dynamically placed PageMeta array range (`meta_range`, set by
    /// `init` before any decomposition; (0,0) = not placed yet).
    /// All decomposition paths (eager init, carve_one_chunk,
    /// carve_in_range) funnel through here, so the meta range can
    /// never enter the freelists.
    fn decompose_range(&mut self, start: u64, end: u64, exclude: &[(u64, u64)]) {
        let mut addr = start;
        while addr < end {
            let mut limit = end;
            let mut jumped = false;
            let (ms, me) = self.meta_range;
            if me > ms {
                if addr >= ms && addr < me {
                    addr = me.div_ceil(PAGE_SIZE) * PAGE_SIZE;
                    jumped = true;
                } else if ms > addr && ms < limit {
                    limit = ms;
                }
            }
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
            let by_align = if addr == 0 { u64::MAX } else { addr & addr.wrapping_neg() };
            let by_size = largest_pow2_le(remaining);
            let max_block = (PAGE_SIZE << MAX_ORDER) as u64;
            let size = by_align.min(by_size).min(max_block);
            let order = (size.trailing_zeros() - 12) as usize;
            self.push_block(addr, order);
            addr += size;
        }
    }

    /// Carve one chunk (<=64MiB) from the first deferred segment into
    /// the freelists. Returns false when nothing remains deferred.
    fn carve_one_chunk(&mut self) -> bool {
        if self.ndeferred == 0 {
            return false;
        }
        let (seg_start, seg_end) = self.deferred[0];
        let take_end = seg_end.min(seg_start + CARVE_CHUNK_PAGES * PAGE_SIZE);
        // Swap-remove the segment, re-defer the remainder.
        self.ndeferred -= 1;
        if take_end < seg_end {
            self.deferred.swap(0, self.ndeferred);
            self.deferred[self.ndeferred] = (take_end, seg_end);
            self.ndeferred += 1;
        } else {
            self.deferred.swap(0, self.ndeferred);
        }
        self.deferred_pages -= (take_end - seg_start) >> 12;
        let exclude = self.exclude;
        self.decompose_range(seg_start, take_end, exclude);
        true
    }

    /// Carve up to `CARVE_CHUNK_PAGES` (64MiB) from the first deferred
    /// segment overlapping `[min_pfn, max_pfn)` into the freelists
    /// (Ferrite `carve_in_range`, adapted to byte ranges + stored
    /// exclusions). The carved segment is replaced by its leftover
    /// pieces below/above the taken window; leftovers re-defer when
    /// a slot is free, else decompose eagerly (never lost, never
    /// counted deferred). Returns false when nothing overlaps.
    fn carve_in_range(&mut self, min_pfn: u64, max_pfn: u64) -> bool {
        let min_b = min_pfn.saturating_mul(PAGE_SIZE);
        let max_b = max_pfn.saturating_mul(PAGE_SIZE);
        for i in 0..self.ndeferred {
            let (s, e) = self.deferred[i];
            let lo = s.max(min_b);
            let hi = e.min(max_b);
            if lo >= hi {
                continue;
            }
            let take_hi = hi.min(lo + CARVE_CHUNK_PAGES * PAGE_SIZE);
            // Swap-remove entry i; account its pages out, then
            // re-add whichever leftover pieces re-defer.
            self.ndeferred -= 1;
            self.deferred[i] = self.deferred[self.ndeferred];
            self.deferred_pages -= (e - s) >> 12;
            let exclude = self.exclude;
            for &(ls, le) in &[(s, lo), (take_hi, e)] {
                if ls >= le {
                    continue;
                }
                if self.ndeferred < self.deferred.len() {
                    self.deferred[self.ndeferred] = (ls, le);
                    self.ndeferred += 1;
                    self.deferred_pages += (le - ls) >> 12;
                } else {
                    self.decompose_range(ls, le, exclude);
                }
            }
            self.decompose_range(lo, take_hi, exclude);
            return true;
        }
        false
    }

    /// Returns a reference to the memory map (for diagnostics).
    pub fn memory_map(&self) -> &'static [MemoryRegion] {
        self.memory_map
    }

    /// Returns total allocations and deallocations (for leak detection).
    pub fn alloc_stats(&self) -> (u64, u64) {
        (self.alloc_count, self.dealloc_count)
    }

    /// TEMP-DIAG (T6 OOM snapshot): at [buddy-empty], print the
    /// components of live memory so the leak total is computable
    /// once: buddy-live (alloc-dealloc), present user leaves summed
    /// over every live Process, vmalloc live data pages, PageMeta
    /// refcount histogram and slab heap bytes.
    /// leak = buddy_live - mapped - vmalloc - slab_pages (kernel stacks,
    /// page tables and other kernel allocs land in `leak` too; the
    /// histogram separates no-owner from mapped-without-owner).
    /// try_lock only -- may run with FRAME_ALLOCATOR held, so it must
    /// never block. Delete after the FF audit.
    ///
    /// Runs with FRAME_ALLOCATOR held, so its cost is bounded by the
    /// fixed budgets below. It is invoked log-spaced from
    /// `alloc_buddy_count` (see `OOM_DIAG_EVENTS`), never once per
    /// failed allocation: a per-page retry loop under one FRAME hold
    /// would otherwise repeat the whole scan thousands of times.
    fn oom_snapshot(&self) {
        let buddy_live = self.alloc_count.saturating_sub(self.dealloc_count);
        let mut mapped = 0u64;
        let mut tables = 0u64;
        let mut stacks = 0u64;
        let mut procs = 0u64;
        let mut busy = false;
        // Walk budget for the OOM snapshot (reads, ~512 per PT). 8M was
        // exactly consumed on chromium-sized address spaces, making
        // `mapped` a lower bound; 64M reaches ~125k PTs (~64M present
        // pages) so the count is exact in practice. Paid once, at OOM.
        let mut budget = 64_000_000u64;
        match crate::tasks::PROCESS_TABLE.try_lock() {
            Some(table) => {
                for (_pid, p) in table.iter() {
                    if budget == 0 {
                        break;
                    }
                    match p.try_lock() {
                        Some(g) => {
                            let (m, tb) = count_user_present_pages(g.cr3.0, &mut budget);
                            mapped += m;
                            tables += tb;
                            // 68 KiB kernel stack per live thread (the
                            // stack mapping itself owns one buddy frame
                            // per page).
                            stacks += g.threads.len() as u64 * 17;
                            procs += 1;
                        }
                        None => busy = true,
                    }
                }
            }
            None => busy = true,
        }
        let (vpages, vranges) = match crate::memory::vmalloc::diag_live_pages() {
            Some((p, n)) => (p as u64, n as u64),
            None => {
                busy = true;
                (0, 0)
            }
        };
        let slab_bytes = crate::memory::slab::heap_used();
        let slab_pages = slab_bytes.div_ceil(4096);
        let (mut rc0, mut rc1, mut rc2, mut rcn) = (0u64, 0u64, 0u64, 0u64);
        // rc1 split by PCP residency: a cached-but-free page is not a leak.
        let (mut rc1_pcp, mut rc1_owned) = (0u64, 0u64);
        let (mut mfree, mut mres) = (0u64, 0u64);
        // TEMP-DIAG (OOM owner attribution): rc1_owned pages bucketed by
        // the LAST put's category stamp (META_PUT_*), exact per page.
        // none = never put since allocation (allocated at rc1, leaked).
        #[cfg(feature = "diag")]
        let (mut rc1_last_as, mut rc1_last_cache, mut rc1_last_other, mut rc1_last_none) =
            (0u64, 0u64, 0u64, 0u64);
        let mut pfn = 0usize;
        while let Some(m) = meta_of(pfn) {
            match m.state.load(core::sync::atomic::Ordering::Relaxed) {
                META_ALLOC => {
                    let rc = m.refcount.load(core::sync::atomic::Ordering::Relaxed);
                    match rc {
                        0 => rc0 += 1,
                        1 => {
                            rc1 += 1;
                            if m.in_pcp.load(core::sync::atomic::Ordering::Relaxed) != 0 {
                                rc1_pcp += 1;
                            } else {
                                rc1_owned += 1;
                                #[cfg(feature = "diag")]
                                match (m.flags.load(core::sync::atomic::Ordering::Relaxed)
                                    & META_PUT_MASK)
                                    >> META_PUT_SHIFT
                                {
                                    1 => rc1_last_as += 1,
                                    2 => rc1_last_cache += 1,
                                    3 => rc1_last_other += 1,
                                    _ => rc1_last_none += 1,
                                }
                            }
                        }
                        2 => rc2 += 1,
                        _ => rcn += 1,
                    }
                }
                META_FREE => mfree += 1,
                _ => mres += 1,
            }
            pfn += 1;
        }
        let leak = buddy_live.saturating_sub(mapped + vpages + slab_pages);
        let leak2 = leak.saturating_sub(tables + stacks);
        crate::dprintln!(
            "[oom-snap] buddy_live={} alloc={} dealloc={} mapped={} tables={} stacks={} procs={} vmalloc_pages={} vmalloc_ranges={} slab_bytes={} slab_pages={} leak={} leak_nostacktable={} busy={} meta_alloc rc0={} rc1={} rc1_pcp={} rc1_owned={} rc2={} rcN={} meta_free={} meta_reserved={}",
            buddy_live,
            self.alloc_count,
            self.dealloc_count,
            mapped,
            tables,
            stacks,
            procs,
            vpages,
            vranges,
            slab_bytes,
            slab_pages,
            leak,
            leak2,
            busy,
            rc0,
            rc1,
            rc1_pcp,
            rc1_owned,
            rc2,
            rcn,
            mfree,
            mres
        );
        #[cfg(feature = "diag")]
        {
            let (ev_as, ev_cache, ev_other) = rc1_after_put_stats();
            let (dso_len, dso_rc1, dso_pinned, dso_f2k, dso_busy) = dso_snapshot();
            let (
                vpages_by_tag,
                vranges_by_tag,
                vmax_pages,
                vmax_tag,
                vmax_va,
                vmax_tick,
                vmalloc_busy,
            ) = match crate::memory::vmalloc::diag_live_hist() {
                Some(h) => (
                    h.pages,
                    h.ranges,
                    h.max_pages,
                    h.max_tag,
                    h.max_va,
                    h.max_tick,
                    false,
                ),
                None => (
                    [0u64; crate::memory::vmalloc::VMALLOC_TAG_KINDS],
                    [0u64; crate::memory::vmalloc::VMALLOC_TAG_KINDS],
                    0,
                    crate::memory::vmalloc::VmallocTag::Other,
                    0,
                    0,
                    true,
                ),
            };
            use crate::memory::vmalloc::VmallocTag as T;
            // R2/R3 (artifacts/heap-oom-rca §5): the AS ledger and the
            // permanent slab carve. All readers are try_lock or atomics
            // (this runs with FRAME_ALLOCATOR held); a failed try_lock
            // reports its length as 0 with queues_busy=true, never blocks.
            let (dd, dw, dcp, rw) = crate::memory::space::deferred_lengths();
            let queues_busy = dd.is_none() || dw.is_none() || dcp.is_none() || rw.is_none();
            let (as_created, as_destroyed) = crate::memory::space::as_created_destroyed();
            crate::dprintln!(
                "[oom-snap-owners] rc1_last_put as={} cache={} other={} none={} | rc1_put_events as={} cache={} other={} | dso entries={} rc1={} pinned={} frame_to_key={} busy={} | vmalloc_pages_by_tag PageTable={} HeapBlock={} ExecScratch={} Other={} | vmalloc_ranges_by_tag {} {} {} {} | vmalloc_largest va={:#x} tag={:?} pages={} tick={} busy={} | slab_carved_pages={} deferred_destroy={} deferred_writeback={} deferred_cache_puts={} retire_watch={} queues_busy={} as_created={} as_destroyed={} as_live={}",
                rc1_last_as,
                rc1_last_cache,
                rc1_last_other,
                rc1_last_none,
                ev_as,
                ev_cache,
                ev_other,
                dso_len,
                dso_rc1,
                dso_pinned,
                dso_f2k,
                dso_busy,
                vpages_by_tag[T::PageTable as usize],
                vpages_by_tag[T::HeapBlock as usize],
                vpages_by_tag[T::ExecScratch as usize],
                vpages_by_tag[T::Other as usize],
                vranges_by_tag[T::PageTable as usize],
                vranges_by_tag[T::HeapBlock as usize],
                vranges_by_tag[T::ExecScratch as usize],
                vranges_by_tag[T::Other as usize],
                vmax_va,
                vmax_tag,
                vmax_pages,
                vmax_tick,
                vmalloc_busy,
                crate::memory::slab::diag_carved_pages(),
                dd.unwrap_or(0),
                dw.unwrap_or(0),
                dcp.unwrap_or(0),
                rw.unwrap_or(0),
                queues_busy,
                as_created,
                as_destroyed,
                as_created.saturating_sub(as_destroyed)
            );
        }
    }

    /// Number of blocks currently on the free lists.
    pub fn free_count(&self) -> usize {
        self.free_blocks as usize
    }

    pub fn free_frames(&self) -> u64 {
        let mut total = self.deferred_pages;
        for o in 0..=MAX_ORDER {
            total += self.counts[o] << o;
        }
        // PCP-resident pages are free-but-cached: already removed
        // from the buddy counts above, so add the atomic mirror
        // (locking a PCP here would nest it under FRAME_ALLOCATOR,
        // which the two-phase discipline forbids).
        total += PCP_CACHED_PAGES.load(core::sync::atomic::Ordering::Relaxed);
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

    /// Read-only coalesce probe: is `target` a free block head at
    /// exactly `order`? (Same meta test remove_block applies.)
    fn block_is_free(&self, target: u64, order: usize) -> bool {
        match meta_of((target >> 12) as usize) {
            Some(m) => {
                m.state.load(core::sync::atomic::Ordering::Relaxed) == META_FREE
                    && m.order == order as u8
            }
            None => false,
        }
    }

    /// Take one free block of `target` order (search + deferred
    /// carve + split, parking buddies). Marks nothing and counts
    /// nothing: callers mark via mark_alloc_range and account
    /// alloc_count themselves. Caller holds FRAME_ALLOCATOR.
    fn take_block(&mut self, target: usize) -> Option<u64> {
        debug_assert!(target <= MAX_ORDER);
        let mut order = target;
        loop {
            while order <= MAX_ORDER && self.counts[order] == 0 {
                order += 1;
            }
            if order <= MAX_ORDER {
                break;
            }
            // Deferred carving (Ferrite): refill freelists from
            // deferred RAM and retry the search.
            if !self.carve_one_chunk() {
                return None;
            }
            order = target;
        }
        let addr = self.pop_block(order);
        // Split down to the target order, parking buddies on their lists.
        while order > target {
            order -= 1;
            let buddy = addr + ((PAGE_SIZE as u64) << order);
            self.push_block(buddy, order);
        }
        Some(addr)
    }

    /// Assemble a 2^(MAX_ORDER+1)-page run from one aligned pair of
    /// free max-order buddies (the 256MiB heap carve under
    /// MAX_ORDER=15). Both blocks are removed only after both pass
    /// the free probe; retries after deferred carving. Caller
    /// holds FRAME_ALLOCATOR.
    fn take_pair(&mut self) -> Option<u64> {
        let chunk = (PAGE_SIZE as u64) << MAX_ORDER;
        loop {
            let mut cur = self.heads[MAX_ORDER];
            while cur != NONE {
                let next = self.get_word(cur, 0);
                let buddy = cur ^ chunk;
                if buddy != NONE
                    && self.block_is_free(buddy, MAX_ORDER)
                    && self.block_is_free(cur, MAX_ORDER)
                {
                    let ok_a = self.remove_block(cur, MAX_ORDER);
                    let ok_b = ok_a && self.remove_block(buddy, MAX_ORDER);
                    debug_assert!(ok_a && ok_b, "take_pair: probed block vanished");
                    return Some(cur.min(buddy));
                }
                cur = next;
            }
            if !self.carve_one_chunk() {
                return None;
            }
        }
    }

    /// Mark `count` pages at `addr` ALLOC with `refcount`/`in_pcp`,
    /// panicking on an already-ALLOC page (DOUBLE ALLOC guard: a
    /// live buddy block or a PCP-resident frame can never be handed
    /// out twice). Caller holds FRAME_ALLOCATOR.
    fn mark_alloc_range(&mut self, addr: u64, count: u64, refcount: u32, in_pcp: bool) {
        for i in 0..count {
            let pfn = ((addr >> 12) + i) as usize;
            if let Some(m) = meta_of_mut(pfn) {
                m.flags.fetch_or(0x80, core::sync::atomic::Ordering::Relaxed);
                if m.state.load(core::sync::atomic::Ordering::Relaxed) == META_ALLOC {
                    panic!("BUDDY DOUBLE ALLOC addr={:#x} page={}", addr, i);
                }
                m.state.store(META_ALLOC, core::sync::atomic::Ordering::Relaxed);
                m.refcount
                    .store(refcount, core::sync::atomic::Ordering::Relaxed);
                m.in_pcp.store(
                    if in_pcp { 1 } else { 0 },
                    core::sync::atomic::Ordering::Relaxed,
                );
                // Fresh ownership: never inherit a stale
                // DEVICE_OWNED mark from a previous device life.
                m.flags.fetch_and(0x80, core::sync::atomic::Ordering::Relaxed);
            }
        }
    }

    /// Coalesce `addr` (a block at `order` whose pages are already
    /// marked non-ALLOC) with free buddies and push it. Caller
    /// holds FRAME_ALLOCATOR.
    fn free_block_uncounted(&mut self, addr: u64, order: usize) {
        let mut addr = addr;
        let mut order = order;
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

    /// Return the aligned run `[start, end)` to the buddy as
    /// maximal aligned blocks (tail of alloc_contig_individual).
    /// Pages must already be non-ALLOC (RESERVED interiors from the
    /// split that produced the run, or an unmarked tail).
    fn free_run_uncounted(&mut self, start: u64, end: u64) {
        let mut p = start;
        while p < end {
            let remaining = end - p;
            let by_align = if p == 0 {
                u64::MAX
            } else {
                p & p.wrapping_neg()
            };
            let by_size = largest_pow2_le(remaining);
            let max_block = (PAGE_SIZE << MAX_ORDER) as u64;
            let size = by_align.min(by_size).min(max_block);
            let order = (size.trailing_zeros() - 12) as usize;
            self.free_block_uncounted(p, order);
            p += size;
        }
    }

    /// Buddy alloc of `count` pages with refcount 1 (trait core):
    /// pow2 buddy block up to 2^MAX_ORDER pages, plus one aligned
    /// max-order pair above that (preserves the pre-MAX_ORDER=15
    /// 65536-page ceiling: heap carve). Caller holds FRAME_ALLOCATOR.
    fn alloc_buddy_count(&mut self, count: usize) -> Result<PhysAddr, AllocError> {
        if count == 0 {
            return Err(AllocError::OutOfMemory);
        }
        if let Some(order) = order_for_pages(count) {
            let addr = match self.take_block(order) {
                Some(a) => a,
                None => {
                    // TEMP-DIAG (chromium exec buddy-empty): dump
                    // freelist counts at exhaustion -- LOG-SPACED.
                    //
                    // This runs with FRAME_ALLOCATOR held. A long
                    // FRAME holder that retries per page (e.g.
                    // sys_mmap/sys_brk -> map_demand_range over a
                    // large range with the buddy empty) used to run
                    // the full [buddy-empty] print + oom_snapshot
                    // (PageMeta scan, up to 8M page-table reads,
                    // dprintln) for EVERY page, turning an O(range)
                    // hold into O(range * NPAGES) and starving every
                    // peer on FRAME past its 2B-spin deadlock budget.
                    // Keep the first dump (n == 0) and then one per
                    // doubling: O(log failures), so the diagnostic
                    // stays useful while the hold no longer grows
                    // with the retry count.
                    let n = OOM_DIAG_EVENTS
                        .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                    if n == 0 || n.is_power_of_two() {
                        crate::dprintln!(
                            "[buddy-empty] count={} alloc_count={} dealloc_count={} deferred_pages={} ndeferred={} counts={:?} oom_events={}",
                            count, self.alloc_count, self.dealloc_count, self.deferred_pages, self.ndeferred, self.counts, n
                        );
                        // TEMP-DIAG (T6): name where the live pages went.
                        self.oom_snapshot();
                        // TEMP-DIAG (R3): slab carve occupancy. Carved
                        // pages are never returned (AGENTS.md §16.10), so
                        // they are a permanent buddy sink that the
                        // [oom-snap] slab_pages (live bytes only) cannot
                        // see. Atomics only -- safe under FRAME_ALLOCATOR.
                        #[cfg(feature = "diag")]
                        crate::memory::slab::diag_slab_stats();
                    }
                    return Err(AllocError::OutOfMemory);
                }
            };
            self.alloc_count += count as u64;
            self.mark_alloc_range(addr, count as u64, 1, false);
            return Ok(PhysAddr(addr));
        }
        if count > (1usize << (MAX_ORDER + 1)) {
            return Err(AllocError::OutOfMemory);
        }
        // Pair assembly audit: alloc_count/dealloc_count track
        // caller-visible `count` pages only; for count < 2^16 the
        // unmarked tail stays RESERVED (wasted, not lost) until the
        // matching dealloc pair path returns both MAX_ORDER chunks.
        // free_blocks stays balanced: take_pair's two remove_blocks
        // decrement exactly what the two free_block_uncounted pushes
        // (plus any coalesce removals) restore.
        let addr = match self.take_pair() {
            Some(a) => a,
            None => {
                crate::dprintln!(
                    "[frame] pair assembly failed: no aligned MAX_ORDER pair (2x{} pages) for count={} pages",
                    1usize << MAX_ORDER,
                    count
                );
                return Err(AllocError::OutOfMemory);
            }
        };
        self.alloc_count += count as u64;
        self.mark_alloc_range(addr, count as u64, 1, false);
        Ok(PhysAddr(addr))
    }

    /// Raw in-range search: find a free block of order >= `order`
    /// holding an aligned `order` sub-block inside
    /// `[min_pfn, max_pfn)`, split it down to that sub-block
    /// (parking the rest), and return its physical address.
    /// Caller holds FRAME_ALLOCATOR.
    fn alloc_in_range_raw(
        &mut self,
        order: usize,
        min_pfn: u64,
        max_pfn: u64,
    ) -> Option<u64> {
        if order > MAX_ORDER {
            return None;
        }
        let want = 1u64 << order;
        if min_pfn.checked_add(want).is_none_or(|e| e > max_pfn) {
            return None;
        }
        for o in order..=MAX_ORDER {
            let block_pages = 1u64 << o;
            let mut cur = self.heads[o];
            while cur != NONE {
                let next = self.get_word(cur, 0);
                let cur_pfn = cur >> 12;
                let lo = cur_pfn.max(min_pfn.div_ceil(want) * want);
                let hi = (cur_pfn + block_pages).min(max_pfn);
                if lo + want <= hi {
                    if !self.remove_block(cur, o) {
                        cur = next;
                        continue;
                    }
                    // Split down to the sub-block starting at lo,
                    // parking every sibling half (Ferrite descent).
                    let mut b_pfn = cur_pfn;
                    let mut b_ord = o;
                    while b_ord > order {
                        b_ord -= 1;
                        let half = 1u64 << b_ord;
                        if lo >= b_pfn + half {
                            self.push_block(b_pfn << 12, b_ord);
                            b_pfn += half;
                        } else {
                            self.push_block((b_pfn + half) << 12, b_ord);
                        }
                    }
                    debug_assert_eq!(b_pfn, lo);
                    return Some(lo << 12);
                }
                cur = next;
            }
        }
        None
    }

    /// Allocate 2^`order` contiguous pages (refcount 1 each) with
    /// the whole block inside `[min_pfn, max_pfn)` (Ferrite
    /// `alloc_pages_in_range`): carves deferred RAM inside the
    /// range on a miss. Caller holds FRAME_ALLOCATOR (inherent API;
    /// never takes a PCP lock).
    pub fn alloc_in_range(
        &mut self,
        order: usize,
        min_pfn: u64,
        max_pfn: u64,
    ) -> Result<PhysAddr, AllocError> {
        loop {
            if let Some(addr) = self.alloc_in_range_raw(order, min_pfn, max_pfn) {
                self.alloc_count += 1u64 << order;
                self.mark_alloc_range(addr, 1u64 << order, 1, false);
                return Ok(PhysAddr(addr));
            }
            if !self.carve_in_range(min_pfn, max_pfn) {
                return Err(AllocError::OutOfMemory);
            }
        }
    }

    /// Allocate one zeroed page (refcount 1). Caller holds
    /// FRAME_ALLOCATOR (inherent API; never takes a PCP lock).
    pub fn alloc_zeroed(&mut self) -> Result<PhysAddr, AllocError> {
        let addr = self.take_block(0).ok_or(AllocError::OutOfMemory)?;
        self.alloc_count += 1;
        self.mark_alloc_range(addr, 1, 1, false);
        // SAFETY: HHDM maps all RAM (AGENTS §16.5); a freshly
        // buddy-allocated frame is unshared and ours to zero.
        unsafe {
            core::ptr::write_bytes(
                (addr + shared::boot::boot_info::HHDM_BASE.0) as *mut u8,
                0,
                PAGE_SIZE as usize,
            );
        }
        Ok(PhysAddr(addr))
    }

    /// Allocate `count` physically contiguous pages, each with its
    /// own refcount 1 (Ferrite `alloc_contig_individual`): rounds
    /// up to a pow2 buddy block (or a max-order pair above
    /// 2^MAX_ORDER), marks only the first `count` pages, and
    /// returns the tail to the buddy immediately. Caller holds
    /// FRAME_ALLOCATOR (inherent API; never takes a PCP lock).
    pub fn alloc_contig_individual(
        &mut self,
        count: usize,
    ) -> Result<PhysAddr, AllocError> {
        if count == 0 || count > (1usize << (MAX_ORDER + 1)) {
            return Err(AllocError::OutOfMemory);
        }
        let order = count.next_power_of_two().trailing_zeros() as usize;
        let total = 1usize << order;
        let addr = if order <= MAX_ORDER {
            self.take_block(order).ok_or(AllocError::OutOfMemory)?
        } else {
            match self.take_pair() {
                Some(a) => a,
                None => {
                    crate::dprintln!(
                        "[frame] pair assembly failed: no aligned MAX_ORDER pair (2x{} pages) for count={} pages",
                        1usize << MAX_ORDER,
                        count
                    );
                    return Err(AllocError::OutOfMemory);
                }
            }
        };
        self.alloc_count += count as u64;
        self.mark_alloc_range(addr, count as u64, 1, false);
        if count < total {
            let tail_start = addr + (count as u64) * (PAGE_SIZE as u64);
            let tail_end = addr + (total as u64) * (PAGE_SIZE as u64);
            self.free_run_uncounted(tail_start, tail_end);
        }
        Ok(PhysAddr(addr))
    }

    /// Return one PCP-drained page to the buddy: clear residency
    /// and mark RESERVED/refcount 0, then coalesce+push. The PCP
    /// caller already validated the page under the PCP lock and has
    /// released it: this runs under FRAME_ALLOCATOR with no PCP held
    /// (two-phase drain, no PCP/FRAME nesting).
    fn buddy_drain_one(&mut self, addr: u64) {
        if let Some(m) = meta_of_mut((addr >> 12) as usize) {
            m.state.store(META_RESERVED, core::sync::atomic::Ordering::Relaxed);
            m.refcount.store(0, core::sync::atomic::Ordering::Relaxed);
            m.in_pcp.store(0, core::sync::atomic::Ordering::Relaxed);
        }
        self.free_block_uncounted(addr, 0);
    }

    /// Return one huge-PCP-drained order-9 block to the buddy:
    /// clear residency on all 512 pages (RESERVED/refcount 0),
    /// then coalesce+push at order 9. The PCP caller already
    /// validated the block under the PCP lock and has released it:
    /// this runs under FRAME_ALLOCATOR with no PCP held (two-phase
    /// drain, no PCP/FRAME nesting).
    fn buddy_drain_huge(&mut self, addr: u64) {
        for i in 0..PCP_HUGE_PAGES as u64 {
            if let Some(m) = meta_of_mut(((addr >> 12) + i) as usize) {
                m.state.store(META_RESERVED, core::sync::atomic::Ordering::Relaxed);
                m.refcount.store(0, core::sync::atomic::Ordering::Relaxed);
                m.in_pcp.store(0, core::sync::atomic::Ordering::Relaxed);
            }
        }
        self.free_block_uncounted(addr, PCP_HUGE_ORDER);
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

/// Non-preemptible section for buddy alloc/free: the tick returns
/// the live frame unchanged while `no_preempt > 0`, so a holder
/// cannot be scheduled out mid-section. This kills the
/// holder-starvation class (preemptible RawSpinLock holder
/// preempted inside a short section, then starved behind fresh
/// EEVDF-eligible threads while waiters burn their budget --
/// ffh_v38/53 FRAME deadlocks) without tier-1 cli semantics
/// (which wedge on PF reentry inside sections). Sections must
/// never park or fault-demand; audited: HHDM meta touches only.
pub(crate) struct FrameNoPreempt;
impl FrameNoPreempt {
    pub(crate) fn new() -> Self {
        crate::smp::with_cpu_state(|st| st.no_preempt += 1);
        FrameNoPreempt
    }
}
impl Drop for FrameNoPreempt {
    fn drop(&mut self) {
        crate::smp::with_cpu_state(|st| st.no_preempt -= 1);
    }
}

impl FrameAllocator for BootInfoFrameAllocator {
    // NOTE: trait calls arrive with FRAME_ALLOCATOR already held
    // (LockedFrameAllocator or a direct FRAME_ALLOCATOR guard), so
    // these stay buddy-only and NEVER touch a PCP lock — single-page
    // PCP traffic is intercepted in LockedFrameAllocator before it
    // takes FRAME_ALLOCATOR (see pcp_alloc_one/pcp_free_one).
    fn alloc_pages(&mut self, count: usize, _align: u64) -> Result<PhysAddr, AllocError> {
        let _np = FrameNoPreempt::new();
        // _align ignored (as before): buddy blocks are naturally
        // aligned to their size, which covers page alignment.
        self.alloc_buddy_count(count)
    }

    fn dealloc_pages(&mut self, addr: PhysAddr, pages: usize) {
        let _np = FrameNoPreempt::new();
        // DIAG: one-shot tag for the quarantine entry (see `free_tag`).
        #[cfg(feature = "diag")]
        let qtag = core::mem::replace(&mut self.free_tag, FREE_TAG_OTHER);
        // Absurd-count guard: alloc side caps at the MAX_ORDER pair
        // (2^(MAX_ORDER+1) pages); a larger free means a corrupt
        // Layout/size reached us (stack smash class) -- looping over
        // it would hold FRAME_ALLOCATOR for minutes (v100+ FF wedge
        // shape: phase never advances, waiters deadlock-panic).
        if pages > (1usize << (MAX_ORDER + 1)) {
            panic!(
                "dealloc_pages absurd pages={} addr={:#x}",
                pages,
                addr.as_u64()
            );
        }
        // TEMP-DIAG (dealloc phase): see DEALLOC_PHASE decl.
        // Gated under `diag`: these are ~6 atomic stores per dealloc.
        #[cfg(feature = "diag")]
        let dph = (crate::smp::current_cpu_id() as usize).min(7);
        #[cfg(feature = "diag")]
        {
            DEALLOC_PHASE[dph].store(1, core::sync::atomic::Ordering::Relaxed);
            DEALLOC_IDX[dph].store(0, core::sync::atomic::Ordering::Relaxed);
            DEALLOC_PAGES[dph].store(pages as u32, core::sync::atomic::Ordering::Relaxed);
        }
        self.dealloc_count += pages as u64;
        for i in 0..pages as u64 {
            #[cfg(feature = "diag")]
            DEALLOC_IDX[dph].store(i as u32, core::sync::atomic::Ordering::Relaxed);
            let pfn = ((addr.as_u64() >> 12) + i) as usize;
            if let Some(m) = meta_of_mut(pfn) {
                m.flags.fetch_or(0x80, core::sync::atomic::Ordering::Relaxed);
                // Claim residency FIRST (0 -> 1), single-winner vs a
                // concurrent pcp_free_one/pcp_free_huge on a peer CPU
                // (those take only their PCP lock, never FRAME). The
                // old read-only check raced the PCP-side CAS: a
                // duplicate free could pass this check, lose/time-win
                // ambiguously, and alias the frame into BOTH the
                // buddy freelist and a PCP list (double handout ->
                // alloc_zeroed over a live kernel stack, ffh_v15).
                // Loser panics loudly instead. A PCP-popped page has
                // in_pcp=0, so legit mixed pairing (wrapper alloc /
                // direct free) is unaffected. Claim released below
                // (in_pcp=0 store) before free_block_uncounted pushes
                // the block; a duplicate racing that gap then hits
                // the state!=ALLOC adopt check and panics.
                if m.in_pcp
                    .compare_exchange(
                        0,
                        1,
                        core::sync::atomic::Ordering::AcqRel,
                        core::sync::atomic::Ordering::Relaxed,
                    )
                    .is_err()
                {
                    panic!(
                        "BUDDY DOUBLE FREE (in-pcp) addr={:#x} page={}",
                        addr.as_u64(),
                        i
                    );
                }
                #[cfg(feature = "diag")]
                DEALLOC_PHASE[dph].store(2, core::sync::atomic::Ordering::Relaxed);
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
                #[cfg(feature = "diag")]
                DEALLOC_PHASE[dph].store(3, core::sync::atomic::Ordering::Relaxed);
                // DIAG quarantine: a single 4 KiB frame is poisoned and held
                // instead of buddy-freed. Keep the residency claim
                // (in_pcp=1) and the ALLOC state -- the exact PCP-resident
                // shape -- so put_page still sees no live reference to drop
                // and the double-free guards still see the claim. Any frame
                // evicted from a full quarantine is released to the buddy
                // right here because this FRAME guard is already held
                // (FRAME -> QUARANTINE is the only nesting; the quarantine
                // lock never takes FRAME).
                #[cfg(feature = "diag")]
                {
                    if pages == 1 {
                        m.state.store(META_ALLOC, core::sync::atomic::Ordering::Relaxed);
                        m.refcount.store(0, core::sync::atomic::Ordering::Relaxed);
                        if let Some((evicted, etag)) = quarantine_push(pfn as u64, qtag) {
                            verify_quarantine_poison(evicted, etag);
                            self.buddy_drain_one(evicted << 12);
                        }
                        DEALLOC_PHASE[dph].store(5, core::sync::atomic::Ordering::Relaxed);
                        return;
                    }
                }
                m.state.store(META_RESERVED, core::sync::atomic::Ordering::Relaxed);
                m.refcount.store(0, core::sync::atomic::Ordering::Relaxed);
                // Release the claim (see above); state/rc already
                // final, so a racing duplicate free panics on the
                // adopt check rather than aliasing.
                m.in_pcp.store(0, core::sync::atomic::Ordering::Relaxed);
            }
        }
        #[cfg(feature = "diag")]
        DEALLOC_PHASE[dph].store(4, core::sync::atomic::Ordering::Relaxed);
        match order_for_pages(pages) {
            Some(order) => self.free_block_uncounted(addr.as_u64(), order),
            None if pages > (1usize << MAX_ORDER) && pages <= (1usize << (MAX_ORDER + 1)) => {
                // Max-order pair assembly (alloc_buddy_count):
                // return both chunks; capping at MAX_ORDER keeps
                // them as two max blocks on the lists.
                let chunk = (PAGE_SIZE as u64) << MAX_ORDER;
                self.free_block_uncounted(addr.as_u64(), MAX_ORDER);
                self.free_block_uncounted(addr.as_u64() + chunk, MAX_ORDER);
            }
            None => {}
        }
        #[cfg(feature = "diag")]
        DEALLOC_PHASE[dph].store(5, core::sync::atomic::Ordering::Relaxed);
    }
}

// ---- PCP entry points (called WITHOUT FRAME_ALLOCATOR held) ----
//
// Contract mirrors dealloc_pages/alloc_pages for one page:
// alloc returns a frame with state=ALLOC/refcount=1; free accepts
// refcount 0 (already put_page'd to zero by teardown) or 1 (sole
// owner ref returned), panics on refcount > 1, on a PCP-resident
// frame (double free), or on a non-ALLOC frame outside the initrd
// adopt range. Beyond PageMeta coverage (8GiB) frames fall back to
// the buddy trait path, unguarded exactly as before.
//
// Two-phase shape (see the LOCK DISCIPLINE note above): the PCP guard
// is released before FRAME_ALLOCATOR is taken, and the staged batch
// keeps the PCP-resident marks until it is pushed or drained.

/// Pop one cached order-0 frame (caller holds the PCP lock; list
/// non-empty). Hands out the sole owner reference: state stays
/// ALLOC, refcount=1 stored BEFORE in_pcp=0 so no observer sees the
/// transient refcount=0/in_pcp=0 window.
fn pcp_pop_one(p: &mut Pcp) -> u64 {
    p.n -= 1;
    let addr = p.pfns[p.n];
    PCP_CACHED_PAGES.fetch_sub(1, core::sync::atomic::Ordering::Relaxed);
    if let Some(m) = meta_of((addr >> 12) as usize) {
        // TEMP-DIAG (pcp-pop-bad): a healthy PCP entry is ALLOC /
        // rc=0 / in_pcp=1. Anything else means the list is corrupt
        // (duplicate entry handed out twice, or frame freed via
        // buddy while listed) -- the pop path bypasses
        // mark_alloc_range's DOUBLE ALLOC panic, so check here.
        // Delete after the FF stack-zeroing audit.
        {
            let st = m.state.load(core::sync::atomic::Ordering::Relaxed);
            let rc = m.refcount.load(core::sync::atomic::Ordering::Relaxed);
            let pc = m.in_pcp.load(core::sync::atomic::Ordering::Relaxed);
            if st != META_ALLOC || rc != 0 || pc != 1 {
                static N: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                if N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 8 {
                    crate::dprintln!(
                        "[pcp-pop-bad] addr={:#x} state={} rc={} in_pcp={}",
                        addr, st, rc, pc
                    );
                }
            }
        }
        // State stays ALLOC; hand out the sole owner reference.
        // The pop runs under THIS CPU's PCP lock, which serialize
        // it against free-to-this-PCP; a free of the handed-out
        // frame to ANOTHER CPU's PCP requires an upstream ownership
        // hand-off, never a bare race. Store refcount=1 BEFORE
        // clearing in_pcp so no observer (put_page on a peer CPU)
        // can see the transient refcount=0/in_pcp=0 window.
        m.refcount.store(1, core::sync::atomic::Ordering::Relaxed);
        m.in_pcp.store(0, core::sync::atomic::Ordering::Relaxed);
    }
    addr
}

/// Pop one cached order-9 block (caller holds the PCP lock; list
/// non-empty). Per page: same refcount-before-in_pcp argument as
/// `pcp_pop_one`.
fn pcp_pop_huge(p: &mut Pcp) -> u64 {
    p.nhuge -= 1;
    let addr = p.huge[p.nhuge];
    PCP_CACHED_PAGES.fetch_sub(PCP_HUGE_PAGES as u64, core::sync::atomic::Ordering::Relaxed);
    // Hand out the sole owner reference on every page. State stays
    // ALLOC; store refcount=1 BEFORE clearing in_pcp per page so
    // no observer (put_page on a peer CPU) can see the transient
    // refcount=0/in_pcp=0 window (same argument as pcp_alloc_one).
    for i in 0..PCP_HUGE_PAGES as u64 {
        if let Some(m) = meta_of(((addr >> 12) + i) as usize) {
            m.refcount.store(1, core::sync::atomic::Ordering::Relaxed);
            m.in_pcp.store(0, core::sync::atomic::Ordering::Relaxed);
        }
    }
    addr
}

/// Return a staged batch of order-0 frames to the buddy. Every frame is
/// still in_pcp=1/state=ALLOC/refcount=0 (the PCP-resident state), so a
/// concurrent duplicate free still loses the in_pcp claim and panics
/// while `put_page` ignores them. Takes FRAME_ALLOCATOR, so the caller
/// must hold NO PCP lock (that is the whole point of staging).
fn drain_order0_to_buddy(list: &[u64]) {
    if list.is_empty() {
        return;
    }
    let mut b = crate::memory::FRAME_ALLOCATOR.lock();
    let _np = FrameNoPreempt::new();
    for &a in list {
        b.buddy_drain_one(a);
    }
    b.dealloc_count += list.len() as u64;
    PCP_CACHED_PAGES.fetch_sub(list.len() as u64, core::sync::atomic::Ordering::Relaxed);
}

/// Huge-list counterpart of `drain_order0_to_buddy` (each entry is one
/// order-9 block = PCP_HUGE_PAGES pages). Caller must hold NO PCP lock.
fn drain_huge_to_buddy(list: &[u64]) {
    if list.is_empty() {
        return;
    }
    let mut b = crate::memory::FRAME_ALLOCATOR.lock();
    let _np = FrameNoPreempt::new();
    for &a in list {
        b.buddy_drain_huge(a);
    }
    b.dealloc_count += (list.len() * PCP_HUGE_PAGES) as u64;
    PCP_CACHED_PAGES
        .fetch_sub((list.len() * PCP_HUGE_PAGES) as u64, core::sync::atomic::Ordering::Relaxed);
}

/// Allocate one page via this CPU's PCP (Ferrite fast path):
/// pop on hit; on a miss refill up to PCP_BATCH order-0 pages from the
/// buddy with NO PCP lock held, then install and pop. Must NOT be
/// called with FRAME_ALLOCATOR held.
pub fn pcp_alloc_one() -> Result<PhysAddr, AllocError> {
    // DIAG: reuse from the poison quarantine first (verified before the
    // frame is handed out; see the quarantine section at the end of
    // this file). Takes only the quarantine leaf lock, never PCP/FRAME.
    #[cfg(feature = "diag")]
    {
        if let Some(f) = quarantine_alloc_one() {
            return Ok(f);
        }
    }
    let Some(pcp) = my_pcp() else {
        PCP_MISSES.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        return crate::memory::FRAME_ALLOCATOR.lock().alloc_pages(1, PAGE_SIZE);
    };
    // Phase 1: hot pop under the PCP lock only (never blocks on FRAME).
    {
        let mut p = pcp.lock();
        if p.n > 0 {
            PCP_HITS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            return Ok(PhysAddr(pcp_pop_one(&mut p)));
        }
    }
    // Phase 2: refill from the buddy WITHOUT the PCP lock. The frames
    // are marked PCP-resident (ALLOC/rc=0/in_pcp=1) as before; they are
    // not on any list yet, which the in_pcp protocol already covers.
    PCP_MISSES.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    let mut batch = [0u64; PCP_BATCH];
    let mut nb = 0usize;
    {
        let mut b = crate::memory::FRAME_ALLOCATOR.lock();
        let _np = FrameNoPreempt::new();
        while nb < PCP_BATCH {
            match b.take_block(0) {
                Some(a) => {
                    b.mark_alloc_range(a, 1, 0, true);
                    batch[nb] = a;
                    nb += 1;
                }
                None => break,
            }
        }
        // Counter semantics: buddy→PCP transfers count here,
        // PCP pops/pushes on the hit path do not (see below).
        b.alloc_count += nb as u64;
    }
    if nb > 0 {
        PCP_REFILL_EVENTS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        PCP_REFILL_PAGES.fetch_add(nb as u64, core::sync::atomic::Ordering::Relaxed);
        PCP_CACHED_PAGES.fetch_add(nb as u64, core::sync::atomic::Ordering::Relaxed);
    }
    // Phase 3: install the batch under the PCP lock, then pop. The list
    // may have been refilled by a peer in the meantime, so an empty
    // refill can still be served; an overflow (list raced full) goes
    // back to the buddy after the PCP guard drops.
    let mut out = 0u64;
    let mut have = false;
    let mut pushed = 0usize;
    {
        let mut p = pcp.lock();
        while pushed < nb && p.n < PCP_HIGH {
            let n = p.n;
            p.pfns[n] = batch[pushed];
            p.n += 1;
            pushed += 1;
        }
        if p.n > 0 {
            out = pcp_pop_one(&mut p);
            have = true;
        }
    }
    drain_order0_to_buddy(&batch[pushed..nb]);
    if have {
        Ok(PhysAddr(out))
    } else {
        Err(AllocError::OutOfMemory)
    }
}

/// Free one page into this CPU's PCP (Ferrite fast path): claim
/// residency, store refcount 0 and push under the PCP lock; on a full
/// cache stage PCP_DRAIN pages out of the list and drain them to the
/// buddy AFTER releasing the PCP lock. Must NOT be called with
/// FRAME_ALLOCATOR held.
pub fn pcp_free_one(addr: PhysAddr) {
    pcp_free_one_tagged(addr, FREE_TAG_OTHER)
}

/// `pcp_free_one` with a caller-supplied free tag. The tag is only
/// recorded by the diag quarantine (see `FREE_TAG_*`); default builds
/// ignore it.
pub fn pcp_free_one_tagged(addr: PhysAddr, tag: u8) {
    #[cfg(not(feature = "diag"))]
    let _ = tag;
    let phys = addr.as_u64();
    let pfn = (phys >> 12) as usize;
    // Routing only (authoritative guards re-run under the PCP lock):
    // frames beyond meta coverage or on an unknown CPU take the
    // buddy trait path, which needs FRAME_ALLOCATOR first — taking
    // it here would invert the order, so that path is bypassed by
    // the wrapper already holding no locks.
    let in_coverage = meta_of(pfn).is_some();
    let pcp = my_pcp();
    if !in_coverage || pcp.is_none() {
        // The buddy trait path (which needs FRAME_ALLOCATOR) quarantines
        // single-page frees in diag builds as well; it reads `free_tag`
        // from the allocator, so pass ours through.
        #[cfg(feature = "diag")]
        {
            let mut g = crate::memory::FRAME_ALLOCATOR.lock();
            g.free_tag = tag;
            g.dealloc_pages(addr, 1);
        }
        #[cfg(not(feature = "diag"))]
        crate::memory::FRAME_ALLOCATOR.lock().dealloc_pages(addr, 1);
        return;
    }
    let pcp = pcp.unwrap();
    #[cfg(not(feature = "diag"))]
    let mut drain = [0u64; PCP_DRAIN];
    #[cfg(not(feature = "diag"))]
    let mut nd = 0usize;
    {
        #[allow(unused_mut)] // `mut` only used by the non-diag push below
        let mut p = pcp.lock();
        // Validate + transition under the PCP lock (serializes PCP
        // membership; in_pcp=1 is the double-free witness).
        match meta_of(pfn) {
            Some(m) => {
                // Claim residency ATOMICALLY (0 -> 1) FIRST, before any
                // state/rc validation: this path runs under only this
                // CPU's PCP lock, so validating first raced a peer
                // dealloc_pages (FRAME lock only) — both could pass
                // checks and alias the frame in buddy + PCP forever
                // (double handout, ffh_v15). Claim-first makes
                // free-vs-free single-winner across BOTH paths; the
                // loser panics. (Claiming before rc=0 also closes
                // put_page's window: a peer put_page now sees
                // in_pcp=1 and ignores.) Panic after a won claim
                // leaves in_pcp=1 — terminal-panic acceptable.
                match m.in_pcp.compare_exchange(
                    0,
                    1,
                    core::sync::atomic::Ordering::AcqRel,
                    core::sync::atomic::Ordering::Relaxed,
                ) {
                    Ok(_) => {}
                    Err(_) => panic!("BUDDY DOUBLE FREE (in-pcp) addr={:#x}", phys),
                }
                let st = m.state.load(core::sync::atomic::Ordering::Relaxed);
                let rc = m.refcount.load(core::sync::atomic::Ordering::Relaxed);
                if st == META_ALLOC {
                    if rc > 1 {
                        panic!("BUDDY DEALLOC WITH REFS addr={:#x} refs={}", phys, rc);
                    }
                } else {
                    // Adopt-on-first-free (initrd reclaim), mirroring
                    // dealloc_pages via the atomic range mirror.
                    let lo = ADOPT_LO.load(core::sync::atomic::Ordering::Relaxed);
                    let hi = ADOPT_HI.load(core::sync::atomic::Ordering::Relaxed);
                    if !(phys >= lo && phys < hi) {
                        panic!("BUDDY DOUBLE FREE addr={:#x}", phys);
                    }
                    m.state.store(META_ALLOC, core::sync::atomic::Ordering::Relaxed);
                }
                m.refcount.store(0, core::sync::atomic::Ordering::Relaxed);
            }
            None => unreachable!("coverage checked above"),
        }
        // in_pcp was claimed (0 -> 1) above before refcount=0; state
        // stays ALLOC with refcount 0 while cached.
        #[cfg(feature = "diag")]
        {
            // DIAG: divert the frame into the poison quarantine instead
            // of the PCP. The claim above stays held, so the frame keeps
            // the exact PCP-resident shape (ALLOC / in_pcp=1 / rc=0, on
            // no list) until the quarantine hands it out or releases it.
            // Drop the PCP guard first: the quarantine push takes its
            // own leaf lock and, on overflow, releases the oldest frame
            // back into a PCP -- never nest PCP -> QUARANTINE -> PCP.
            core::mem::drop(p);
        }
        #[cfg(not(feature = "diag"))]
        {
            if p.n == PCP_HIGH {
                // Stage the drain batch out of the list; the buddy hand-off
                // happens after the PCP guard drops (never PCP → FRAME).
                for _ in 0..PCP_DRAIN {
                    p.n -= 1;
                    drain[nd] = p.pfns[p.n];
                    nd += 1;
                }
            }
            let idx = p.n;
            p.pfns[idx] = phys;
            p.n += 1;
            PCP_FREES.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            PCP_CACHED_PAGES.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            if nd > 0 {
                PCP_DRAIN_EVENTS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                PCP_DRAIN_PAGES.fetch_add(nd as u64, core::sync::atomic::Ordering::Relaxed);
            }
        }
    }
    #[cfg(feature = "diag")]
    {
        if let Some((evicted, etag)) = quarantine_push(pfn as u64, tag) {
            verify_quarantine_poison(evicted, etag);
            quarantine_release_to_pcp(evicted);
        }
        return;
    }
    #[cfg(not(feature = "diag"))]
    drain_order0_to_buddy(&drain[..nd]);
}

// ---- Huge PCP entry points (order-9; called WITHOUT FRAME_ALLOCATOR held) ----
//
// Contract mirrors pcp_alloc_one/pcp_free_one for a whole 2 MiB
// block: alloc returns 512 frames state=ALLOC/refcount=1 each;
// free accepts per-page refcount 0 (already put_page'd to zero)
// or 1 (sole owner ref returned), panics on any page with
// refcount > 1, on any PCP-resident page (double free), or on a
// non-ALLOC page outside the initrd adopt range. Blocks beyond
// PageMeta coverage or misaligned bases fall back to the buddy
// trait path, unguarded exactly as before. Callers that hold
// FRAME_ALLOCATOR must use the buddy trait path directly (its
// in_pcp guard then panics on a huge-resident block, by design).
//
// Known bypass (v1, flagged to coordinator): space.rs
// `try_huge_anon_install` still allocs/frees its 512-page block
// directly via FRAME_ALLOCATOR (buddy-correct, just uncached);
// routing it through pcp_alloc_huge/pcp_free_huge is a one-line
// caller change there (space.rs is outside this unit's globs).
// Installed-huge teardown splits/puts per page and coalesces via
// order-0 frees, so it never enters this list as a block either.

/// Allocate one order-9 block via this CPU's huge PCP list
/// (Ferrite fast path): pop on hit; on a miss refill up to
/// PCP_HUGE_BATCH blocks from the buddy with NO PCP lock held, then
/// install and pop. Must NOT be called with FRAME_ALLOCATOR held.
pub fn pcp_alloc_huge() -> Result<PhysAddr, AllocError> {
    let Some(pcp) = my_pcp() else {
        PCP_HUGE_MISSES.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        return crate::memory::FRAME_ALLOCATOR
            .lock()
            .alloc_pages(PCP_HUGE_PAGES, PAGE_SIZE);
    };
    // Phase 1: hot pop under the PCP lock only (never blocks on FRAME).
    {
        let mut p = pcp.lock();
        if p.nhuge > 0 {
            PCP_HUGE_HITS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            return Ok(PhysAddr(pcp_pop_huge(&mut p)));
        }
    }
    // Phase 2: refill from the buddy WITHOUT the PCP lock.
    PCP_HUGE_MISSES.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    let mut batch = [0u64; PCP_HUGE_BATCH];
    let mut nb = 0usize;
    {
        let mut b = crate::memory::FRAME_ALLOCATOR.lock();
        let _np = FrameNoPreempt::new();
        while nb < PCP_HUGE_BATCH {
            match b.take_block(PCP_HUGE_ORDER) {
                Some(a) => {
                    // mark_alloc_range keeps the DOUBLE ALLOC
                    // guard: a live buddy block or PCP-resident
                    // frame can never be handed out twice.
                    b.mark_alloc_range(a, PCP_HUGE_PAGES as u64, 0, true);
                    batch[nb] = a;
                    nb += 1;
                }
                None => break,
            }
        }
        // Counter semantics mirror order-0: alloc_count is in
        // pages, so a refilled block contributes 512.
        b.alloc_count += (nb * PCP_HUGE_PAGES) as u64;
    }
    if nb > 0 {
        PCP_HUGE_REFILL_EVENTS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        PCP_HUGE_REFILL_BLOCKS.fetch_add(nb as u64, core::sync::atomic::Ordering::Relaxed);
        PCP_CACHED_PAGES.fetch_add((nb * PCP_HUGE_PAGES) as u64, core::sync::atomic::Ordering::Relaxed);
    }
    // Phase 3: install the batch under the PCP lock, then pop; overflow
    // (list raced full) goes back to the buddy after the guard drops.
    let mut out = 0u64;
    let mut have = false;
    let mut pushed = 0usize;
    {
        let mut p = pcp.lock();
        while pushed < nb && p.nhuge < PCP_HUGE_HIGH {
            let nh = p.nhuge;
            p.huge[nh] = batch[pushed];
            p.nhuge += 1;
            pushed += 1;
        }
        if p.nhuge > 0 {
            out = pcp_pop_huge(&mut p);
            have = true;
        }
    }
    drain_huge_to_buddy(&batch[pushed..nb]);
    if have {
        Ok(PhysAddr(out))
    } else {
        Err(AllocError::OutOfMemory)
    }
}

/// Free one order-9 block into this CPU's huge PCP list: claim
/// residency and store refcount 0 on all 512 pages, push under the
/// PCP lock; on a full list stage PCP_HUGE_DRAIN blocks out of the
/// list and drain them to the buddy AFTER releasing the PCP lock.
/// Must NOT be called with FRAME_ALLOCATOR held.
pub fn pcp_free_huge(addr: PhysAddr) {
    let phys = addr.as_u64();
    let base_pfn = (phys >> 12) as usize;
    // Routing only (authoritative guards re-run under the PCP lock):
    // beyond-coverage, unknown-CPU, or misaligned blocks take the
    // buddy trait path, which needs FRAME_ALLOCATOR first — taking
    // it here while holding no locks is the established fallback.
    let in_coverage = meta_of(base_pfn).is_some()
        && meta_of(base_pfn + PCP_HUGE_PAGES - 1).is_some();
    let pcp = my_pcp();
    if !in_coverage || pcp.is_none() || phys & (PCP_HUGE_BYTES - 1) != 0 {
        crate::memory::FRAME_ALLOCATOR
            .lock()
            .dealloc_pages(addr, PCP_HUGE_PAGES);
        return;
    }
    let pcp = pcp.unwrap();
    let mut drain = [0u64; PCP_HUGE_DRAIN];
    let mut nd = 0usize;
    {
        let mut p = pcp.lock();
        // Single pass per page: CAS-claim residency (0 -> 1) FIRST,
        // then state/rc validation, then refcount=0. The previous
        // validate-all-then-claim order raced a peer dealloc_pages
        // (FRAME lock only): both could pass validation and alias
        // the block in buddy + huge-PCP (double handout, ffh_v15
        // class). Claim-first is single-winner across both paths;
        // a panic may leave a half-claimed block -- terminal-panic
        // acceptable (no recoverable panic exists in this code).
        // Claiming before rc=0 also closes put_page's window (a
        // peer put_page sees in_pcp=1 and ignores).
        for i in 0..PCP_HUGE_PAGES {
            let pfn = base_pfn + i;
            match meta_of(pfn) {
                Some(m) => {
                    match m.in_pcp.compare_exchange(
                        0,
                        1,
                        core::sync::atomic::Ordering::AcqRel,
                        core::sync::atomic::Ordering::Relaxed,
                    ) {
                        Ok(_) => {}
                        Err(_) => panic!("BUDDY DOUBLE FREE (in-pcp) addr={:#x} page={}", phys, i),
                    }
                    let st = m.state.load(core::sync::atomic::Ordering::Relaxed);
                    let rc = m.refcount.load(core::sync::atomic::Ordering::Relaxed);
                    if st == META_ALLOC {
                        if rc > 1 {
                            panic!("BUDDY DEALLOC WITH REFS addr={:#x} page={} refs={}", phys, i, rc);
                        }
                    } else {
                        // Adopt-on-first-free (initrd reclaim), mirroring
                        // dealloc_pages via the atomic range mirror.
                        let lo = ADOPT_LO.load(core::sync::atomic::Ordering::Relaxed);
                        let hi = ADOPT_HI.load(core::sync::atomic::Ordering::Relaxed);
                        let page_phys = phys + (i as u64) * PAGE_SIZE;
                        if !(page_phys >= lo && page_phys < hi) {
                            panic!("BUDDY DOUBLE FREE addr={:#x} page={}", phys, i);
                        }
                        m.state.store(META_ALLOC, core::sync::atomic::Ordering::Relaxed);
                    }
                    m.refcount.store(0, core::sync::atomic::Ordering::Relaxed);
                }
                None => unreachable!("coverage checked above"),
            }
        }
        if p.nhuge == PCP_HUGE_HIGH {
            // Stage half the list out; the buddy hand-off happens after
            // the PCP guard drops (never PCP → FRAME).
            for _ in 0..PCP_HUGE_DRAIN {
                p.nhuge -= 1;
                drain[nd] = p.huge[p.nhuge];
                nd += 1;
            }
        }
        let idx = p.nhuge;
        p.huge[idx] = phys;
        p.nhuge += 1;
        PCP_HUGE_FREES.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        PCP_CACHED_PAGES.fetch_add(PCP_HUGE_PAGES as u64, core::sync::atomic::Ordering::Relaxed);
        if nd > 0 {
            PCP_HUGE_DRAIN_EVENTS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            PCP_HUGE_DRAIN_BLOCKS.fetch_add(nd as u64, core::sync::atomic::Ordering::Relaxed);
        }
        // in_pcp was claimed (0 -> 1) above before refcount=0 on every
        // page; state stays ALLOC with refcount 0 while cached.
    }
    drain_huge_to_buddy(&drain[..nd]);
}

// ---- DIAG: 4 KiB frame quarantine, poison-on-free, verify-before-reuse ----
//
// A healthy `PageMeta` does NOT rule out aliasing: a frame freed early and
// reallocated from the LIFO PCP reads ALLOC / rc=1 / in_pcp=0 while a stale
// PTE or TLB entry keeps writing into it. The quarantine catches exactly
// that class: every 4 KiB free whose references are gone is held out of
// circulation for a fixed FIFO window instead of being returned to the
// PCP/buddy, filled with a deterministic poison word, and verified both when
// it is handed out again and when it is released after the full window. A
// mismatch means something wrote to a free frame -- a premature free while
// still mapped, a stale TLB entry, or a wild pointer -- and the report scans
// every live PML4 for mappings of that frame before panicking.
//
// Cost and behavior are diag-only (cfg(feature = "diag")): default builds
// compile none of this and the free/alloc paths keep their exact shape.
//
// Lock order: `QUARANTINE` is a leaf. It is only ever nested inside
// `FRAME_ALLOCATOR` (the buddy dealloc path) and is never held while the PCP
// or `FRAME_ALLOCATOR` is acquired: pushes/pops hold it for the queue splice
// only, poison fills and verify scans run outside it, and releases back to
// the PCP/buddy happen after the guard drops.

/// Free-site tags recorded with each quarantined frame: why the frame was
/// freed. Chosen at the free site where it is known; `pcp_free_one` and the
/// buddy `dealloc_pages` default to `FREE_TAG_OTHER`.
pub const FREE_TAG_DSO_EVICT: u8 = 1;
pub const FREE_TAG_DEFERRED_FILE_PUT: u8 = 2;
pub const FREE_TAG_ANON_UNMAP: u8 = 3;
pub const FREE_TAG_PT_FREE: u8 = 4;
pub const FREE_TAG_KERNEL_STACK: u8 = 5;
pub const FREE_TAG_SLAB: u8 = 6;
pub const FREE_TAG_OTHER: u8 = 7;

/// Number of 4 KiB frames the diag quarantine holds (FIFO depth).
/// 8192 slots = 32 MiB held: a frame is reused only after 8192 later
/// frees. Shrink (e.g. to 64) to narrow the free -> reuse window when
/// chasing a specific race: a smaller window reuses frames sooner.
#[cfg(feature = "diag")]
pub const QUARANTINE_SLOTS: usize = 8192;

#[cfg(feature = "diag")]
const HHDM: u64 = shared::boot::boot_info::HHDM_BASE.0;

/// Top-half magic of the poison word: a client that faults on, or
/// dumps, `0xDEAD...` is touching a quarantined (freed, not yet
/// reallocated) frame.
#[cfg(feature = "diag")]
const POISON_MAGIC: u64 = 0xDEAD_0000_0000_0000;
#[cfg(feature = "diag")]
const POISON_MARK: u64 = 0x5A;

/// Deterministic poison word: magic | pfn[31:0] | tag | marker. The low
/// 32 pfn bits cover every frame on any machine this kernel boots on;
/// the full pfn is printed from the quarantine entry regardless.
#[cfg(feature = "diag")]
#[inline]
fn poison_word(pfn: u64, tag: u8) -> u64 {
    POISON_MAGIC | ((pfn & 0xFFFF_FFFF) << 16) | (((tag as u64) & 0xFF) << 8) | POISON_MARK
}

#[cfg(feature = "diag")]
fn free_tag_name(tag: u8) -> &'static str {
    match tag {
        FREE_TAG_DSO_EVICT => "DSO_EVICT",
        FREE_TAG_DEFERRED_FILE_PUT => "DEFERRED_FILE_PUT",
        FREE_TAG_ANON_UNMAP => "ANON_UNMAP",
        FREE_TAG_PT_FREE => "PT_FREE",
        FREE_TAG_KERNEL_STACK => "KERNEL_STACK",
        FREE_TAG_SLAB => "SLAB",
        _ => "OTHER",
    }
}

#[cfg(feature = "diag")]
#[derive(Clone, Copy)]
struct QuarantineEntry {
    pfn: u64,
    tag: u8,
}

#[cfg(feature = "diag")]
const QUARANTINE_EMPTY: QuarantineEntry = QuarantineEntry { pfn: 0, tag: 0 };

#[cfg(feature = "diag")]
struct Quarantine {
    head: usize,
    len: usize,
    entries: [QuarantineEntry; QUARANTINE_SLOTS],
}

/// Global FIFO of poisoned frames. Entries keep the PCP-resident shape
/// (ALLOC / in_pcp=1 / refcount 0, on no allocator list), so every
/// existing guard -- put_page ignoring resident frames, the in_pcp
/// double-free claim -- keeps treating them as "free but not reusable".
#[cfg(feature = "diag")]
static QUARANTINE: crate::sync::spinlock::SpinLock<Quarantine> =
    crate::sync::spinlock::SpinLock::new(Quarantine {
        head: 0,
        len: 0,
        entries: [QUARANTINE_EMPTY; QUARANTINE_SLOTS],
    });

#[cfg(feature = "diag")]
static Q_DEPTH: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "diag")]
static Q_PUSHED: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "diag")]
static Q_ALLOCED: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "diag")]
static Q_RELEASED: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "diag")]
static Q_CAUGHT: AtomicU64 = AtomicU64::new(0);

/// Fill the whole 4 KiB frame through its HHDM alias with the poison
/// word. Volatile stores: the fill must not be optimized away and must
/// stay ordered before the queue publish (the queue lock release
/// orders it for a pop on another CPU).
#[cfg(feature = "diag")]
fn poison_frame(pfn: u64, tag: u8) {
    let base = (HHDM + (pfn << 12)) as *mut u64;
    let w = poison_word(pfn, tag);
    for i in 0..512usize {
        // SAFETY: HHDM maps all RAM (AGENTS §16.5) and the frame is
        // exclusively owned by the quarantine here (in_pcp claim held,
        // on no allocator list, no live reference); a raw u64-aligned
        // volatile store at word i stays inside the frame.
        unsafe { core::ptr::write_volatile(base.add(i), w) };
    }
}

/// Verify every word of a quarantined frame; panics with a live-mapping
/// scan on the first mismatch.
#[cfg(feature = "diag")]
fn verify_quarantine_poison(pfn: u64, tag: u8) {
    let base = (HHDM + (pfn << 12)) as *const u64;
    let expected = poison_word(pfn, tag);
    for i in 0..512usize {
        // SAFETY: as `poison_frame` -- the frame is quarantine-owned and
        // nothing else may write it legitimately; the volatile read
        // observes any foreign store.
        let actual = unsafe { core::ptr::read_volatile(base.add(i)) };
        if actual != expected {
            report_poison_mismatch(pfn, tag, i, expected, actual);
        }
    }
}

/// Push a freed frame (already in PCP-resident shape) onto the FIFO after
/// poisoning it. Returns the evicted oldest entry when the FIFO was full;
/// the caller owns its verification and release (to buddy under FRAME, to
/// the PCP otherwise).
#[cfg(feature = "diag")]
fn quarantine_push(pfn: u64, tag: u8) -> Option<(u64, u8)> {
    poison_frame(pfn, tag);
    let mut evicted = None;
    {
        let mut q = QUARANTINE.lock();
        if q.len == QUARANTINE_SLOTS {
            let e = q.entries[q.head];
            evicted = Some((e.pfn, e.tag));
            q.head = (q.head + 1) % QUARANTINE_SLOTS;
            q.len -= 1;
        }
        let tail = (q.head + q.len) % QUARANTINE_SLOTS;
        q.entries[tail] = QuarantineEntry { pfn, tag };
        q.len += 1;
        Q_DEPTH.store(q.len as u64, core::sync::atomic::Ordering::Relaxed);
        Q_PUSHED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    }
    evicted
}

/// Pop the oldest quarantined frame. The caller must verify and then
/// either hand it out or release it.
#[cfg(feature = "diag")]
fn quarantine_pop() -> Option<(u64, u8)> {
    let mut q = QUARANTINE.lock();
    if q.len == 0 {
        return None;
    }
    let e = q.entries[q.head];
    q.head = (q.head + 1) % QUARANTINE_SLOTS;
    q.len -= 1;
    Q_DEPTH.store(q.len as u64, core::sync::atomic::Ordering::Relaxed);
    Some((e.pfn, e.tag))
}

/// Allocation hook (from `pcp_alloc_one`, no lock held): pop the oldest
/// quarantined frame, verify its poison and hand it out with the same
/// owner-reference shape as `pcp_pop_one`.
#[cfg(feature = "diag")]
fn quarantine_alloc_one() -> Option<PhysAddr> {
    let (pfn, tag) = quarantine_pop()?;
    verify_quarantine_poison(pfn, tag);
    if let Some(m) = meta_of(pfn as usize) {
        // Store the owner reference BEFORE clearing residency so no
        // observer sees the transient refcount=0/in_pcp=0 window
        // (same argument as pcp_pop_one).
        m.refcount.store(1, core::sync::atomic::Ordering::Relaxed);
        m.in_pcp.store(0, core::sync::atomic::Ordering::Relaxed);
    }
    Q_ALLOCED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    Some(PhysAddr(pfn << 12))
}

/// Release a verified quarantined frame back into this CPU's PCP (the
/// PCP-resident shape is already set: ALLOC / in_pcp=1 / rc=0). Called
/// with NO PCP and NO FRAME_ALLOCATOR lock held.
#[cfg(feature = "diag")]
fn quarantine_release_to_pcp(pfn: u64) {
    let phys = pfn << 12;
    let Some(pcp) = my_pcp() else {
        crate::memory::FRAME_ALLOCATOR.lock().buddy_drain_one(phys);
        return;
    };
    let mut drain = [0u64; PCP_DRAIN];
    let mut nd = 0usize;
    {
        let mut p = pcp.lock();
        if p.n == PCP_HIGH {
            for _ in 0..PCP_DRAIN {
                p.n -= 1;
                drain[nd] = p.pfns[p.n];
                nd += 1;
            }
        }
        let idx = p.n;
        p.pfns[idx] = phys;
        p.n += 1;
        PCP_CACHED_PAGES.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        if nd > 0 {
            PCP_DRAIN_EVENTS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            PCP_DRAIN_PAGES.fetch_add(nd as u64, core::sync::atomic::Ordering::Relaxed);
        }
    }
    Q_RELEASED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    drain_order0_to_buddy(&drain[..nd]);
}

/// One-line quarantine summary for OOM/stats dumps.
#[cfg(feature = "diag")]
pub fn print_quarantine_stats() {
    use core::sync::atomic::Ordering::Relaxed;
    crate::dprintln!(
        "[frameq] slots={} depth={} pushed={} alloced={} released={} caught={}",
        QUARANTINE_SLOTS,
        Q_DEPTH.load(Relaxed),
        Q_PUSHED.load(Relaxed),
        Q_ALLOCED.load(Relaxed),
        Q_RELEASED.load(Relaxed),
        Q_CAUGHT.load(Relaxed)
    );
}

// -- live-PML4 scan (panic path, read-only, best effort) --

#[cfg(feature = "diag")]
const PTE_PRESENT: u64 = 1;
#[cfg(feature = "diag")]
const PTE_HUGE: u64 = 1 << 7;
#[cfg(feature = "diag")]
const PTE_ADDR: u64 = 0x000f_ffff_ffff_f000;
#[cfg(feature = "diag")]
const PTE_ADDR_1G: u64 = 0x000f_ffff_c000_0000;
#[cfg(feature = "diag")]
const PTE_ADDR_2M: u64 = 0x000f_ffff_ffe0_0000;

/// NPAGES (published PageMeta coverage bound), read without creating a
/// reference to the mutable static. None before init.
#[cfg(feature = "diag")]
fn meta_npages() -> Option<usize> {
    // SAFETY: NPAGES is written exactly once during single-core init
    // and never changes afterwards (see meta_of); addr_of! only reads.
    let n = unsafe { core::ptr::addr_of!(NPAGES).read() };
    if n == 0 { None } else { Some(n) }
}

/// Is `va` inside the HHDM direct map of RAM? That mapping is a
/// permanent, legitimate alias of every physical frame, so a scan for
/// stale mappings must ignore it -- otherwise every freed frame would
/// "still be mapped" and the diagnostic would be useless.
#[cfg(feature = "diag")]
fn hhdm_covers(va: u64) -> bool {
    match meta_npages() {
        Some(np) => va >= HHDM && va - HHDM < (np as u64) * PAGE_SIZE,
        None => false,
    }
}

/// Walk one PML4 and report every present leaf -- 4K, 2M or 1G -- that
/// maps `target_phys`. `user_only` scans just the user half (0..256):
/// every Process PML4 shares the kernel half with the current address
/// space (entries 256..512 are copied at creation), so scanning it once
/// is enough and avoids one duplicate report per process. The HHDM
/// direct map is skipped per hit (it legitimately aliases all RAM).
/// Read-only: leaf addresses are compared, never dereferenced, and
/// every intermediate table address is bounds-checked against PageMeta
/// coverage before it is read. `budget` bounds the leaf-level volatile
/// reads so a panic on a huge address space stays bounded. Returns the
/// number of hits.
#[cfg(feature = "diag")]
fn scan_one_pml4(cr3: u64, target_phys: u64, pid: u64, user_only: bool, budget: &mut u64) -> u32 {
    if cr3 == 0 || meta_of((cr3 >> 12) as usize).is_none() {
        return 0;
    }
    let mut hits = 0u32;
    let entries = if user_only { 256 } else { 512 };
    // SAFETY: cr3 is a live PML4 (the current CR3, or a Process's cr3 read
    // while its lock is held via try_lock); HHDM maps all RAM (AGENTS
    // §16.5); every table address comes from a present entry and is
    // bounds-checked against PageMeta coverage before being read; only
    // present entries are followed; leaf addresses are compared, never
    // dereferenced. A torn table read under panic can only miss a hit,
    // never write or fault on an unchecked address.
    unsafe {
        let pml4 = (cr3 + HHDM) as *const u64;
        for i in 0..entries {
            if *budget == 0 {
                return hits;
            }
            let e1 = core::ptr::read_volatile(pml4.add(i));
            if e1 & PTE_PRESENT == 0 {
                continue;
            }
            let t2 = e1 & PTE_ADDR;
            if meta_of((t2 >> 12) as usize).is_none() {
                continue;
            }
            let pdpt = (t2 + HHDM) as *const u64;
            for j in 0..512usize {
                let e2 = core::ptr::read_volatile(pdpt.add(j));
                if e2 & PTE_PRESENT == 0 {
                    continue;
                }
                let va2 = ((i as u64) << 39) | ((j as u64) << 30);
                if e2 & PTE_HUGE != 0 {
                    let base = e2 & PTE_ADDR_1G;
                    let va_hit = va2 + (target_phys.wrapping_sub(base));
                    if target_phys >= base && target_phys - base < (1 << 30) && !hhdm_covers(va_hit)
                    {
                        hits += 1;
                        crate::dprintln!(
                            "[frameq] hit cr3={:#x} pid={} kind=1G va={:#x} base={:#x} flags={:#x}",
                            cr3,
                            pid,
                            va_hit,
                            base,
                            e2 & !PTE_ADDR
                        );
                    }
                    continue;
                }
                let t3 = e2 & PTE_ADDR;
                if meta_of((t3 >> 12) as usize).is_none() {
                    continue;
                }
                let pd = (t3 + HHDM) as *const u64;
                for k in 0..512usize {
                    let e3 = core::ptr::read_volatile(pd.add(k));
                    if e3 & PTE_PRESENT == 0 {
                        continue;
                    }
                    let va3 = va2 | ((k as u64) << 21);
                    if e3 & PTE_HUGE != 0 {
                        let base = e3 & PTE_ADDR_2M;
                        let va_hit = va3 + (target_phys.wrapping_sub(base));
                        if target_phys >= base
                            && target_phys - base < (1 << 21)
                            && !hhdm_covers(va_hit)
                        {
                            hits += 1;
                            crate::dprintln!(
                                "[frameq] hit cr3={:#x} pid={} kind=2M va={:#x} base={:#x} flags={:#x}",
                                cr3,
                                pid,
                                va_hit,
                                base,
                                e3 & !PTE_ADDR
                            );
                        }
                        continue;
                    }
                    let t4 = e3 & PTE_ADDR;
                    if meta_of((t4 >> 12) as usize).is_none() {
                        continue;
                    }
                    let pt = (t4 + HHDM) as *const u64;
                    for l in 0..512usize {
                        if *budget == 0 {
                            return hits;
                        }
                        *budget -= 1;
                        let e4 = core::ptr::read_volatile(pt.add(l));
                        if e4 & PTE_PRESENT == 0 {
                            continue;
                        }
                        let va4 = va3 | ((l as u64) << 12);
                        if e4 & PTE_ADDR == target_phys & PTE_ADDR && !hhdm_covers(va4) {
                            hits += 1;
                            crate::dprintln!(
                                "[frameq] hit cr3={:#x} pid={} kind=4K va={:#x} flags={:#x} raw={:#x}",
                                cr3,
                                pid,
                                va4,
                                e4 & !PTE_ADDR,
                                e4
                            );
                        }
                    }
                }
            }
        }
    }
    hits
}

/// Scan the current address space plus a fixed-size snapshot of the process
/// table (try_lock only -- never blocks under panic), reporting every live
/// mapping of `target_phys`.
#[cfg(feature = "diag")]
fn scan_all_live_pml4s(target_phys: u64) -> u32 {
    let mut hits = 0u32;
    let mut budget = 8_000_000u64;
    let cr3 = crate::arch::x86_64::cpu::read_cr3().as_u64();
    hits += scan_one_pml4(cr3, target_phys, 0, false, &mut budget);
    // Snapshot (pid, cr3) under try_locks, then scan with nothing held:
    // the print path must never run under a process/table lock. Shared
    // PML4s (CLONE_VM/vfork siblings) are recorded once.
    const MAX_PROCS: usize = 64;
    let mut pids = [0u64; MAX_PROCS];
    let mut cr3s = [0u64; MAX_PROCS];
    let mut n = 0usize;
    match crate::tasks::PROCESS_TABLE.try_lock() {
        Some(table) => {
            for (&pid, proc) in table.iter() {
                if n == MAX_PROCS {
                    break;
                }
                if let Some(p) = proc.try_lock() {
                    let pc = p.cr3.as_u64();
                    if pc != cr3 && !cr3s[..n].contains(&pc) {
                        pids[n] = pid;
                        cr3s[n] = pc;
                        n += 1;
                    }
                }
            }
        }
        None => crate::dprintln!("[frameq] PROCESS_TABLE busy: process scan skipped"),
    }
    for i in 0..n {
        hits += scan_one_pml4(cr3s[i], target_phys, pids[i], true, &mut budget);
    }
    crate::dprintln!(
        "[frameq] live-scan current_cr3={:#x} procs={} hits={} budget_left={}",
        cr3,
        n,
        hits,
        budget
    );
    hits
}

/// Panic report for a poison mismatch: prints pfn/phys/tag/word/expected/
/// actual, then the live-mapping scan, then panics. Allocation-free.
#[cfg(feature = "diag")]
fn report_poison_mismatch(pfn: u64, tag: u8, word: usize, expected: u64, actual: u64) -> ! {
    Q_CAUGHT.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    crate::dprintln!(
        "[frameq] POISON MISMATCH pfn={} phys={:#x} tag={}({}) word={}/512 expected={:#x} actual={:#x}",
        pfn,
        pfn << 12,
        tag,
        free_tag_name(tag),
        word,
        expected,
        actual
    );
    let hits = scan_all_live_pml4s(pfn << 12);
    if hits == 0 {
        crate::dprintln!(
            "[frameq] no live PTE maps this frame: stale TLB entry or wild write (not a mapped premature free)"
        );
    } else {
        crate::dprintln!(
            "[frameq] {} live PTE(s) still map this frame: premature free while mapped",
            hits
        );
    }
    panic!(
        "[frameq] poison mismatch pfn={} tag={} word={} expected={:#x} actual={:#x} live_hits={}",
        pfn, tag, word, expected, actual, hits
    );
}
