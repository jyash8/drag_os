use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::Arc;
use alloc::vec::Vec;
use crate::arch::sync::spinlock::SpinLock;
use crate::fs::reader::SectorReader;

// 4096 blocks * 4KiB = 16 MiB cache. In a 2GB RAM system with a 256 MiB kernel heap,
// 16 MiB caches hot binaries, shared libs, and assets without disk thrashing.
const MAX_CACHED_BLOCKS: usize = 4096;

pub struct CachedBlock {
    pub data: Vec<u8>,
    pub dirty: bool,
}

struct CacheInner {
    blocks: BTreeMap<u32, CachedBlock>,
    order: VecDeque<u32>,
    last_block: Option<u32>,
}

pub struct BlockCache {
    inner: SpinLock<CacheInner>,
    /// JBD2 journaling (ext4 only): when set, dirty blocks are never
    /// flushed to their home location by eviction/sync — evicted dirty
    /// blocks move to `limbo`, `sync()` becomes a no-op, and the journal
    /// layer drives home writes explicitly (see fs/ext4/jbd2.rs).
    defer_dirty: core::sync::atomic::AtomicBool,
    limbo: SpinLock<BTreeMap<u32, Vec<u8>>>,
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
            defer_dirty: core::sync::atomic::AtomicBool::new(false),
            limbo: SpinLock::named("BlockCacheLimbo", BTreeMap::new()),
            block_size,
            reader,
        }
    }

    pub fn set_defer_dirty(&self, v: bool) {
        self.defer_dirty.store(v, core::sync::atomic::Ordering::Release);
    }

    pub fn defer_dirty(&self) -> bool {
        self.defer_dirty.load(core::sync::atomic::Ordering::Acquire)
    }

    /// Collect every dirty block (cache + limbo) and mark them clean.
    /// Used by the journal layer to snapshot a commit's payload.
    pub fn drain_dirty(&self) -> BTreeMap<u32, Vec<u8>> {
        let mut out = BTreeMap::new();
        {
            let mut limbo = self.limbo.lock();
            out.append(&mut *limbo);
        }
        {
            let mut cache = self.inner.lock();
            for (blk, entry) in cache.blocks.iter_mut() {
                if entry.dirty {
                    entry.dirty = false;
                    out.insert(*blk, entry.data.clone());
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

    pub fn read_block(&self, block: u32, buf: &mut [u8]) -> Result<(), ()> {
        {
            let mut cache = self.inner.lock();
            if let Some(cached) = cache.blocks.get(&block) {
                buf.copy_from_slice(&cached.data);
                cache.last_block = Some(block);
                return Ok(());
            }
        }

        let mut data = Vec::new();
        data.resize(self.block_size as usize, 0);

        // Read the requested block using a single multi-sector DMA transfer
        let sectors_per_block = self.block_size / 512;
        let start_sector = (block as u64) * (sectors_per_block as u64);

        // Journal limbo first: a dirty block evicted while home writes
        // are deferred lives there, not on disk yet.
        let from_limbo = {
            let mut limbo = self.limbo.lock();
            match limbo.remove(&block) {
                Some(d) => {
                    data = d;
                    true
                }
                None => false,
            }
        };
        if !from_limbo {
            self.reader.read_sectors(start_sector, &mut data).map_err(|_| ())?;
        }
        buf.copy_from_slice(&data);

        // Check if readahead is appropriate
        let (is_sequential, mut ra_count) = {
            let cache = self.inner.lock();
            let seq = cache.last_block.map_or(false, |last| block == last.wrapping_add(1));
            let mut count = 0;
            if seq {
                const READAHEAD_BLOCKS: u32 = 4;
                while count < READAHEAD_BLOCKS && !cache.blocks.contains_key(&(block + 1 + count)) {
                    count += 1;
                }
            }
            (seq, count)
        };

        let mut ra_blocks = Vec::new();
        if !from_limbo && is_sequential && ra_count > 0 {
            let ra_start = block + 1;
            let mut ra_data = Vec::new();
            ra_data.resize((ra_count * self.block_size) as usize, 0);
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

        // Now acquire lock to insert into cache and handle eviction
        let to_evict = {
            let mut cache = self.inner.lock();
            cache.blocks.insert(block, CachedBlock { data, dirty: from_limbo });
            cache.order.push_back(block);
            cache.last_block = Some(block);

            for (bnum, bdata) in ra_blocks {
                if !cache.blocks.contains_key(&bnum) {
                    cache.blocks.insert(bnum, CachedBlock { data: bdata, dirty: false });
                    cache.order.push_back(bnum);
                }
            }

            self.collect_evictions(&mut cache)
        };

        self.flush_evicted(to_evict);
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
        let sectors_per_block = (self.block_size / 512) as u64;

        // Phase 1: cache hits + limbo takes (per-block brief locks).
        let mut miss_runs: Vec<(u32, u32)> = Vec::new(); // (start_block, count)
        for i in 0..nblocks {
            let blk = first + i;
            let off = (i as usize) * bs;
            let hit = {
                let mut cache = self.inner.lock();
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
            if let Some(d) = limbo_data {
                buf[off..off + bs].copy_from_slice(&d);
                let mut cache = self.inner.lock();
                cache.blocks.insert(blk, CachedBlock { data: d, dirty: true });
                cache.order.push_back(blk);
                continue;
            }
            // Miss: extend or start a run.
            match miss_runs.last_mut() {
                Some((start, count)) if *start + *count == blk => *count += 1,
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

        // Phase 3: insert fetched blocks, evict as needed.
        let to_evict = {
            let mut cache = self.inner.lock();
            for (bnum, bdata) in fetched {
                if !cache.blocks.contains_key(&bnum) {
                    cache.blocks.insert(bnum, CachedBlock { data: bdata, dirty: false });
                    cache.order.push_back(bnum);
                }
            }
            cache.last_block = Some(first + nblocks - 1);
            self.collect_evictions(&mut cache)
        };
        self.flush_evicted(to_evict);
        Ok(())
    }

    pub fn write_block(&self, block: u32, buf: &[u8]) -> Result<(), ()> {
        let mut data = Vec::new();
        data.extend_from_slice(buf);

        let to_evict = {
            let mut cache = self.inner.lock();
            let fresh = !cache.blocks.contains_key(&block);
            cache.blocks.insert(block, CachedBlock { data, dirty: true });
            if fresh {
                cache.order.push_back(block);
            }
            cache.last_block = Some(block);
            self.collect_evictions(&mut cache)
        };

        self.flush_evicted(to_evict);
        Ok(())
    }

    fn collect_evictions(&self, cache: &mut CacheInner) -> Vec<(u64, Vec<u8>)> {
        let mut to_flush = Vec::new();
        let sectors_per_block = self.block_size / 512;
        while cache.blocks.len() > MAX_CACHED_BLOCKS {
            let Some(oldest) = cache.order.pop_front() else { break };
            let Some(cached) = cache.blocks.remove(&oldest) else { continue };
            if cached.dirty {
                if self.defer_dirty() {
                    // Journal owns the home write: park it in limbo.
                    self.limbo.lock().insert(oldest, cached.data);
                } else {
                    let start_sector = (oldest as u64) * (sectors_per_block as u64);
                    to_flush.push((start_sector, cached.data));
                }
            }
        }
        to_flush
    }

    fn flush_evicted(&self, to_flush: Vec<(u64, Vec<u8>)>) {
        for (start_sector, data) in to_flush {
            let _ = self.reader.write_sectors(start_sector, &data);
        }
    }

    pub fn sync(&self) -> Result<(), ()> {
        if self.defer_dirty() {
            // The journal layer owns flush ordering (commit -> checkpoint).
            return Ok(());
        }
        let mut to_flush = {
            let mut cache = self.inner.lock();
            let sectors_per_block = self.block_size / 512;
            let mut list = Vec::new();
            for (block, cached) in cache.blocks.iter_mut() {
                if cached.dirty {
                    let start_sector = (*block as u64) * (sectors_per_block as u64);
                    list.push((start_sector, cached.data.clone()));
                    cached.dirty = false;
                }
            }
            list
        };
        // Any limbo residents (defer was on when they were evicted) flush
        // now that defer is off.
        {
            let sectors_per_block = self.block_size / 512;
            let taken = core::mem::take(&mut *self.limbo.lock());
            for (blk, data) in taken {
                to_flush.push(((blk as u64) * (sectors_per_block as u64), data));
            }
        }

        for (start_sector, data) in to_flush {
            self.reader.write_sectors(start_sector, &data).map_err(|_| ())?;
        }
        Ok(())
    }
}
