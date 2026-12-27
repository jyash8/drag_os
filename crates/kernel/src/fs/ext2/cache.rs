use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use crate::sync::spinlock::{SleepMutex, SpinLock};
use crate::fs::reader::SectorReader;

// 4096 blocks * 4KiB = 16 MiB cache. In a 2GB RAM system with a 256 MiB kernel heap,
// 16 MiB caches hot binaries, shared libs, and assets without disk thrashing.
const MAX_CACHED_BLOCKS: usize = 4096;

pub struct CachedBlock {
    pub data: Vec<u8>,
    pub dirty: bool,
    /// Version of this block's contents. Strictly increasing across every
    /// write of the block (cache or limbo); a copy is only ever installed
    /// over one with a lower generation. Clean copies read from the device
    /// carry generation 0 -- the device is the oldest possible version.
    pub generation: u64,
}

/// A dirty block parked outside the LRU while the journal owns its home
/// write (or while a non-deferred writeback is pending).
struct LimboBlock {
    data: Vec<u8>,
    generation: u64,
}

/// Outcome of [`BlockCache::checkpoint_write`]: what a journal checkpoint
/// should do with the image it was about to write home.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HomeWrite {
    /// The journal image is now on the device.
    Written,
    /// A strictly newer version is already on the device; the journal
    /// image is superseded and may be considered checkpointed.
    AlreadyNewer,
    /// The cache holds a strictly newer copy that is not on the device
    /// yet. The journal image must stay pending: writing it would put an
    /// older version home after the newer one is flushed.
    HeldByCache,
}

struct CacheInner {
    blocks: BTreeMap<u32, CachedBlock>,
    order: VecDeque<u32>,
    last_block: Option<u32>,
}

pub struct BlockCache {
    inner: SpinLock<CacheInner>,
    /// JBD2 journaling (ext4 only): when set, dirty blocks are never
    /// flushed to their home location by eviction/sync -- evicted dirty
    /// blocks move to `limbo`, `sync()` becomes a no-op, and the journal
    /// layer drives home writes explicitly (see fs/ext4/jbd2.rs).
    defer_dirty: AtomicBool,
    limbo: SpinLock<BTreeMap<u32, LimboBlock>>,
    /// Source of `CachedBlock::generation`.
    next_generation: AtomicU64,
    /// Serialises device writeback of dirty data. It is a `SleepMutex`
    /// (not a spinlock) because it is held across the actual block I/O,
    /// and every dirty snapshot is taken while holding it: a version can
    /// therefore only be written by a later holder after the older write
    /// completed, never before it.
    writeback: SleepMutex<()>,
    /// Newest generation ever written to each home location. Unlike the
    /// cache entries it is never evicted: a delayed journal image must be
    /// compared against the newest version the device may already hold,
    /// not just against what happens to still be resident. Written only
    /// after a successful device write, and only under `writeback` (every
    /// home write is serialised by it), so the device content for a block
    /// is monotone in generation.
    written: SpinLock<BTreeMap<u32, u64>>,
    block_size: u32,
    /// Sector reader for block I/O. Currently reads/writes go through the
    /// global block device (`crate::drivers::block`); this field is reserved
    /// for loopback (file-backed) filesystems where reads/writes target a
    /// host file rather than the block device.
    #[allow(dead_code)]
    reader: Arc<dyn SectorReader>,
}

impl BlockCache {
    pub fn new(block_size: u32) -> Self {
        Self::new_with_reader(block_size, Arc::new(crate::fs::reader::GlobalReader))
    }
    pub fn new_with_reader(block_size: u32, reader: Arc<dyn SectorReader>) -> Self {
        Self {
            inner: SpinLock::named("BlockCache", CacheInner {
                blocks: BTreeMap::new(),
                order: VecDeque::new(),
                last_block: None,
            }),
            defer_dirty: AtomicBool::new(false),
            limbo: SpinLock::named("BlockCacheLimbo", BTreeMap::new()),
            next_generation: AtomicU64::new(0),
            writeback: SleepMutex::named("BlockCacheWriteback", ()),
            written: SpinLock::named("BlockCacheWritten", BTreeMap::new()),
            block_size,
            reader,
        }
    }

    pub fn set_defer_dirty(&self, v: bool) {
        self.defer_dirty.store(v, Ordering::Release);
    }

    pub fn defer_dirty(&self) -> bool {
        self.defer_dirty.load(Ordering::Acquire)
    }

    /// Next version stamp. `write_block` calls this while holding the cache
    /// lock, so stamps are handed out in install order (a write that installs
    /// later always carries a higher stamp). Relaxed is enough: every
    /// comparison of stamps happens under the cache or limbo lock, which
    /// carries the ordering.
    fn next_generation(&self) -> u64 {
        self.next_generation.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Install `entry` for `block` unless the cache already holds a copy at
    /// least as new. Returns true when `entry` became the resident copy.
    ///
    /// This is the single insert gate: a reader that raced another insert
    /// keeps the resident (newer) copy and drops its own, so a cache entry
    /// is only ever replaced by a strictly newer version -- never by one
    /// that started earlier.
    fn install(cache: &mut CacheInner, block: u32, entry: CachedBlock) -> bool {
        match cache.blocks.get(&block) {
            Some(existing) if existing.generation >= entry.generation => false,
            Some(_) => {
                cache.blocks.insert(block, entry);
                true
            }
            None => {
                cache.blocks.insert(block, entry);
                cache.order.push_back(block);
                true
            }
        }
    }

    /// Collect every dirty block (cache + limbo), newest copy per block,
    /// and mark the cache copies clean. Used by the journal layer to
    /// snapshot a commit's payload.
    ///
    /// The data-only view of [`drain_dirty_versioned`]; the journal uses
    /// the versioned one so each image keeps the generation of the copy it
    /// came from.
    pub fn drain_dirty(&self) -> BTreeMap<u32, Vec<u8>> {
        self.drain_dirty_versioned()
            .into_iter()
            .map(|(block, (_generation, data))| (block, data))
            .collect()
    }

    /// [`drain_dirty_versioned`] restricted to a block subset: the
    /// per-file fsync/fdatasync path drains exactly the blocks one file's
    /// durability depends on and leaves every other dirty block parked
    /// for the global sync. Same revalidation rules (newest copy wins,
    /// limbo copies adopted into the cache), same clean-marking.
    pub fn drain_dirty_subset(&self, blocks: &BTreeSet<u32>) -> BTreeMap<u32, (u64, Vec<u8>)> {
        let mut out: BTreeMap<u32, (u64, Vec<u8>)> = BTreeMap::new();
        let mut from_limbo: BTreeMap<u32, (u64, Vec<u8>)> = BTreeMap::new();
        {
            let mut limbo = self.limbo.lock();
            // Only the requested subset leaves limbo; the rest stays
            // parked for the journal/global sync.
            for b in blocks {
                if let Some(l) = limbo.remove(b) {
                    from_limbo.insert(*b, (l.generation, l.data));
                }
            }
        }
        {
            let mut cache = self.inner.lock();
            // Revalidate limbo copies against the resident copy, exactly
            // as drain_dirty_versioned does (a limbo copy that is not
            // strictly newer must not reach the commit's home writes).
            for (block, (generation, data)) in core::mem::take(&mut from_limbo) {
                match cache.blocks.get_mut(&block) {
                    Some(entry) if entry.generation < generation => {
                        entry.data = data.clone();
                        entry.generation = generation;
                        entry.dirty = false;
                        out.insert(block, (generation, data));
                    }
                    Some(_) => {}
                    None => {
                        out.insert(block, (generation, data));
                    }
                }
            }
            for block in blocks {
                if let Some(entry) = cache.blocks.get_mut(block) {
                    if entry.dirty {
                        entry.dirty = false;
                        match out.get(block).map(|(g, _)| *g) {
                            // A newer limbo copy supersedes this cache copy.
                            Some(g) if g > entry.generation => {
                                let data = out.get(block).unwrap().1.clone();
                                entry.data = data;
                                entry.generation = g;
                            }
                            _ => {
                                out.insert(*block, (entry.generation, entry.data.clone()));
                            }
                        }
                    }
                }
            }
        }
        out
    }

    /// Re-dirty blocks whose journal commit failed after [`drain_dirty_subset`]
    /// took their data: the drain marked the cache copies clean, so without
    /// this the dirt (and the data) would be lost. Never shadows a newer or
    /// equally-new resident copy — same rule as [`restore_dirty`], batched.
    pub fn undrain(&self, map: BTreeMap<u32, (u64, Vec<u8>)>) {
        for (block, (generation, data)) in map {
            self.restore_dirty(block, generation, data);
        }
    }

    /// [`drain_dirty`] keeping each block's generation: the journal must
    /// know how old an image is before it decides to write it home (see
    /// [`checkpoint_write`]).
    pub fn drain_dirty_versioned(&self) -> BTreeMap<u32, (u64, Vec<u8>)> {
        let mut out: BTreeMap<u32, (u64, Vec<u8>)> = BTreeMap::new();
        let mut from_limbo: BTreeMap<u32, (u64, Vec<u8>)> = BTreeMap::new();
        {
            let mut limbo = self.limbo.lock();
            for (block, l) in core::mem::take(&mut *limbo) {
                from_limbo.insert(block, (l.generation, l.data));
            }
        }
        {
            let mut cache = self.inner.lock();
            // Revalidate limbo copies against the resident copy. The cache is
            // what reads serve and what a later flush writes, so a limbo copy
            // that is not strictly newer must not reach the journal's home
            // writes -- that would put an older version on the device after a
            // newer one. When it is newer, adopt it into the cache so the
            // resident copy and the journal payload agree.
            for (block, (generation, data)) in core::mem::take(&mut from_limbo) {
                match cache.blocks.get_mut(&block) {
                    Some(entry) if entry.generation < generation => {
                        entry.data = data.clone();
                        entry.generation = generation;
                        entry.dirty = false;
                        out.insert(block, (generation, data));
                    }
                    Some(_) => {}
                    None => {
                        out.insert(block, (generation, data));
                    }
                }
            }
            for (block, entry) in cache.blocks.iter_mut() {
                if entry.dirty {
                    entry.dirty = false;
                    match out.get(block).map(|(g, _)| *g) {
                        // A newer limbo copy supersedes this cache copy: make
                        // the cache agree with what the journal will write.
                        Some(g) if g > entry.generation => {
                            let data = out.get(block).unwrap().1.clone();
                            entry.data = data;
                            entry.generation = g;
                        }
                        _ => {
                            out.insert(*block, (entry.generation, entry.data.clone()));
                        }
                    }
                }
            }
        }
        out
    }

    /// Write a full block straight through the reader, bypassing the
    /// cache (journal + checkpoint home writes). No flush semantics
    /// beyond the reader's synchronous write completion.
    pub fn write_direct(&self, block: u32, buf: &[u8]) -> Result<(), ()> {
        let sectors = (block as u64) * (self.block_size / 512) as u64;
        self.reader.write_sectors(sectors, buf).map_err(|_| ())
    }

    /// Durability barrier for direct writes. The block layer completes
    /// writes synchronously and has no FLUSH command yet, so ordering
    /// of completed writes is the barrier (same assumption cache.sync
    /// has always made).
    pub fn flush_direct(&self) -> Result<(), ()> {
        Ok(())
    }

    /// Checkpoint home write of a journal image, ordered against every
    /// cache writeback of the same block.
    ///
    /// `generation` is the generation of the cache copy the image was
    /// drained from (see [`drain_dirty_versioned`]). The decision to write
    /// is taken while holding `writeback`, the mutex that serialises every
    /// device write of home data, against the newest generation known for
    /// the block: the resident copy, the limbo copy, and the durable
    /// `written` map (which survives eviction). The device content of a
    /// block therefore never goes backwards, and a journal image is never
    /// written home after a newer version of the same block.
    ///
    /// Lock order: `writeback` -> `inner` -> `limbo`; `written` is only
    /// ever taken on its own, never while holding any of them.
    pub fn checkpoint_write(
        &self,
        block: u32,
        generation: u64,
        data: &[u8],
    ) -> Result<HomeWrite, ()> {
        let _wb = self.writeback.lock();
        let sectors = (block as u64) * (self.block_size / 512) as u64;
        let (resident, parked) = {
            let cache = self.inner.lock();
            let limbo = self.limbo.lock();
            (
                cache.blocks.get(&block).map(|e| e.generation),
                limbo.get(&block).map(|l| l.generation),
            )
        };
        let written = self.written.lock().get(&block).copied();
        let newest = resident.max(parked).max(written);
        if let Some(g) = newest {
            if g > generation {
                return Ok(if written.map_or(false, |w| w >= g) {
                    HomeWrite::AlreadyNewer
                } else {
                    HomeWrite::HeldByCache
                });
            }
        }
        self.reader
            .write_sectors(sectors, data)
            .map_err(|_| ())?;
        self.written.lock().insert(block, generation);
        // The journal image is the home content now: a resident/limbo copy
        // at or below it must not keep serving (or flushing) older bytes.
        let mut cache = self.inner.lock();
        let mut limbo = self.limbo.lock();
        if let Some(e) = cache.blocks.get_mut(&block) {
            if e.generation <= generation {
                e.data.clear();
                e.data.extend_from_slice(data);
                e.generation = generation;
                e.dirty = false;
            }
        }
        if limbo.get(&block).map_or(false, |l| l.generation <= generation) {
            limbo.remove(&block);
        }
        Ok(HomeWrite::Written)
    }

    pub fn read_block(&self, block: u32, buf: &mut [u8]) -> Result<(), ()> {
        {
            let mut cache = self.inner.lock();
            if let Some(cached) = cache.blocks.get(&block) {
                buf.copy_from_slice(&cached.data);
                cache.last_block = Some(block);
                return Ok(());
            }
        }

        // Journal limbo first: a dirty block evicted while home writes
        // are deferred lives there, not on disk yet.
        let from_limbo = { self.limbo.lock().remove(&block) };
        let entry = match from_limbo {
            Some(l) => CachedBlock {
                data: l.data,
                dirty: true,
                generation: l.generation,
            },
            None => {
                let mut data = Vec::new();
                data.resize(self.block_size as usize, 0);
                // Read the requested block using a single multi-sector DMA transfer
                let sectors_per_block = self.block_size / 512;
                let start_sector = (block as u64) * (sectors_per_block as u64);
                if self.reader.read_sectors(start_sector, &mut data).is_err() {
                    return Err(());
                }
                CachedBlock {
                    data,
                    dirty: false,
                    generation: 0,
                }
            }
        };

        // Check if readahead is appropriate
        let (is_sequential, ra_count) = {
            let cache = self.inner.lock();
            let seq = cache.last_block.map_or(false, |last| block == last.wrapping_add(1));
            let mut count = 0;
            if seq {
                const READAHEAD_BLOCKS: u32 = 4;
                while count < READAHEAD_BLOCKS {
                    // Never wrap past the u32 cache key space.
                    let Some(next) = block.checked_add(1 + count) else { break };
                    if cache.blocks.contains_key(&next) {
                        break;
                    }
                    count += 1;
                }
            }
            (seq, count)
        };

        let mut ra_blocks = Vec::new();
        if entry.generation == 0 && is_sequential && ra_count > 0 {
            let ra_start = block + 1;
            let mut ra_data = Vec::new();
            ra_data.resize((ra_count * self.block_size) as usize, 0);
            let sectors_per_block = self.block_size / 512;
            let ra_sector = (ra_start as u64) * (sectors_per_block as u64);
            if self.reader.read_sectors(ra_sector, &mut ra_data).is_ok() {
                for i in 0..ra_count {
                    let offset = (i * self.block_size) as usize;
                    let bdata = ra_data[offset..offset + self.block_size as usize].to_vec();
                    let bnum = ra_start + i;
                    ra_blocks.push((bnum, bdata));
                }
            }
        }

        // Insert atomically: merge with any copy that appeared while the
        // device read was in flight (a concurrent writer or a limbo
        // re-take), keep the newest generation, and serve `buf` from the
        // resident copy -- this reader never overwrites a newer entry.
        let to_flush = {
            let mut cache = self.inner.lock();
            let mut entry = entry;
            {
                let mut limbo = self.limbo.lock();
                if let Some(l) = limbo.remove(&block) {
                    if l.generation > entry.generation {
                        entry = CachedBlock {
                            data: l.data,
                            dirty: true,
                            generation: l.generation,
                        };
                    }
                }
            }
            Self::install(&mut cache, block, entry);
            if let Some(resident) = cache.blocks.get(&block) {
                buf.copy_from_slice(&resident.data);
            }
            cache.last_block = Some(block);

            for (bnum, bdata) in ra_blocks {
                Self::install(&mut cache, bnum, CachedBlock {
                    data: bdata,
                    dirty: false,
                    generation: 0,
                });
            }

            self.collect_evictions(&mut cache)
        };

        // Eviction write-back is best-effort: a failed block stays dirty
        // (restore_dirty) for the next sync to retry.
        let _ = self.flush_blocks(&to_flush);
        Ok(())
    }

    /// Read `buf.len() / block_size` consecutive blocks starting at
    /// `first` into `buf` (len must be a block multiple): one device
    /// read per cache-miss run instead of one per block. Used by the
    /// ext4 aligned fast path (fault-around bulk reads).
    pub fn read_blocks_into(&self, first: u32, buf: &mut [u8]) -> Result<(), ()> {
        let bs = self.block_size as usize;
        debug_assert!(buf.len() % bs == 0);
        let nblocks = (buf.len() / bs) as u32;
        if nblocks == 0 {
            return Ok(());
        }
        // Every block in the run must be a valid u32 cache key; wrapping
        // would silently read/insert the wrong blocks.
        if first.checked_add(nblocks - 1).is_none() {
            return Err(());
        }
        let sectors_per_block = (self.block_size / 512) as u64;

        // Phase 1: cache hits + limbo takes (per-block brief locks).
        let mut miss_runs: Vec<(u32, u32)> = Vec::new(); // (start_block, count)
        for i in 0..nblocks {
            let blk = first + i;
            let off = (i as usize) * bs;
            let hit = {
                let cache = self.inner.lock();
                if let Some(cached) = cache.blocks.get(&blk) {
                    buf[off..off + bs].copy_from_slice(&cached.data);
                    true
                } else {
                    false
                }
            };
            if hit {
                continue;
            }
            // Limbo (journal-deferred dirty): take + serve + reinsert dirty.
            let limbo_data = {
                let mut limbo = self.limbo.lock();
                limbo.remove(&blk)
            };
            if let Some(l) = limbo_data {
                let mut cache = self.inner.lock();
                Self::install(&mut cache, blk, CachedBlock {
                    data: l.data,
                    dirty: true,
                    generation: l.generation,
                });
                if let Some(resident) = cache.blocks.get(&blk) {
                    buf[off..off + bs].copy_from_slice(&resident.data);
                }
                continue;
            }
            // Miss: extend or start a run.
            match miss_runs.last_mut() {
                Some((start, count)) if *start as u64 + *count as u64 == blk as u64 => *count += 1,
                _ => miss_runs.push((blk, 1)),
            }
        }

        // Phase 2: one device read per miss run, straight into buf.
        let mut fetched: Vec<(u32, Vec<u8>)> = Vec::new();
        for (start_blk, count) in &miss_runs {
            let run_off = ((start_blk - first) as usize) * bs;
            let run_len = (*count as usize) * bs;
            let sector = (*start_blk as u64) * sectors_per_block;
            self.reader
                .read_sectors(sector, &mut buf[run_off..run_off + run_len])
                .map_err(|_| ())?;
            for j in 0..*count {
                let b = start_blk + j;
                let o = run_off + (j as usize) * bs;
                fetched.push((b, buf[o..o + bs].to_vec()));
            }
        }

        // Phase 3: insert fetched blocks, evict as needed. Device copies are
        // generation 0, so an entry that appeared while the device read was
        // in flight always wins; when it does, `buf` is re-served from the
        // resident copy -- the caller must never receive a device copy older
        // than what the cache already holds (same rule as `read_block`).
        let to_flush = {
            let mut cache = self.inner.lock();
            {
                let mut limbo = self.limbo.lock();
                for (bnum, bdata) in fetched {
                    let mut entry = CachedBlock {
                        data: bdata,
                        dirty: false,
                        generation: 0,
                    };
                    // A dirty copy parked in limbo is newer than the device.
                    if let Some(l) = limbo.remove(&bnum) {
                        if l.generation > entry.generation {
                            entry = CachedBlock {
                                data: l.data,
                                dirty: true,
                                generation: l.generation,
                            };
                        }
                    }
                    let entry_generation = entry.generation;
                    let installed = Self::install(&mut cache, bnum, entry);
                    // `buf` holds the device copy. Re-serve it unless the
                    // installed entry *is* that device copy (generation 0).
                    if !installed || entry_generation != 0 {
                        if let Some(resident) = cache.blocks.get(&bnum) {
                            let off = ((bnum - first) as usize) * bs;
                            buf[off..off + bs].copy_from_slice(&resident.data);
                        }
                    }
                }
            }
            cache.last_block = Some(first + nblocks - 1);
            self.collect_evictions(&mut cache)
        };
        // Eviction write-back is best-effort: a failed block stays dirty
        // (restore_dirty) for the next sync to retry.
        let _ = self.flush_blocks(&to_flush);
        Ok(())
    }

    pub fn write_block(&self, block: u32, buf: &[u8]) -> Result<(), ()> {
        let mut data = Vec::new();
        data.extend_from_slice(buf);

        let to_flush = {
            let mut cache = self.inner.lock();
            // Stamp the write while holding the cache lock: stamp order then
            // *is* install order, so the limbo copy removed below -- it can
            // only have been created under an earlier lock hold -- is always
            // older than this write. A newer dirty version is never dropped
            // and an older write can never install over it.
            let generation = self.next_generation();
            // This write is the newest version: any limbo copy is older and
            // must not survive to be flushed later. Lock order everywhere is
            // cache -> limbo.
            let _ = self.limbo.lock().remove(&block);
            Self::install(&mut cache, block, CachedBlock {
                data,
                dirty: true,
                generation,
            });
            cache.last_block = Some(block);
            self.collect_evictions(&mut cache)
        };

        // Eviction write-back is best-effort: a failed block stays dirty
        // (restore_dirty) for the next sync to retry.
        let _ = self.flush_blocks(&to_flush);
        Ok(())
    }

    /// Evict LRU entries until the cache is within its bound. Dirty entries
    /// always move to limbo (newest generation wins) so there is exactly one
    /// authoritative copy per block; non-deferred evictions are returned for
    /// an immediate write-back.
    fn collect_evictions(&self, cache: &mut CacheInner) -> Vec<u32> {
        let mut to_flush = Vec::new();
        // Bound the scan: stale `order` entries (blocks already removed)
        // must not make this loop unbounded.
        let mut remaining = cache.order.len();
        while cache.blocks.len() > MAX_CACHED_BLOCKS && remaining > 0 {
            remaining -= 1;
            let Some(oldest) = cache.order.pop_front() else { break };
            let Some(cached) = cache.blocks.remove(&oldest) else { continue };
            if cached.dirty {
                {
                    let mut limbo = self.limbo.lock();
                    let keep_existing = matches!(
                        limbo.get(&oldest),
                        Some(existing) if existing.generation >= cached.generation
                    );
                    if !keep_existing {
                        limbo.insert(oldest, LimboBlock {
                            data: cached.data,
                            generation: cached.generation,
                        });
                    }
                }
                if !self.defer_dirty() {
                    to_flush.push(oldest);
                }
            }
        }
        to_flush
    }

    /// Write the newest copy of each block in `blocks` to its home
    /// location. Serialised by `writeback`, and the copy written is chosen
    /// under the cache/limbo locks: an older version is never written after
    /// a newer one.
    ///
    /// Returns `Err(())` if any block's write failed (its dirt is kept via
    /// [`restore_dirty`] for the next sync). Eviction callers ignore the
    /// result — a failed eviction write-back is retried by the next sync;
    /// the per-file fsync path ([`sync_blocks`]) reports it to the caller.
    fn flush_blocks(&self, blocks: &[u32]) -> Result<(), ()> {
        if blocks.is_empty() {
            return Ok(());
        }
        let _wb = self.writeback.lock();
        let sectors_per_block = (self.block_size / 512) as u64;
        let mut failed = false;
        for &block in blocks {
            if self.defer_dirty() {
                // The journal took ownership of home writes: leave the rest
                // parked in limbo for drain_dirty/checkpoint.
                return Ok(());
            }
            // Durable device generation for this block (survives eviction).
            // Taken on its own, never while holding inner/limbo.
            let already_written = self.written.lock().get(&block).copied();
            let write = {
                let mut cache = self.inner.lock();
                let cache_gen = cache.blocks.get(&block).map(|e| e.generation);
                let mut limbo = self.limbo.lock();
                match limbo.get(&block).map(|l| l.generation) {
                    Some(limbo_gen) if cache_gen.map_or(true, |cg| limbo_gen >= cg) => {
                        let l = limbo.remove(&block).unwrap();
                        // Drop the older cache copy (if any) so it can never
                        // be flushed after this one.
                        if cache_gen.is_some() {
                            cache.blocks.remove(&block);
                        }
                        // A newer version is already on the device: this
                        // limbo copy is superseded, never write it.
                        if already_written.map_or(true, |w| w < l.generation) {
                            Some((l.generation, l.data))
                        } else {
                            None
                        }
                    }
                    Some(_) => {
                        // A newer cache copy supersedes this limbo entry.
                        limbo.remove(&block);
                        None
                    }
                    None => None,
                }
            };
            if let Some((generation, data)) = write {
                if self
                    .reader
                    .write_sectors((block as u64) * sectors_per_block, &data)
                    .is_err()
                {
                    // Keep the dirt for the next sync instead of losing it --
                    // and never shadow a newer copy: `restore_dirty` keeps the
                    // newest version per block in cache or limbo.
                    self.restore_dirty(block, generation, data);
                    failed = true;
                } else {
                    self.written.lock().insert(block, generation);
                }
            }
        }
        if failed {
            Err(())
        } else {
            Ok(())
        }
    }

    /// Write the newest dirty copy of each listed block straight home: the
    /// per-file fsync/fdatasync path on a non-journaled filesystem. In
    /// defer mode the journal layer owns home writes, so this is a no-op
    /// there (the journaled per-file path in `Ext4Fs::sync_blocks` handles
    /// that case). Blocks with no dirty copy are already durable and cost
    /// nothing.
    pub fn sync_blocks(&self, blocks: &[u32]) -> Result<(), ()> {
        if self.defer_dirty() {
            return Ok(());
        }
        self.flush_blocks(blocks)
    }

    pub fn sync(&self) -> Result<(), ()> {
        if self.defer_dirty() {
            // The journal layer owns flush ordering (commit -> checkpoint).
            return Ok(());
        }
        // Serialise with every other writeback of this cache and snapshot
        // while holding it: a newer version can then only be written by a
        // later mutex holder, never before an older one.
        let _wb = self.writeback.lock();
        // Re-check under the guard: `sync_deferred_exclusive` toggles defer
        // off while it holds `writeback`, so a sync that waited out that
        // window must not flush when the mode was restored to deferred.
        if self.defer_dirty() {
            return Ok(());
        }
        self.sync_locked()
    }

    /// Flush the cache with deferred home-write mode temporarily off, while
    /// holding `writeback` across the toggle. The journal's post-checkpoint
    /// window (drain -> commit -> checkpoint -> flush) must not let an
    /// eviction or another sync slip in between with defer off: the toggle
    /// and the flush are one critical section against every other writeback.
    pub fn sync_deferred_exclusive(&self) -> Result<(), ()> {
        let _wb = self.writeback.lock();
        let was = self.defer_dirty.swap(false, Ordering::AcqRel);
        let r = self.sync_locked();
        self.defer_dirty.store(was, Ordering::Release);
        r
    }

    /// Body of [`sync`] / [`sync_deferred_exclusive`]; the caller holds
    /// `writeback`.
    fn sync_locked(&self) -> Result<(), ()> {
        let mut to_flush: BTreeMap<u32, (u64, Vec<u8>)> = BTreeMap::new();
        {
            let mut cache = self.inner.lock();
            let mut limbo = self.limbo.lock();
            for (block, entry) in cache.blocks.iter_mut() {
                if entry.dirty {
                    entry.dirty = false;
                    to_flush.insert(*block, (entry.generation, entry.data.clone()));
                }
            }
            for (block, l) in core::mem::take(&mut *limbo) {
                // Revalidate under the locks: only a limbo copy that is
                // strictly newer than every other known copy may be queued.
                // A newer resident copy (dirty stays dirty, clean stays
                // clean) is left untouched -- writing the older limbo copy
                // after it would resurrect an old version on the device.
                let queued = to_flush.get(&block).map(|(g, _)| *g);
                let resident = cache.blocks.get(&block).map(|e| e.generation);
                if queued.max(resident).map_or(true, |g| l.generation > g) {
                    // The limbo copy is the newest: adopt it into the
                    // cache so later reads cannot serve the older one.
                    if let Some(entry) = cache.blocks.get_mut(&block) {
                        if entry.generation < l.generation {
                            entry.data = l.data.clone();
                            entry.generation = l.generation;
                            entry.dirty = false;
                        }
                    }
                    to_flush.insert(block, (l.generation, l.data));
                }
            }
        }

        let sectors_per_block = (self.block_size / 512) as u64;
        let mut failed = false;
        for (block, (generation, data)) in to_flush {
            // A newer version is already on the device (written by an
            // earlier holder, possibly evicted since): this snapshot is
            // superseded -- writing it would regress the device.
            if self
                .written
                .lock()
                .get(&block)
                .copied()
                .map_or(false, |w| w >= generation)
            {
                continue;
            }
            if self
                .reader
                .write_sectors((block as u64) * sectors_per_block, &data)
                .is_err()
            {
                self.restore_dirty(block, generation, data);
                failed = true;
            } else {
                self.written.lock().insert(block, generation);
            }
        }
        if failed {
            Err(())
        } else {
            Ok(())
        }
    }

    /// Put a dirty copy that could not be written back, keeping the newest
    /// version per block.
    fn restore_dirty(&self, block: u32, generation: u64, data: Vec<u8>) {
        let mut cache = self.inner.lock();
        if let Some(entry) = cache.blocks.get_mut(&block) {
            if entry.generation == generation && !entry.dirty {
                entry.dirty = true;
            } else if entry.generation < generation {
                entry.data = data;
                entry.generation = generation;
                entry.dirty = true;
            }
            return;
        }
        let mut limbo = self.limbo.lock();
        let keep_existing = matches!(
            limbo.get(&block),
            Some(existing) if existing.generation >= generation
        );
        if !keep_existing {
            limbo.insert(block, LimboBlock { data, generation });
        }
    }
}
