//! Kernel-global cache of shared-library / file-backed pages.
//!
//! One physical frame per (inode, page_offset). PTEs pointing at a cached
//! frame carry `PageTableFlags::FILE_CACHE`; the frame is refcounted here
//! rather than freed by the COW accounting in `space.rs`.
//!
//! Reclaim policy: the cache holds one PageMeta refcount per resident
//! (its residency ref); `release` drops caller refs but keeps the
//! entry resident (bounded by MAX_CACHED_ENTRIES, enforced in
//! `retain`); `evict_lru` frees coldest entries whose refcount is
//! exactly the residency ref (==1), writing dirty pages back
//! first. Previously release removed the entry and freed the frame
//! immediately, which made evict_lru a no-op (no refs==0 entries could
//! ever exist) and left the file-demand OOM path with nothing to reclaim
//! — it ended in a panic. Keeping residents also removes the window where
//! unmap freed a frame whose PTE the caller had not cleared yet.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use crate::sync::spinlock::SpinLock;
use shared::memory::address::{PhysAddr, PAGE_SIZE};
use shared::memory::allocator::FrameAllocator;
use shared::boot::boot_info::HHDM_BASE;

pub struct CachedPage {
    pub frame: PhysAddr,
    pub access_count: u64,     // incremented on every lookup/retain; used for LRU eviction
    pub dirty: bool,
    /// True once this page has been installed for a MAP_SHARED mapping.
    /// Writeback to the backing file is gated on it (Linux writes back
    /// only shared dirty pages): a MAP_PRIVATE page must never flush,
    /// even if an mprotect window made its PTE writable and a store set
    /// DIRTY on the shared frame (the libgkcodecs poisoning).
    pub shared: bool,
    pub node: Option<alloc::sync::Arc<dyn crate::fs::vfs::FileNode>>,
}

// SpinLock (IRQ-masked for the entire hold) because DSO_CACHE and FRAME_TO_KEY
// are taken from both process context (IF=1) and page-fault/IRQ handlers
// (IF=0). As RawSpinLock they left IF=1 during the hold, causing same-CPU
// reentry deadlocks (e.g. mywima_chromium: dsocache.rs:134 -> 313 / 106).
pub static DSO_CACHE: SpinLock<BTreeMap<(u64, u64), CachedPage>> =
    SpinLock::new(BTreeMap::new());

/// Reverse map: frame number (phys >> 12) -> cache key (inode, page_offset).
/// Lets destroy/unmap resolve the cache key from a frame alone when the
/// covering process/VMA is already gone.
pub static FRAME_TO_KEY: SpinLock<BTreeMap<u64, (u64, u64)>> =
    SpinLock::new(BTreeMap::new());

/// Temporary observability counter for the DSO cache; lock-free to avoid
/// nesting under DSO_CACHE (eliminates the class-103 lockdep self-cycle).
pub static DSO_HITS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// A/B diagnostic counter (`DSO_EVICT_FLUSH`, PCID-COUNTERS.md §3): frames
/// evicted from the cache but deliberately NOT returned to the buddy
/// allocator because the pre-free all-cores TLB flush did not complete (a
/// halted target may still hold a stale translation naming them). Stays 0
/// unless the kernel was built with `DSO_EVICT_FLUSH=1` AND a flush timed
/// out; a lock-free atomic so it can be bumped while `FRAME_ALLOCATOR` is
/// held without adding a lock to that order.
pub static DSO_EVICT_LEAKED: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

/// Record that `(inode, page_offset)` is mapped by at least one
/// MAP_SHARED VMA: its dirty contents may be written back. Sticky —
/// once shared, a page stays shared-backed for writeback purposes
/// (a later private mapping does not make shared writes unshare).
/// Presence probe without taking a reference (fault-around prefetch
/// planning; the install path re-checks under retain).
pub fn contains(inode: u64, page_offset: u64) -> bool {
    DSO_CACHE.lock().contains_key(&(inode, page_offset))
}

/// Presence bitmask for `n` consecutive pages starting at `base_off`
/// (bit i set = present). One lock acquisition for the whole block —
/// fault-around prefetch planning under parallel fault load.
pub fn contains_mask(inode: u64, base_off: u64, n: u32) -> u64 {
    let cache = DSO_CACHE.lock();
    let mut mask = 0u64;
    let pages = n.min(64) as u64;
    let end_off = base_off.saturating_add(pages * PAGE_SIZE as u64);
    // One ordered-tree seek for the whole block, then walk only the
    // resident keys in [base_off, end_off). The old loop did 64 separate
    // root-to-leaf lookups per primary file fault.
    for (&(ino, off), _) in cache.range((inode, base_off)..) {
        if ino != inode || off >= end_off {
            break;
        }
        let i = ((off - base_off) / PAGE_SIZE as u64) as u32;
        if i < 64 {
            mask |= 1u64 << i;
        }
    }
    mask
}

pub fn mark_shared(inode: u64, page_offset: u64) {
    if let Some(e) = DSO_CACHE.lock().get_mut(&(inode, page_offset)) {
        e.shared = true;
    }
}

/// Returns the cached frame for `(inode, page_offset)` and takes a reference
/// to it, or None on miss.
///
/// There is deliberately no plain `lookup`: a caller that looks a page up and
/// then takes its reference in a second call leaves a window in which the
/// entry can go away.
///
/// The lookup and the reference have to happen under one lock. Split apart,
/// two things can happen in the window: a concurrent `release` can drop the
/// last reference, remove the entry and hand the frame back to the allocator;
/// or an OOM `evict_lru` can do the same. The caller then re-inserts and maps
/// a frame that has already been reused, and the page silently becomes
/// somebody else's data. That is the shape of the intermittent loader crash:
/// a library's dynamic section read as garbage, so the loader dereferences a
/// null pointer.
pub fn lookup_and_retain(inode: u64, page_offset: u64) -> Option<PhysAddr> {
    let mut cache = DSO_CACHE.lock();
    match cache.get_mut(&(inode, page_offset)) {
        Some(c) => {
            c.access_count = c.access_count.saturating_add(1);
            DSO_HITS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            // Add the caller's ref UNDER the cache lock: releasing it
            // first opens an eviction window (refcount==1 reads as
            // cache-only, evict frees the frame, we install a reused
            // frame -- VA aliasing corruption).
            crate::memory::frame::page_ref_add(c.frame.0 >> 12, 1);
            Some(c.frame)
        }
        None => None,
    }
}

/// Bound on cache residency (entries, mapped + reclaimable). 65536
/// pages = 256 MiB worst-case held between evictions. Sized to cover
/// a browser's shared-library working set so eviction (a full scan)
/// stays rare instead of running on every insert past 32MiB.
pub const MAX_CACHED_ENTRIES: usize = 65536;

/// Inserts a freshly-read frame, or bumps refs if already present.
/// Inserting past the residency bound evicts cold refs==0 entries
/// (their frames are freed) so pressure is relieved incrementally
/// instead of only in the OOM path.
pub fn retain(inode: u64, page_offset: u64, frame: PhysAddr, node: Option<alloc::sync::Arc<dyn crate::fs::vfs::FileNode>>) -> PhysAddr {
    let (result, inserted) = {
        let mut cache = DSO_CACHE.lock();
        if let Some(entry) = cache.get_mut(&(inode, page_offset)) {
            entry.access_count = entry.access_count.saturating_add(1);
            // Caller's ref under the cache lock (eviction window, cf.
            // lookup_and_retain).
            crate::memory::frame::page_ref_add(entry.frame.0 >> 12, 1);
            (entry.frame, false)
        } else {
            cache.insert(
                (inode, page_offset),
                CachedPage { frame, access_count: 1, dirty: false, shared: false, node },
            );
            FRAME_TO_KEY.lock().insert(frame.0 >> 12, (inode, page_offset));
            // Insert: buddy alloc ref becomes the cache residency ref;
            // this add is the caller's (PTE/transient) ref. Under the
            // lock so eviction can never observe refcount==1 for a
            // just-inserted entry whose caller is about to install.
            crate::memory::frame::page_ref_add(frame.0 >> 12, 1);
            (frame, true)
        }
    };
    if inserted && DSO_CACHE.lock().len() > MAX_CACHED_ENTRIES {
        evict_and_free(256);
    }
    result
}

/// Evict up to `n` cold entries and return their frames to the frame
/// allocator. Lock order: DSO_CACHE is dropped (inside evict_lru)
/// before FRAME_ALLOCATOR is taken here.
///
/// A/B knob (`DSO_EVICT_FLUSH`, PCID-COUNTERS.md §3, default OFF):
/// unless the knob is baked in, `crate::smp::dso_evict_flush()` is a
/// no-op `true` and this is unchanged. With it on, a full all-cores TLB
/// flush runs before the frames are freed; if it did not complete (a
/// halted target never acked), the frames are leaked on purpose -- a
/// stale translation may still name them on that CPU (audit H4) -- and
/// counted in [`DSO_EVICT_LEAKED`].
///
/// Lock order: the flush runs with DSO_CACHE already dropped (evict_lru
/// returns with it released) and before FRAME_ALLOCATOR is taken;
/// `shootdown_common` needs IRQs enabled and waits for cross-core acks,
/// so no IRQ-disabling lock may be held at that point (callers: retain
/// from the file prefetch/preload paths and the ELF loader -- none holds
/// one, see artifacts/ffsym/DSO-EVICT-FLUSH-IMPL.md).
pub fn evict_and_free(n: usize) {
    let frames = evict_lru(n);
    if !frames.is_empty() {
        // A/B: no-op `true` unless DSO_EVICT_FLUSH=1. No lock may be held
        // here; FRAME_ALLOCATOR is taken below.
        let safe = crate::smp::dso_evict_flush();
        let mut alloc = crate::memory::FRAME_ALLOCATOR.lock();
        for fr in &frames {
            if safe {
                alloc.dealloc_pages(*fr, 1);
            } else {
                // Leak on purpose: a stale translation may still name
                // this frame on a CPU that never acked the flush.
                DSO_EVICT_LEAKED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            }
        }
        drop(alloc);
        if !safe {
            crate::dprintln!(
                "[dso-evict] leaked {} frames (all-cores flush unacked) total={}",
                frames.len(),
                DSO_EVICT_LEAKED.load(core::sync::atomic::Ordering::Relaxed)
            );
        }
    }
}

/// Insert a prefetched frame if no resident entry exists for the key.
///
/// Unlike [`retain`], the caller takes no reference: the buddy
/// allocation ref becomes the cache residency ref directly. This
/// removes the retain+release pair (two cache-lock acquisitions) from
/// the fault-around prefetch loop. Returns the canonical frame: equal
/// to `frame` if inserted, otherwise the already-resident frame (the
/// caller frees its unused frame). If eviction runs after insertion it
/// may reclaim the new page immediately; the caller must not touch
/// `frame` afterwards.
pub fn insert_prefetched(inode: u64, page_offset: u64, frame: PhysAddr, node: Option<alloc::sync::Arc<dyn crate::fs::vfs::FileNode>>) -> PhysAddr {
    let (result, inserted, len) = {
        let mut cache = DSO_CACHE.lock();
        if let Some(entry) = cache.get_mut(&(inode, page_offset)) {
            entry.access_count = entry.access_count.saturating_add(1);
            (entry.frame, false, cache.len())
        } else {
            cache.insert(
                (inode, page_offset),
                CachedPage { frame, access_count: 1, dirty: false, shared: false, node },
            );
            FRAME_TO_KEY.lock().insert(frame.0 >> 12, (inode, page_offset));
            (frame, true, cache.len())
        }
    };
    if inserted && len > MAX_CACHED_ENTRIES {
        evict_and_free(256);
    }
    result
}

/// Bumps the refcount of the cached page whose frame is `frame` (frame number,
/// i.e. physical address >> 12). Used by fork to keep shared pages shared.
pub fn retain_from_frame(frame: u64) {
    // Unified refcount: fork's child PTE takes its own reference; no
    // cache scan needed (the old CachedPage.refs bump).
    crate::memory::frame::page_ref_add(frame, 1);
}

/// Drop one caller reference to a cached page (unified PageMeta
/// refcount). The cache residency ref keeps the entry resident and
/// reclaimable; eviction (retain-time bound enforcement and the
/// demand-fault OOM path) frees frames whose refcount is exactly
/// the residency ref. Dirty pages are assumed already written back
/// by the caller before calling this (eviction writeback is a
/// backstop, not the primary path).
pub fn release(inode: u64, page_offset: u64) {
    let frame = DSO_CACHE.lock().get(&(inode, page_offset)).map(|e| e.frame);
    if let Some(f) = frame {
        crate::memory::frame::page_ref_sub(f.0 >> 12);
    }
}

/// Write back every cached page of `inode` with page offset in
/// [start_off, end_off) to its backing node (msync path).
///
/// Each frame carries a writeback reference for the duration of its
/// write: taken UNDER the cache lock next to the collection (a second
/// lock acquisition would leave exactly the window this closes),
/// carried across the unlocked `node.write_at` (which takes leaf locks
/// and may park), dropped only after the write and the dirty clear.
/// `evict_lru` frees entries only at refcount == 1 (the residency ref
/// alone) and re-checks that under the same lock, so a concurrent
/// munmap dropping the last PTE ref plus an eviction can no longer
/// free/reuse the frame under the write -- the UAF / write-after-free
/// into the backing file of DSOCACHE-RCA finding #2.
pub fn writeback_range(inode: u64, start_off: u64, end_off: u64) {
    let entries: Vec<(u64, PhysAddr, Option<alloc::sync::Arc<dyn crate::fs::vfs::FileNode>>)> = {
        let cache = DSO_CACHE.lock();
        cache
            .iter()
            // msync writeback is for MAP_SHARED pages only (Linux msync
            // on a private mapping flushes nothing).
            .filter(|((ino, off), e)| *ino == inode && *off >= start_off && *off < end_off && e.shared)
            .map(|((_, off), e)| {
                // Writeback reference UNDER the cache lock, like
                // lookup_and_retain/retain: eviction selects (phase 1)
                // and removes (phase 3) only at refcount == 1 under this
                // same lock, so it can never observe this entry as cold
                // between collection and write.
                crate::memory::frame::page_ref_add(e.frame.0 >> 12, 1);
                (*off, e.frame, e.node.clone())
            })
            .collect()
    };
    for (off, frame, node) in entries {
        if let Some(node) = &node {
            let buf = unsafe {
                // SAFETY: the writeback reference taken above keeps the
                // frame allocated and unreusable for as long as it is
                // held -- eviction frees only at refcount == 1 and the
                // frame allocator's free paths require that too -- and
                // HHDM maps all of physical memory, so frame+HHDM_BASE
                // is a valid PAGE_SIZE readable window.
                core::slice::from_raw_parts((frame.0 + HHDM_BASE.0) as *const u8, PAGE_SIZE as usize)
            };
            let _ = node.write_at(off as usize, buf);
        }
        if let Some(e) = DSO_CACHE.lock().get_mut(&(inode, off)) {
            if e.frame == frame {
                e.dirty = false;
            }
        }
        // Drop the writeback reference only after the write completed.
        crate::memory::frame::page_ref_sub(frame.0 >> 12);
    }
}

/// Returns the number of entries currently in the DSO cache.
pub fn cache_len() -> usize {
    DSO_CACHE.lock().len()
}

/// cachestat(2) counters for one file's page range. Only `nr_cache` and
/// (structurally, since nothing ever sets CachedPage.dirty) `nr_dirty`
/// are real; the remaining fields are untracked zeros: writes are
/// synchronous inside `node.write_at` (an in-flight writeback pins its
/// frames with a refcount, but that is not reported here), and eviction
/// keeps no shadow history.
#[derive(Default)]
pub struct CachestatCounts {
    pub nr_cache: u64,
    pub nr_dirty: u64,
    pub nr_writeback: u64,
    pub nr_evicted: u64,
    pub nr_recently_evicted: u64,
}

/// Count cached pages of `inode` whose byte offsets fall in [start,end).
/// Keys are (inode, byte offset) pairs, so the range bounds are page-
/// aligned byte offsets (never page numbers).
pub fn stats_for_range(inode: u64, start: u64, end: u64) -> CachestatCounts {
    let mut c = CachestatCounts::default();
    if end <= start {
        return c;
    }
    let first = start & !(PAGE_SIZE as u64 - 1);
    let last = (end - 1) & !(PAGE_SIZE as u64 - 1);
    let cache = DSO_CACHE.lock();
    for (&(ino, off), e) in cache.range((inode, first)..) {
        if ino != inode || off > last {
            break;
        }
        c.nr_cache += 1;
        if e.dirty {
            c.nr_dirty += 1;
        }
    }
    c
}

/// Evicts up to `n` cache entries that have `refs == 0` (not currently mapped
/// by any process), choosing the least-recently-accessed first (LRU by
/// `access_count`). Returns the evicted frames; the caller must dealloc them
/// with `FRAME_ALLOCATOR`. Entries with `refs > 0` are skipped — they are
/// actively mapped and must not be reclaimed.
/// Evict one clean, unreferenced cache page and free its frame without
/// allocating. Used by the swap-in/alloc path when RAM is exhausted.
pub fn evict_clean_and_free() -> bool {
    let victim: Option<(PhysAddr, u64)> = {
        let mut cache = DSO_CACHE.lock();
        let key = cache
            .iter()
            .find(|(_, e)| {
                !e.dirty && crate::memory::frame::page_refcount(e.frame.0 >> 12) == 1
            })
            .map(|(k, _)| *k);
        match key {
            Some(k) => cache.remove(&k).map(|e| (e.frame, e.frame.0 >> 12)),
            None => None,
        }
    };
    let Some((frame, pfn)) = victim else {
        return false;
    };
    FRAME_TO_KEY.lock().remove(&pfn);
    crate::memory::FRAME_ALLOCATOR.lock().dealloc_pages(frame, 1);
    true
}

pub fn evict_lru(n: usize) -> Vec<PhysAddr> {
    if n == 0 {
        return Vec::new();
    }
    // Phase 1: pick refs==0 victims via a rotating cursor scan (no
    // sort: the previous collect+sort over the whole map ran on every
    // insert once at capacity and dominated fault-around prefetch).
    // Approximate LRU: cursor walks the key space cyclically, so hot
    // regions just scanned are skipped until wrap; access_count
    // tie-breaks are not worth an O(n log n) scan per eviction.
    static CURSOR_INO: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
    static CURSOR_OFF: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
    let (victims, dirty): (Vec<(u64, u64)>, Vec<(u64, u64, PhysAddr, Option<alloc::sync::Arc<dyn crate::fs::vfs::FileNode>>)>) = {
        let cache = DSO_CACHE.lock();
        let cur = (
            CURSOR_INO.load(core::sync::atomic::Ordering::Relaxed),
            CURSOR_OFF.load(core::sync::atomic::Ordering::Relaxed),
        );
        let mut victims: Vec<(u64, u64)> = Vec::with_capacity(n);
        let mut last_key = cur;
        for (k, e) in cache.range(cur..).chain(cache.range(..cur)) {
            if crate::memory::frame::page_refcount(e.frame.0 >> 12) == 1 {
                victims.push(*k);
                last_key = *k;
                if victims.len() >= n {
                    break;
                }
            }
        }
        CURSOR_INO.store(last_key.0, core::sync::atomic::Ordering::Relaxed);
        CURSOR_OFF.store(last_key.1, core::sync::atomic::Ordering::Relaxed);
        let mut dirty: Vec<(u64, u64, PhysAddr, Option<alloc::sync::Arc<dyn crate::fs::vfs::FileNode>>)> = Vec::new();
        for &(ino, off) in &victims {
            if let Some(e) = cache.get(&(ino, off)) {
                if e.dirty && e.shared {
                    dirty.push((ino, off, e.frame, e.node.clone()));
                }
            }
        }
        (victims, dirty)
    };
    // Phase 2: write dirty victims back (backstop — the unmap path
    // normally already wrote them and cleared the flag).
    for (ino, off, frame, node) in &dirty {
        if let Some(node) = node {
            let buf = unsafe {
                core::slice::from_raw_parts((frame.0 + HHDM_BASE.0) as *const u8, PAGE_SIZE as usize)
            };
            let _ = node.write_at(*off as usize, buf);
            let _ = ino;
        }
    }
    // Phase 3: remove victims still at refs==0 (a victim re-retained in
    // the meantime — refs back above 0 — is left alone).
    let mut cache = DSO_CACHE.lock();
    let mut evicted: Vec<PhysAddr> = Vec::new();
    for (inode, page_offset) in victims {
        if let Some(entry) = cache.get(&(inode, page_offset)) {
            if crate::memory::frame::page_refcount(entry.frame.0 >> 12) == 1 {
                let frame = entry.frame;
                cache.remove(&(inode, page_offset));
                FRAME_TO_KEY.lock().remove(&(frame.0 >> 12));
                evicted.push(frame);
            }
        }
    }
    evicted
}