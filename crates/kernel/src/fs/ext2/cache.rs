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
            block_size,
            reader,
        }
    }

    pub fn read_block(&self, block: u32, buf: &mut [u8]) -> Result<(), ()> {
        let (cached_data, need_read) = {
            let mut cache = self.inner.lock();
            if let Some(cached) = cache.blocks.get(&block) {
                let d = cached.data.clone();
                cache.last_block = Some(block);
                (Some(d), false)
            } else {
                (None, true)
            }
        };

        if let Some(data) = cached_data {
            buf.copy_from_slice(&data);
            return Ok(());
        }

        let mut data = Vec::new();
        data.resize(self.block_size as usize, 0);

        // Read the requested block using a single multi-sector DMA transfer
        let sectors_per_block = self.block_size / 512;
        let start_sector = (block as u64) * (sectors_per_block as u64);

        self.reader.read_sectors(start_sector, &mut data).map_err(|_| ())?;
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
        if is_sequential && ra_count > 0 {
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
            cache.blocks.insert(block, CachedBlock { data, dirty: false });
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
                let start_sector = (oldest as u64) * (sectors_per_block as u64);
                to_flush.push((start_sector, cached.data));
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
        let to_flush = {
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

        for (start_sector, data) in to_flush {
            self.reader.write_sectors(start_sector, &data).map_err(|_| ())?;
        }
        Ok(())
    }
}
