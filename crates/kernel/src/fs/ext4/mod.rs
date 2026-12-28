// ext4 filesystem driver — main module
//
// This module provides read-only ext4 filesystem support. It is structurally
// parallel to the existing ext2 driver (`kernel/src/fs/ext2`) and implements
// the same `FileNode` trait from `kernel/src/fs/vfs.rs`.
//
// # Status
//   Scaffolded — on-disk structures and module skeleton are complete.
//   Implementation of I/O methods is deferred.
//
// # Architecture
//   Ext4Fs     — filesystem-level state: superblock, block cache, geometry.
//   Ext4Node   — per-file/dir handle implementing the VFS `FileNode` trait.
//
// # Key differences from the ext2 driver
//   - Extent trees instead of indirect block maps (i_block reinterpretation).
//   - 64-bit block addresses (INCOMPAT_64BIT + 64-byte group descriptors).
//   - Larger inodes (256+ bytes) with nanosecond timestamps and checksums.
//   - htree-indexed directories (transparent; linear scan works as fallback).
//   - Journal (JBD2) — mount-time crash recovery replays committed
//     transactions (jbd2.rs); our own writes are not journaled.

#![allow(unused)]

pub mod crc32c;
pub mod extents;
pub mod jbd2;
pub mod structs;

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::mem::size_of;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::sync::spinlock::{SleepMutex, SpinLock};
use crate::syscalls::Stat;
use crate::errno::sys::{EIO, EISDIR, ENOENT, ENOTDIR};

/// Write one linear directory entry at `off` in a block buffer.
fn write_dirent(buf: &mut [u8], off: usize, ino: u32, rec_len: u16, file_type: u8, name: &[u8]) {
    buf[off..off + 4].copy_from_slice(&ino.to_le_bytes());
    buf[off + 4..off + 6].copy_from_slice(&rec_len.to_le_bytes());
    buf[off + 6] = name.len() as u8;
    buf[off + 7] = file_type;
    buf[off + 8..off + 8 + name.len()].copy_from_slice(name);
}

fn current_time_sec() -> u32 {
    let nanos = crate::time::realtime_nanos();
    let sec = if nanos > 0 {
        (nanos / 1_000_000_000) as u32
    } else {
        0
    };
    if sec == 0 {
        1725838000
    } else {
        sec
    }
}
use crate::fs::ext2::cache::BlockCache;
use crate::fs::reader::SectorReader;
use crate::fs::vfs::FileNode;
use crate::memory::dsocache;
use shared::boot::boot_info::HHDM_BASE;
use shared::memory::address::PAGE_SIZE;

use structs::*;

// ── Filesystem handle ────────────────────────────────────────────────────────

pub struct Ext4Fs {
    pub superblock: SleepMutex<Superblock>,
    /// Serialises the allocator's bitmap/descriptor/superblock
    /// read-modify-write sequences (`alloc_block`, `alloc_inode`,
    /// `free_block`, `free_inode`).
    ///
    /// Each of those reads a bitmap block, flips one bit, stores the bitmap
    /// back, and then updates the group descriptor and superblock counts.
    /// Without one guard spanning the whole sequence two allocators read the
    /// same bitmap, both see the same bit free, and both hand out the same
    /// block/inode (the second bitmap store also erases the first one's bit);
    /// two frees can double-count the same bit.
    ///
    /// It must be a *separate* lock from `superblock`: `commit_bitmap`
    /// re-locks the superblock through `has_metadata_csum`/`csum_seed`, so
    /// extending the superblock guard over the RMW would self-deadlock.
    /// Lock order: node inode mutex -> alloc_lock -> superblock. It is never
    /// taken while the superblock is held, and nothing takes an inode mutex
    /// while holding it.
    alloc_lock: SleepMutex<()>,
    pub block_size: u32,
    pub inode_size: u32,
    pub groups_count: u32,
    pub desc_size: u32,
    pub is_64bit: bool,
    pub cache: Arc<BlockCache>,
    /// The byte source this filesystem reads from. Kept alongside the
    /// cache so a metadata read that fails its checksum can be re-read
    /// directly (bypassing a possibly stale/corrupt cache entry) and,
    /// when the fresh copy verifies, re-installed into the cache.
    pub reader: Arc<dyn SectorReader>,
    /// Total blocks in the filesystem, cached at mount. `read_block` /
    /// `read_blocks_into` reject any request at or past it, so a bogus
    /// block number from a corrupt inode or group descriptor fails the
    /// read instead of being truncated to a 32-bit cache key and
    /// returning some other object's bytes. Geometry is immutable after
    /// mount, so the copy cannot go stale.
    pub total_blocks: u64,
    /// An id that is unique among the mounted filesystems.
    ///
    /// The DSO cache is keyed by (cache id, page offset), and the cache id
    /// used to be the inode number -- which is only unique *within* one
    /// filesystem. The guest mounts two of them (the root image and
    /// disk2.img), so the same (inode, offset) named two different files,
    /// and a page of one could be served for the other. The dynamic loader
    /// reads its libraries through this path, and a page of zeros from the
    /// wrong filesystem is what made it dereference a null pointer.
    pub fs_id: u64,
    /// An id that is unique among the mounted filesystems, reported as
    /// `st_dev`.
    ///
    /// glibc's loader dedups loaded objects on `(st_dev, st_ino)`, and inode
    /// numbers are only unique within one filesystem: the root image and
    /// disk2.img both number from one, so with every `st_dev` at 0 the second
    /// library was never mapped. Allocated once per mounted instance from
    /// `vfs::next_fs_dev`; a second mount of the same image gets its own id
    /// (each mount has an independent cache, so a shared id could dedup a
    /// stale copy -- a double map is safe, a wrong one is not).
    pub dev_id: u64,
    /// Live JBD2 journal (opened at mount; `None` for read-only loopback
    /// mounts and filesystems without an on-device journal). When present,
    /// `sync_all` commits dirty blocks through the journal first and the
    /// block cache defers home writes (see jbd2.rs).
    pub journal: SleepMutex<Option<jbd2::Journal>>,
}

impl Ext4Fs {
    /// Try to mount an ext4 filesystem from the block device.
    ///
    /// Reads the superblock at offset 1024, validates the geometry and
    /// feature flags, and initialises the filesystem handle.
    ///
    /// Returns `None` if the superblock is not ext4, is invalid, or uses
    /// incompat features we do not support.
    pub fn new() -> Option<Arc<Self>> {
        Self::mount(Arc::new(crate::fs::reader::GlobalReader), true)
    }

    /// Open an ext4 filesystem from a `SectorReader`. Used for loopback mounts
    /// where the filesystem lives in a file rather than on the block device.
    pub fn open(reader: Arc<dyn SectorReader>) -> Option<Arc<Self>> {
        Self::mount(reader, false)
    }

    /// Open an ext4 filesystem read-write from a `SectorReader` (root disk).
    pub fn open_rw(reader: Arc<dyn SectorReader>) -> Option<Arc<Self>> {
        Self::mount(reader, true)
    }

    /// Shared mount path for `new`/`open`: read + validate the
    /// superblock, then hand off to `finish_mount`. `writable` selects
    /// whether a live journal is kept for the write path.
    fn mount(reader: Arc<dyn SectorReader>, writable: bool) -> Option<Arc<Self>> {
        // Read 2 sectors (1024 bytes) starting at byte offset 1024.
        let mut buf = alloc::vec![0u8; 1024];
        reader.read_sectors(2, &mut buf).ok()?;

        let sb = unsafe { core::ptr::read_unaligned(buf.as_ptr() as *const Superblock) };

        // Geometry first: validate() is what makes the block/inode
        // arithmetic below and in every later read safe (non-zero
        // divisors, a bounded shift, an inode size that divides a block).
        if let Err(why) = sb.validate() {
            crate::dprintln!("[ext4] invalid superblock: {}", why);
            return None;
        }

        // Then integrity: the checksum covers s_block[0..0x3FC] and is
        // computed with no filesystem seed mixed in. A mismatch means the
        // 1024-byte read did not return the superblock that is on disk --
        // every field above was then parsed from whatever bytes did come
        // back, so the mount must not proceed on them.
        if sb.has_metadata_csum() {
            let stored = sb.checksum;
            let calc = crc32c::checksum(!0u32, &buf[..0x3FC]);
            if stored != calc {
                crate::dprintln!(
                    "[ext4] superblock checksum mismatch: stored={:#x} computed={:#x}",
                    stored,
                    calc
                );
                return None;
            }
        }

        // Reject features we do not understand.
        //
        // The set below covers every INCOMPAT bit a stock `mkfs.ext4` turns
        // on, so a normal host-created ext4 image mounts as-is. On a 4K-block
        // default image that is exactly 0x32C2:
        //   FILETYPE|EXTENTS|64BIT|FLEX_BG|ORPHAN_FILE|CSUM_SEED
        //
        // Notes on the less obvious bits:
        //
        //   CSUM_SEED (0x2000) — a per-filesystem checksum seed stored in the
        //     superblock rather than one derived from the UUID. Handled by
        //     `Ext4Fs::csum_seed`; see the metadata-checksum section below.
        //   RECOVER (0x0004)  — filesystem needs JBD2 replay. finish_mount
        //     replays the journal before the fs is handed out; if replay
        //     cannot complete the mount is refused.
        //   ORPHAN_FILE (0x1000) — the orphan list lives in a dedicated
        //     inode instead of s_last_orphan. The read path never consults
        //     it, and our unlink frees blocks/inodes synchronously rather
        //     than tracking orphans, so ignoring the file is safe: the only
        //     semantics we skip are crash-time orphan cleanup, which this
        //     driver never relied on (it writes no orphan list at all).
        //
        // Note that htree/dir_index is *not* gated here: it lives in the
        // COMPAT field (EXT4_FEATURE_COMPAT_DIR_INDEX = 0x0020) and does not
        // affect the on-disk layout we walk. `iter_dir` handles indexed
        // directories transparently because it linearly scans blocks and
        // skips the `inode == 0` fake dirent an htree root block begins with.
        //
        // Deliberately still rejected: INLINE_DATA (0x8000), EA_INODE
        // (0x0400), LARGEDIR (0x4000) and META_BG (0x0010). The first three
        // move file data or metadata out of the inode's extent tree and need
        // real support, not a flag. META_BG relocates the group descriptor
        // table into per-meta-group blocks; read_group_desc addresses a
        // single contiguous primary GDT (gdt_block + g * desc_size /
        // block_size), which is only correct for the first meta group --
        // beyond it every descriptor read would target the wrong block.
        // Mounting such a filesystem would either fail every inode read in
        // the later groups (metadata_csum mismatch) or, without checksums,
        // parse data blocks as descriptors.
        const SUPPORTED_INCOMPAT: u32 = EXT4_FEATURE_INCOMPAT_FILETYPE
            | EXT4_FEATURE_INCOMPAT_EXTENTS
            | EXT4_FEATURE_INCOMPAT_64BIT
            | EXT4_FEATURE_INCOMPAT_FLEX_BG
            | EXT4_FEATURE_INCOMPAT_RECOVER
            | EXT4_FEATURE_INCOMPAT_ORPHAN_FILE
            | EXT4_FEATURE_INCOMPAT_CSUM_SEED;

        let unsupported = sb.feature_incompat & !SUPPORTED_INCOMPAT;
        if unsupported != 0 {
            crate::dprintln!(
                "[ext4] unsupported incompat features: {:#x}",
                unsupported
            );
            return None;
        }

        let block_size = sb.block_size();
        let inode_size = if sb.rev_level >= 1 { sb.inode_size as u32 } else { 128 };
        let groups_count = sb.group_count();
        let desc_size = sb.group_desc_size();
        let is_64bit = sb.is_64bit();
        let total_blocks = sb.blocks_count();

        let cache = Arc::new(BlockCache::new_with_reader(block_size, reader.clone()));

        Self::finish_mount(Arc::new(Self {
            superblock: SleepMutex::new(sb),
            alloc_lock: SleepMutex::named("ext4_alloc", ()),
            block_size,
            inode_size,
            groups_count,
            desc_size,
            is_64bit,
            cache,
            reader,
            total_blocks,
            fs_id: crate::fs::vfs::next_dso_id(),
            dev_id: crate::fs::vfs::next_fs_dev(),
            journal: SleepMutex::new(None),
        }), writable)
    }

    /// Post-construction mount step shared by `new`/`open`: replay a dirty
    /// JBD2 journal, then clear the ext4 RECOVER incompat bit on disk. A
    /// filesystem whose journal cannot be replayed is refused (`None`)
    /// rather than mounted in an inconsistent state.
    fn finish_mount(fs: Arc<Self>, writable: bool) -> Option<Arc<Self>> {
        let needs_recovery =
            fs.superblock.lock().feature_incompat & EXT4_FEATURE_INCOMPAT_RECOVER != 0;
        match jbd2::open(&fs) {
            Ok((journal, (txs, blks))) => {
                if txs > 0 || blks > 0 {
                    crate::dprintln!("[jbd2] replayed {} transaction(s), {} block(s)", txs, blks);
                }
                if writable {
                    if let Some(j) = journal {
                        *fs.journal.lock() = Some(j);
                    }
                    // From here on, home writes go through the journal:
                    // the cache must not flush dirty blocks directly.
                    fs.cache.set_defer_dirty(true);
                }
                if needs_recovery {
                    // Replay may have overwritten the superblock itself;
                    // refresh the in-memory copy from disk (through the
                    // cache, so replayed blocks are seen) before clearing
                    // RECOVER, or sync_all would write the stale
                    // pre-replay superblock back over the replayed one.
                    if fs.refresh_superblock().is_err() {
                        crate::dprintln!("[jbd2] failed to re-read superblock after replay");
                        return None;
                    }
                    fs.superblock.lock().feature_incompat &= !EXT4_FEATURE_INCOMPAT_RECOVER;
                    if fs.sync_all().is_err() {
                        crate::dprintln!("[jbd2] failed to persist recovered superblock");
                        return None;
                    }
                }
                Some(fs)
            }
            Err(()) => {
                crate::dprintln!("[jbd2] journal recovery failed; refusing dirty mount");
                None
            }
        }
    }

    /// Re-read the superblock from disk into the in-memory copy (through
    /// the block cache, so journal-replayed blocks are seen).
    fn refresh_superblock(&self) -> Result<(), ()> {
        let (sb_block, sb_offset) = if self.block_size == 1024 { (1, 0) } else { (0, 1024) };
        let mut buf = alloc::vec![0u8; self.block_size as usize];
        self.read_block(sb_block, &mut buf)?;
        if sb_offset + core::mem::size_of::<Superblock>() > buf.len() {
            return Err(());
        }
        let sb = unsafe { core::ptr::read_unaligned(buf[sb_offset..].as_ptr() as *const Superblock) };
        // The replayed superblock is about to become the in-memory truth
        // for every later read; a bad one must refuse the mount here.
        if sb.magic != EXT4_SUPER_MAGIC || sb.validate().is_err() {
            return Err(());
        }
        *self.superblock.lock() = sb;
        Ok(())
    }

    /// Read a full block into `buf` (which must be `block_size` bytes).
    ///
    /// The block number is bounds-checked against the filesystem's block
    /// count before the cast to the cache's 32-bit key: a block past the
    /// end can only come from a corrupt inode or descriptor, and both
    /// truncating it and reading it would return some other object's
    /// bytes.
    pub fn read_block(&self, block: u64, buf: &mut [u8]) -> Result<(), ()> {
        if buf.len() != self.block_size as usize
            || block > u32::MAX as u64
            || block >= self.total_blocks
        {
            return Err(());
        }
        self.cache.read_block(block as u32, buf)
    }

    /// Read consecutive blocks into `buf` (len must be a block multiple):
    /// one device read per cache-miss run (see BlockCache).
    pub fn read_blocks_into(&self, first_block: u64, buf: &mut [u8]) -> Result<(), ()> {
        let bs = self.block_size as usize;
        if buf.len() % bs != 0 {
            return Err(());
        }
        let nblocks = (buf.len() / bs) as u64;
        // The block cache keys blocks by u32, so the whole run -- not just
        // its first block -- has to be representable. Checking only
        // `first_block` let a run that straddles the 2^32 boundary wrap
        // inside the cache (`first + i` in u32) and silently return the
        // bytes of a low block for a high one.
        if first_block > u32::MAX as u64
            || first_block.checked_add(nblocks).map_or(true, |end| {
                end > self.total_blocks || end > (u32::MAX as u64) + 1
            })
        {
            return Err(());
        }
        self.cache.read_blocks_into(first_block as u32, buf)
    }

    /// Read a block straight from the sector reader, bypassing the block
    /// cache. Used only to re-read a metadata block whose cached copy
    /// failed its checksum: the cache may be the thing that is wrong, so
    /// retrying through it would return the same bad bytes.
    fn read_block_direct(&self, block: u64, buf: &mut [u8]) -> Result<(), ()> {
        if buf.len() != self.block_size as usize
            || block > u32::MAX as u64
            || block >= self.total_blocks
        {
            return Err(());
        }
        let sectors_per_block = (self.block_size / 512) as u64;
        let sector = block.checked_mul(sectors_per_block).ok_or(())?;
        self.reader.read_sectors(sector, buf).map_err(|_| ())
    }

    /// Re-install a verified fresh copy of `block` into the block cache
    /// after its cached copy failed verification.
    ///
    /// The bytes are identical to what is on disk, so the entry being
    /// marked dirty costs at most one redundant write-back of unchanged
    /// data; it is the only cache write primitive the block cache
    /// exposes. Leaving the bad entry in place would make every later
    /// read of this block fail the same way.
    fn repair_cached_block(&self, block: u64, buf: &[u8]) -> Result<(), ()> {
        self.cache.write_block(block as u32, buf)
    }

    /// Write a full block from `buf`.
    ///
    /// Bounds-checked exactly like `read_block`: the block number is
    /// truncated to the cache's 32-bit key otherwise, so a bogus number
    /// from a corrupt inode/descriptor would write over an unrelated low
    /// block instead of failing.
    pub fn write_block(&self, block: u64, buf: &[u8]) -> Result<(), ()> {
        if buf.len() != self.block_size as usize
            || block > u32::MAX as u64
            || block >= self.total_blocks
        {
            return Err(());
        }
        self.cache.write_block(block as u32, buf)
    }

    /// Flush dirty blocks and write the in-memory superblock back to disk.
    pub fn sync_all(&self) -> Result<(), ()> {
        let sb_block = if self.block_size == 1024 { 1 } else { 0 };
        let sb_offset = if self.block_size == 1024 { 0 } else { 1024 };
        let mut buf = alloc::vec![0u8; self.block_size as usize];
        self.read_block(sb_block, &mut buf)?;
        // The write below is an unaligned 1024-byte store into `buf`.
        if sb_offset + core::mem::size_of::<Superblock>() > buf.len() {
            return Err(());
        }
        unsafe {
            core::ptr::write_unaligned(
                buf[sb_offset..].as_mut_ptr() as *mut Superblock,
                *self.superblock.lock(),
            );
        }
        // s_checksum (0x3FC) covers s_block[0..0x3FC], seeded with ~0 and with
        // no filesystem seed mixed in.
        if self.has_metadata_csum() && sb_offset + 0x400 <= buf.len() {
            let csum = crc32c::checksum(!0u32, &buf[sb_offset..sb_offset + 0x3FC]);
            buf[sb_offset + 0x3FC..sb_offset + 0x400].copy_from_slice(&csum.to_le_bytes());
        }
        self.write_block(sb_block, &buf)?;
        // Journal-first durability (data=journal): commit every dirty
        // block (superblock included) to the JBD2 ring, checkpoint home
        // locations, then flush anything the cache still holds. The
        // cache's defer mode (set at mount when a journal is live) keeps
        // evictions from bypassing the journal to home locations.
        if self.journal.lock().is_some() {
            // Versioned drain: each block carries the generation it was
            // dirtied at, so the journal checkpoint can skip/flush against
            // the cache's durable `written` generation instead of
            // overwriting a newer home copy with an older one.
            let pending: alloc::collections::BTreeMap<u64, (u64, Vec<u8>)> =
                self.cache.drain_dirty_versioned().into_iter().map(|(k, v)| (k as u64, v)).collect();
            {
                let mut jguard = self.journal.lock();
                let j = jguard.as_mut().unwrap();
                if !pending.is_empty() {
                    j.commit_tx(self, &pending, &[])?;
                }
                j.checkpoint(self)?;
            }
            // Flush what the cache still holds with deferred home writes
            // temporarily off. The toggle and the flush are one critical
            // section against every other writeback (this sync, a journal
            // checkpoint, an eviction flush), so no home write can slip
            // between the checkpoint above and this flush.
            return self.cache.sync_deferred_exclusive();
        }
        self.cache.sync()
    }

    /// Flush the dirty blocks of a subset to durable storage: the per-file
    /// fsync/fdatasync path. Journal-live filesystems drain the subset
    /// through the journal (chunked to ring capacity by
    /// [`jbd2::Journal::commit_subset`]) and checkpoint it; non-journal
    /// filesystems write the subset's dirty copies straight home. Blocks in
    /// `blocks` with no dirty copy are already durable (or were never
    /// written) and cost nothing, so a repeated fdatasync on a clean file
    /// is a fast no-op.
    ///
    /// Serialization: the journal lock is held across the whole
    /// drain->commit->checkpoint sequence. That makes two concurrent
    /// per-file syncs (and this path vs. [`sync_all`]) mutually exclusive
    /// at the granularity that matters: a block another sync already
    /// committed home is seen CLEAN by this drain (and skipped), and a
    /// block this sync commits can never be drained mid-flight by a peer
    /// (which would drop it from this commit's payload while the peer's
    /// own commit could still fail). Lock order matches sync_all:
    /// journal -> cache writeback -> cache inner -> limbo.
    pub fn sync_blocks(&self, blocks: &BTreeSet<u32>) -> Result<(), ()> {
        if blocks.is_empty() {
            return Ok(());
        }
        let journal_live = self.journal.lock().is_some();
        if journal_live {
            let mut jguard = self.journal.lock();
            let j = jguard.as_mut().unwrap();
            let pending = self.cache.drain_dirty_subset(blocks);
            if !pending.is_empty() {
                let keyed: BTreeMap<u64, (u64, Vec<u8>)> =
                    pending.into_iter().map(|(k, v)| (k as u64, v)).collect();
                if let Err(e) = j.commit_subset(self, &keyed) {
                    // The drain marked the cache copies clean; put the dirt
                    // back so the next sync retries instead of silently
                    // losing the data (restore_dirty never shadows a newer
                    // resident copy). A partial commit is re-committed as a
                    // whole: commit/checkpoint are idempotent per block.
                    let mut back: BTreeMap<u32, (u64, Vec<u8>)> =
                        keyed.into_iter().map(|(k, v)| (k as u32, v)).collect();
                    self.cache.undrain(back);
                    return Err(e);
                }
            }
            Ok(())
        } else {
            let list: Vec<u32> = blocks.iter().copied().collect();
            self.cache.sync_blocks(&list)
        }
    }

    // ── Metadata checksums ───────────────────────────────────────────────
    //
    // With RO_COMPAT_METADATA_CSUM every metadata object carries a crc32c over
    // its own bytes with the checksum field itself zeroed. Reads do not need to
    // verify these (a mismatch means the image is already damaged and there is
    // nothing useful to do about it here), but *writes* must recompute them or
    // e2fsck will report the group as corrupt.
    //
    // All of the formulas below follow `lib/ext2fs/csum.c` in e2fsprogs, which
    // is the definition the on-disk values are written against. Every one of
    // them starts from the same filesystem-wide `csum_seed`; the per-object
    // variation comes from chaining the object's identity (inode number and
    // generation) into that seed. Note the bitmap checksums do *not* include
    // the group number.

    /// Whether this filesystem stores metadata checksums at all.
    pub fn has_metadata_csum(&self) -> bool {
        self.superblock.lock().has_metadata_csum()
    }

    /// Total blocks in the filesystem (64-bit combined).
    pub fn blocks_count(&self) -> u64 {
        self.superblock.lock().blocks_count()
    }

    /// Total inodes in the filesystem (inodes_per_group * group count).
    pub fn inodes_count(&self) -> u64 {
        self.superblock.lock().inodes_per_group as u64 * self.groups_count as u64
    }

    /// The filesystem-wide checksum seed (`ext2fs_init_csum_seed`).
    ///
    /// When INCOMPAT_CSUM_SEED is set, `mke2fs` stores a per-filesystem seed in
    /// the superblock and we must use that exact value. Otherwise the seed is
    /// derived from the filesystem UUID.
    pub fn csum_seed(&self) -> u32 {
        let sb = self.superblock.lock();
        if sb.has_metadata_csum_seed() {
            sb.checksum_seed
        } else {
            let mut seed = !0u32;
            crc32c::crc32c(&mut seed, &sb.uuid);
            seed
        }
    }

    /// Start a per-object checksum: seed the running value with the filesystem
    /// seed, then chain in the owning inode's number and generation. Used by
    /// the inode, directory-block and extent-block checksums.
    fn object_csum_seed(&self, ino: u32, generation: u32) -> u32 {
        let mut csum = self.csum_seed();
        crc32c::crc32c(&mut csum, &ino.to_le_bytes());
        crc32c::crc32c(&mut csum, &generation.to_le_bytes());
        csum
    }

    // ── Read-side checksum verification ─────────────────────────────────
    //
    // The formulas above are the write half: metadata we modify is
    // re-checksummed so e2fsck stays happy. The functions below are the
    // read half, and they exist because a read can be *wrong without
    // being an error*: a stale block-cache entry or a partial device
    // transfer returns plausible bytes, and a directory parsed from
    // them simply stops early (one bad rec_len) -- a partial listing or
    // a spurious ENOENT, with nothing in the log. A metadata checksum
    // turns that into a detected mismatch: re-read the block directly
    // from the device and, if the fresh copy verifies, repair the cache;
    // if it does not, fail the read loudly.
    //
    // What this does NOT catch: a stale-but-self-consistent copy. An
    // old version of an inode or dirent block carries a checksum that
    // matches its own (old) bytes. Checksums detect corruption, not
    // staleness -- for the /bin anomaly that is the right target,
    // since /bin is never modified after mount.

    /// Whether the on-disk bytes of `ino`'s inode match its stored
    /// checksum (`ext4_inode_csum`'s layout: the two checksum fields are
    /// hashed as zero bytes, everything else in order).
    fn inode_csum_matches(&self, ino: u32, raw: &[u8]) -> bool {
        if raw.len() < EXT4_GOOD_OLD_INODE_SIZE {
            return false;
        }
        let generation = u32::from_le_bytes(raw[0x64..0x68].try_into().unwrap());
        let stored_lo = u16::from_le_bytes([raw[0x7C], raw[0x7D]]) as u32;
        // i_extra_isize only exists in the 128+ extension of the inode.
        let extra_isize = if raw.len() > EXT4_GOOD_OLD_INODE_SIZE {
            u16::from_le_bytes([raw[0x80], raw[0x81]]) as usize
        } else {
            0
        };
        let has_hi = raw.len() > EXT4_GOOD_OLD_INODE_SIZE && extra_isize >= 4;
        let stored_hi = if has_hi {
            u16::from_le_bytes([raw[0x82], raw[0x83]]) as u32
        } else {
            0
        };
        let stored = stored_lo | (stored_hi << 16);

        let mut csum = self.object_csum_seed(ino, generation);
        crc32c::crc32c(&mut csum, &raw[..0x7C]);
        crc32c::crc32c(&mut csum, &[0u8, 0u8]);
        if has_hi {
            crc32c::crc32c(&mut csum, &raw[0x7E..0x82]);
            crc32c::crc32c(&mut csum, &[0u8, 0u8]);
            crc32c::crc32c(&mut csum, &raw[0x84..]);
        } else {
            crc32c::crc32c(&mut csum, &raw[0x7E..]);
        }
        // Only the low 16 bits are stored when i_checksum_hi does not fit in
        // the inode (i_extra_isize < 4). Comparing the full 32-bit CRC there
        // rejects a valid inode whenever the high half is non-zero -- i.e.
        // almost every inode -- and the caller then treats a perfectly good
        // inode as corrupt. Linux masks the calculated value:
        //   if (!FITS_IN_INODE(raw, i_checksum_hi)) calculated &= 0xFFFF;
        // (ext4_inode_csum_verify).
        if has_hi {
            csum == stored
        } else {
            (csum & 0xFFFF) == stored
        }
    }

    /// Whether `group`'s descriptor bytes match `bg_checksum`
    /// (`ext4_group_desc_csum` with a metadata_csum seed: group number,
    /// then the descriptor with its checksum field hashed as zeros).
    fn group_desc_csum_matches(&self, group: u32, raw: &[u8]) -> bool {
        if raw.len() < 0x20 {
            return false;
        }
        let stored = u16::from_le_bytes([raw[0x1E], raw[0x1F]]);
        let mut csum = self.csum_seed();
        crc32c::crc32c(&mut csum, &group.to_le_bytes());
        crc32c::crc32c(&mut csum, &raw[..0x1E]);
        crc32c::crc32c(&mut csum, &[0u8, 0u8]);
        crc32c::crc32c(&mut csum, &raw[0x20..]);
        stored == csum as u16
    }

    /// Checksum state of a full linear directory block: `Some(true)` /
    /// `Some(false)` when the block ends in a `dir_entry_tail`,
    /// `None` when it does not (an htree root/index block -- the
    /// linear scan ignores its contents, so there is nothing to
    /// protect).
    fn dir_block_csum(&self, dir_ino: u32, dir: &Inode, blk: &[u8]) -> Option<bool> {
        let bs = blk.len();
        if bs < 12 {
            return None;
        }
        let tail = bs - 12;
        let rec_len = u16::from_le_bytes([blk[tail + 4], blk[tail + 5]]);
        if rec_len != 12 || blk[tail + 7] != EXT4_FT_DIR_TAIL {
            return None;
        }
        let stored = u32::from_le_bytes(blk[bs - 4..].try_into().unwrap());
        let mut csum = self.object_csum_seed(dir_ino, dir.generation);
        crc32c::crc32c(&mut csum, &blk[..bs - 12]);
        Some(csum == stored)
    }

    /// Recompute the checksum of an on-disk directory block and store it in the
    /// block's trailing `dir_entry_tail` (`ext2fs_dirent_csum_set`).
    ///
    /// The CRC covers everything from the start of the block up to the tail —
    /// i.e. all the dirents, but not the 12-byte tail itself.
    pub fn update_dir_block_csum(&self, dir_ino: u32, dir: &Inode, blk: &mut [u8]) {
        if !self.has_metadata_csum() || blk.len() < 12 {
            return;
        }
        let mut csum = self.object_csum_seed(dir_ino, dir.generation);
        crc32c::crc32c(&mut csum, &blk[..blk.len() - 12]);
        let off = blk.len() - 4;
        blk[off..].copy_from_slice(&csum.to_le_bytes());
    }

    /// Write a fresh `dir_entry_tail` into the last 12 bytes of a brand-new
    /// directory block. The block must already contain its entries, with the
    /// last one stopping 12 bytes short of the end.
    fn init_dir_block_tail(&self, dir_ino: u32, dir: &Inode, blk: &mut [u8]) {
        let bs = blk.len();
        if bs < 12 {
            return;
        }
        if self.has_metadata_csum() {
            let tail = bs - 12;
            blk[tail..tail + 4].copy_from_slice(&0u32.to_le_bytes()); // det_reserved_zero1
            blk[tail + 4..tail + 6].copy_from_slice(&12u16.to_le_bytes()); // det_rec_len
            blk[tail + 6] = 0; // det_reserved_name_len
            blk[tail + 7] = EXT4_FT_DIR_TAIL;
            blk[tail + 8..tail + 12].copy_from_slice(&0u32.to_le_bytes()); // det_checksum
            self.update_dir_block_csum(dir_ino, dir, blk);
        }
    }

    /// crc32c of a group block or inode bitmap (`ext2fs_block_bitmap_csum_set`):
    /// the filesystem seed followed by the bitmap bytes. The group number is
    /// deliberately *not* mixed in.
    ///
    /// `count` is the number of objects the group holds (blocks or inodes). Only
    /// the first `ceil(count / 8)` bytes are covered — the rest of the on-disk
    /// block is padding beyond the group's objects and is not part of the CRC.
    /// This matters for inode bitmaps, where a 4 KiB block holds far more bits
    /// than `inodes_per_group` needs.
    fn bitmap_csum(&self, count: u32, bitmap: &[u8]) -> u32 {
        let len = core::cmp::min(((count as usize) + 7) / 8, bitmap.len());
        let mut csum = self.csum_seed();
        crc32c::crc32c(&mut csum, &bitmap[..len]);
        csum
    }

    /// Set the trailing padding bits of a group's bitmap to 1.
    ///
    /// A bitmap's last block has bits beyond the group's block/inode count
    /// that correspond to no object. e2fsck requires them set, otherwise it
    /// reports "Padding at end of ... bitmap is not set".
    fn set_bitmap_padding(bitmap: &mut [u8], valid_bits: u32) {
        let total_bits = (bitmap.len() * 8) as u32;
        let mut bit = valid_bits;
        while bit < total_bits {
            bitmap[(bit / 8) as usize] |= 1 << (bit % 8);
            bit += 1;
        }
    }

    /// After flipping a bit in a group's bitmap, refresh everything e2fsck
    /// checks about that bitmap: the trailing padding (written into the
    /// buffer itself, since the checksum covers the on-disk bytes), the group
    /// descriptor's `*_bitmap_csum`, and — via `write_group_desc` — the
    /// descriptor's own checksum. `is_inode` selects which bitmap we touched.
    fn commit_bitmap(
        &self,
        desc: &mut BlockGroupDesc,
        bitmap: &mut [u8],
        valid_bits: u32,
        is_inode: bool,
    ) {
        Self::set_bitmap_padding(bitmap, valid_bits);
        if self.has_metadata_csum() {
            let csum = self.bitmap_csum(valid_bits, bitmap);
            if is_inode {
                desc.inode_bitmap_csum_lo = csum as u16;
                desc.inode_bitmap_csum_hi = (csum >> 16) as u16;
            } else {
                desc.block_bitmap_csum_lo = csum as u16;
                desc.block_bitmap_csum_hi = (csum >> 16) as u16;
            }
        }
    }

    // ── Group descriptor table ───────────────────────────────────────────

    /// Read the block group descriptor for group `group`.
    pub fn read_group_desc(&self, group: u32) -> Result<BlockGroupDesc, ()> {
        // A descriptor index past the group count can only come from a
        // corrupt inode number; the GDT arithmetic below would happily
        // read whatever block it lands on.
        if group >= self.groups_count {
            return Err(());
        }
        let gdt_block: u64 = if self.block_size == 1024 { 2 } else { 1 };
        let offset_in_gdt = group as u64 * self.desc_size as u64;
        // group < groups_count and desc_size <= block_size (both validated at
        // mount), so this cannot overflow in practice; checked anyway so a
        // future geometry change cannot wrap the block number into a valid
        // low block and read the wrong object as a descriptor.
        let block_num = gdt_block
            .checked_add(offset_in_gdt / self.block_size as u64)
            .ok_or(())?;
        let offset_in_block = (offset_in_gdt % self.block_size as u64) as usize;
        let copy_size = core::cmp::min(self.desc_size as usize, core::mem::size_of::<BlockGroupDesc>());
        // desc_size is a power of two <= block_size (validated at mount),
        // so the last descriptor of a block ends exactly at its end.
        if offset_in_block + self.desc_size as usize > self.block_size as usize {
            return Err(());
        }

        let mut buf = alloc::vec![0u8; self.block_size as usize];
        self.read_block(block_num, &mut buf)?;

        if self.has_metadata_csum() {
            let raw = &buf[offset_in_block..offset_in_block + self.desc_size as usize];
            if !self.group_desc_csum_matches(group, raw) {
                crate::dprintln!(
                    "[ext4] group desc {} checksum mismatch; re-reading block {} directly",
                    group,
                    block_num
                );
                self.read_block_direct(block_num, &mut buf)?;
                let raw = &buf[offset_in_block..offset_in_block + self.desc_size as usize];
                if !self.group_desc_csum_matches(group, raw) {
                    crate::dprintln!(
                        "[ext4] group desc {} still corrupt after direct re-read",
                        group
                    );
                    return Err(());
                }
                self.repair_cached_block(block_num, &buf)?;
            }
        }

        let mut desc = BlockGroupDesc::default();
        unsafe {
            core::ptr::copy_nonoverlapping(
                buf[offset_in_block..].as_ptr(),
                &mut desc as *mut BlockGroupDesc as *mut u8,
                copy_size,
            );
        }
        Ok(desc)
    }

    /// Write the block group descriptor for group `group`.
    pub fn write_group_desc(&self, group: u32, desc: &BlockGroupDesc) -> Result<(), ()> {
        if group >= self.groups_count {
            return Err(());
        }
        let gdt_block: u64 = if self.block_size == 1024 { 2 } else { 1 };
        let offset_in_gdt = group as u64 * self.desc_size as u64;
        let block_num = gdt_block
            .checked_add(offset_in_gdt / self.block_size as u64)
            .ok_or(())?;
        let offset_in_block = (offset_in_gdt % self.block_size as u64) as usize;
        let copy_size = core::cmp::min(self.desc_size as usize, core::mem::size_of::<BlockGroupDesc>());
        if offset_in_block + self.desc_size as usize > self.block_size as usize {
            return Err(());
        }

        let mut buf = alloc::vec![0u8; self.block_size as usize];
        self.read_block(block_num, &mut buf)?;

        // Copy the descriptor's fields into the block before checksumming.
        // The bg_checksum below covers the bytes that are about to be
        // written, and without this copy the caller's count/bitmap-csum
        // updates were hashed but never stored: the write persisted only a
        // fresh checksum over the *unchanged* descriptor, so allocation and
        // free counts silently never reached the disk.
        //
        // SAFETY: `offset_in_block + copy_size <= offset_in_block +
        // desc_size <= block_size == buf.len()` (checked above), and `desc`
        // is a valid `BlockGroupDesc` reference. This is a plain byte copy
        // into the block buffer; when `desc_size` is larger than our struct,
        // the bytes past it are left exactly as read from disk.
        unsafe {
            core::ptr::copy_nonoverlapping(
                desc as *const BlockGroupDesc as *const u8,
                buf[offset_in_block..].as_mut_ptr(),
                copy_size,
            );
        }

        // bg_checksum (u16 at 0x1E) covers the whole descriptor with that field
        // zeroed, chained after the filesystem seed and the group number. The
        // two zero bytes must be *hashed*, not skipped — omitting them from
        // the byte stream would yield a different CRC.
        if self.has_metadata_csum() {
            let start = offset_in_block;
            let end = start + self.desc_size as usize;
            if end <= buf.len() {
                buf[start + 0x1E] = 0;
                buf[start + 0x1F] = 0;
                let mut csum = self.csum_seed();
                crc32c::crc32c(&mut csum, &group.to_le_bytes());
                crc32c::crc32c(&mut csum, &buf[start..end]);
                buf[start + 0x1E..start + 0x20].copy_from_slice(&(csum as u16).to_le_bytes());
            }
        }

        self.write_block(block_num, &buf)
    }

    /// Index of the first clear (free) bit in `bitmap`, or `None` if
    /// every one of the `valid_bits` meaningful bits is set.
    ///
    /// Bits past `valid_bits` correspond to no object (the padding
    /// e2fsck requires to be set). They are excluded rather than
    /// relied on being set: handing one out would return a block or
    /// inode past the group's -- and possibly the filesystem's -- end.
    fn find_free_bit(bitmap: &[u8], valid_bits: u32) -> Option<usize> {
        let max_bytes = ((valid_bits as usize) + 7) / 8;
        let end = core::cmp::min(max_bytes, bitmap.len());
        bitmap[..end]
            .iter()
            .position(|&byte| byte != 0xFF)
            .and_then(|byte_idx| {
                let free = !bitmap[byte_idx];
                // trailing_ones on the inverted byte: the lowest clear bit of
                // the original, i.e. the first free position in this byte.
                let bit_idx = (free & 0xFF).trailing_zeros() as usize;
                let bit = byte_idx * 8 + bit_idx;
                if bit as u32 >= valid_bits { None } else { Some(bit) }
            })
    }

    /// Flip the bit at `bit` in `bitmap`, returning the previous value.
    fn test_and_set_bit(bitmap: &mut [u8], bit: usize) -> bool {
        let byte = &mut bitmap[bit / 8];
        let mask = 1u8 << (bit % 8);
        let was_set = *byte & mask != 0;
        *byte |= mask;
        was_set
    }

    /// Clear the bit at `bit` in `bitmap`, returning the previous value.
    fn test_and_clear_bit(bitmap: &mut [u8], bit: usize) -> bool {
        let byte = &mut bitmap[bit / 8];
        let mask = 1u8 << (bit % 8);
        let was_set = *byte & mask != 0;
        *byte &= !mask;
        was_set
    }

    /// Allocate a new physical block. Very basic linear scan of block bitmaps.
    ///
    /// The whole read-modify-write -- load the bitmap, pick the first free
    /// bit, set it, store the bitmap, update the group descriptor (free
    /// count + bitmap checksum) and the superblock free count -- runs under
    /// `alloc_lock`, so two allocators cannot pick the same free bit or
    /// clobber each other's count update.
    pub fn alloc_block(&self) -> Result<u64, ()> {
        // One guard spans the entire RMW below. It is the outermost ext4
        // lock of this sequence: the superblock is only ever taken inside
        // it (commit_bitmap re-locks it through has_metadata_csum), never
        // the other way round.
        let _alloc = self.alloc_lock.lock();

        let (groups, blocks_per_group, first_data_block) = {
            let sb = self.superblock.lock();
            (self.groups_count, sb.blocks_per_group, sb.first_data_block)
        };

        let mut buf = alloc::vec![0u8; self.block_size as usize];

        for group in 0..groups {
            let mut desc = self.read_group_desc(group)?;
            if desc.free_blocks_count() == 0 {
                continue;
            }
            // A BLOCK_UNINIT group's on-disk block bitmap is not
            // initialised: it reads as zeros, i.e. "every block free",
            // including the group's own metadata (and with flex_bg, the
            // metadata of sibling groups). Allocating from it would hand
            // out -- and zero -- a live metadata block. Skip it instead;
            // the complete fix is to reconstruct the bitmap exactly as
            // ext4_init_block_bitmap does (mark the group's metadata used,
            // treat the rest as free), which needs sparse_super/meta_bg
            // knowledge and is deliberately not attempted here.
            if desc.block_bitmap_uninit() {
                continue;
            }

            let bitmap_block = desc.block_bitmap();
            self.read_block(bitmap_block, &mut buf)?;

            // How many bits of this group's block bitmap are meaningful. Only
            // the final group can be short (a partial block group). Group
            // `group` starts at absolute block `first_data_block +
            // group * blocks_per_group`, so the first_data_block offset must
            // be subtracted before comparing with the filesystem's block
            // count -- otherwise a 1 KiB filesystem's last group looks one
            // block longer than it is and the allocator can pick a block past
            // the end.
            let valid_bits = if group + 1 == groups {
                let used = self.blocks_count().saturating_sub(
                    first_data_block as u64 + group as u64 * blocks_per_group as u64,
                ) as u32;
                core::cmp::min(used, blocks_per_group)
            } else {
                blocks_per_group
            };

            let bit = match Self::find_free_bit(&buf, valid_bits) {
                Some(bit) => bit,
                None => continue,
            };

            // Snapshot before any mutation: if a later store fails, the
            // descriptor (bitmap checksum, counts, bg checksum) is restored
            // from this copy.
            let orig_desc = desc;

            // The bit set here is exactly the one the returned block number
            // is derived from below -- they cannot disagree.
            Self::test_and_set_bit(&mut buf, bit);
            // Refresh the padding + bitmap checksum in the descriptor.
            self.commit_bitmap(&mut desc, &mut buf, valid_bits, false);
            desc.clear_block_bitmap_uninit();
            let free_bg = desc.free_blocks_count().saturating_sub(1);
            desc.free_blocks_count_lo = free_bg as u16;
            desc.free_blocks_count_hi = (free_bg >> 16) as u16;

            // `bit` is relative to the start of the group.
            let absolute_block = first_data_block as u64
                + group as u64 * blocks_per_group as u64
                + bit as u64;

            // Zero the new block before it is published as allocated. A
            // failure here has nothing to roll back (the contents of a
            // still-free block are irrelevant), whereas zeroing after the
            // bitmap store would have to undo an already-published
            // allocation.
            let zero_buf = alloc::vec![0u8; self.block_size as usize];
            self.write_block(absolute_block, &zero_buf)?;

            // Store order: descriptor first, bitmap last (the bitmap store
            // is the commit point). If the descriptor store fails nothing
            // changed on disk. If the bitmap store fails the descriptor is
            // restored from `orig_desc`, so the block stays free and no
            // free count is lost.
            self.write_group_desc(group, &desc)?;
            if self.write_block(bitmap_block, &buf).is_err() {
                if self.write_group_desc(group, &orig_desc).is_err() {
                    crate::dprintln!(
                        "[ext4-inv] alloc_block: bitmap store failed and descriptor rollback failed (group {}, block {})",
                        group,
                        absolute_block
                    );
                }
                return Err(());
            }

            {
                let mut sb = self.superblock.lock();
                let free_sb = sb.free_blocks_count().saturating_sub(1);
                sb.free_blocks_count_lo = free_sb as u32;
                sb.free_blocks_count_hi = (free_sb >> 32) as u32;
            }

            return Ok(absolute_block);
        }
        crate::println!("ext4: alloc_block failed (no space)");
        Err(())
    }

    /// Allocate a new inode.
    ///
    /// Like `alloc_block`, the whole bitmap/descriptor/superblock
    /// read-modify-write runs under `alloc_lock`.
    pub fn alloc_inode(&self, is_dir: bool) -> Result<u32, ()> {
        let _alloc = self.alloc_lock.lock();

        let (groups, inodes_per_group) = {
            let sb = self.superblock.lock();
            (self.groups_count, sb.inodes_per_group)
        };

        let mut buf = alloc::vec![0u8; self.block_size as usize];

        for group in 0..groups {
            let mut desc = self.read_group_desc(group)?;
            if desc.free_inodes_count() == 0 {
                continue;
            }

            let bitmap_block = desc.inode_bitmap();
            self.read_block(bitmap_block, &mut buf)?;

            // Only the last inode group can have fewer inodes than
            // inodes_per_group; the rest of its bitmap is padding.
            let valid_bits = if group + 1 == groups {
                let total = self.inodes_count();
                let used = total.saturating_sub(group as u64 * inodes_per_group as u64) as u32;
                core::cmp::min(used, inodes_per_group)
            } else {
                inodes_per_group
            };

            let bit = match Self::find_free_bit(&buf, valid_bits) {
                Some(bit) => bit,
                None => continue,
            };

            // Snapshot before any mutation, for the rollback below.
            let orig_desc = desc;

            // The bit set here is exactly the one the returned inode number
            // is derived from below -- they cannot disagree.
            Self::test_and_set_bit(&mut buf, bit);
            self.commit_bitmap(&mut desc, &mut buf, valid_bits, true);
            desc.clear_inode_bitmap_uninit();
            let free_ino = desc.free_inodes_count().saturating_sub(1);
            desc.free_inodes_count_lo = free_ino as u16;
            desc.free_inodes_count_hi = (free_ino >> 16) as u16;
            if is_dir {
                let used_dirs = desc.used_dirs_count().saturating_add(1);
                desc.used_dirs_count_lo = used_dirs as u16;
                desc.used_dirs_count_hi = (used_dirs >> 16) as u16;
            }

            // Inodes are 1-based.
            let absolute_inode = group * inodes_per_group + bit as u32 + 1;

            // Same store order and rollback as alloc_block: descriptor
            // first, bitmap last (the commit point).
            self.write_group_desc(group, &desc)?;
            if self.write_block(bitmap_block, &buf).is_err() {
                if self.write_group_desc(group, &orig_desc).is_err() {
                    crate::dprintln!(
                        "[ext4-inv] alloc_inode: bitmap store failed and descriptor rollback failed (group {}, inode {})",
                        group,
                        absolute_inode
                    );
                }
                return Err(());
            }

            {
                let mut sb = self.superblock.lock();
                sb.free_inodes_count = sb.free_inodes_count.saturating_sub(1);
            }

            return Ok(absolute_inode);
        }
        crate::println!("ext4: alloc_inode failed (no space)");
        Err(())
    }

    /// Free a physical block by clearing its bit in the block bitmap.
    ///
    /// The whole bitmap/descriptor/superblock read-modify-write runs under
    /// `alloc_lock` (see `alloc_block`).
    pub fn free_block(&self, absolute_block: u64) -> Result<(), ()> {
        let _alloc = self.alloc_lock.lock();

        let (blocks_per_group, first_data_block, blocks_count) = {
            let sb = self.superblock.lock();
            (sb.blocks_per_group, sb.first_data_block, sb.blocks_count())
        };

        // Bounds, so the bit index below is a real object bit and never a
        // padding bit: clearing padding would inflate the free count for a
        // block that does not exist.
        if absolute_block < first_data_block as u64 || absolute_block >= blocks_count {
            return Err(());
        }

        let relative = absolute_block - first_data_block as u64;
        let group = (relative / blocks_per_group as u64) as u32;
        let bit_idx = (relative % blocks_per_group as u64) as usize;

        let mut desc = self.read_group_desc(group)?;
        // Never write an uninitialised bitmap: clearing one bit in a
        // zeroed bitmap and writing it back would publish "every other
        // block in this group is free".
        if desc.block_bitmap_uninit() {
            return Err(());
        }
        let bitmap_block = desc.block_bitmap();

        let mut buf = alloc::vec![0u8; self.block_size as usize];
        self.read_block(bitmap_block, &mut buf)?;

        // The bit must actually be set. An already-clear bit means this is
        // a double free; bumping the count anyway would be a fake success
        // (the block was never allocated, or was already freed).
        if !Self::test_and_clear_bit(&mut buf, bit_idx) {
            crate::dprintln!(
                "[ext4-inv] free_block: block {} already free (group {}, bit {})",
                absolute_block,
                group,
                bit_idx
            );
            return Err(());
        }

        let orig_desc = desc;
        let valid_bits = if group + 1 == self.groups_count {
            let used = blocks_count.saturating_sub(
                first_data_block as u64 + group as u64 * blocks_per_group as u64,
            ) as u32;
            core::cmp::min(used, blocks_per_group)
        } else {
            blocks_per_group
        };
        self.commit_bitmap(&mut desc, &mut buf, valid_bits, false);
        let free_bg = desc.free_blocks_count().saturating_add(1);
        desc.free_blocks_count_lo = free_bg as u16;
        desc.free_blocks_count_hi = (free_bg >> 16) as u16;

        // Same store order and rollback as alloc_block: descriptor first,
        // bitmap last (the commit point). A failed bitmap store restores the
        // descriptor, so the block stays marked used and no count is gained.
        self.write_group_desc(group, &desc)?;
        if self.write_block(bitmap_block, &buf).is_err() {
            if self.write_group_desc(group, &orig_desc).is_err() {
                crate::dprintln!(
                    "[ext4-inv] free_block: bitmap store failed and descriptor rollback failed (group {}, block {})",
                    group,
                    absolute_block
                );
            }
            return Err(());
        }

        {
            let mut sb = self.superblock.lock();
            let free_sb = sb.free_blocks_count().saturating_add(1);
            sb.free_blocks_count_lo = free_sb as u32;
            sb.free_blocks_count_hi = (free_sb >> 32) as u32;
        }
        Ok(())
    }

    /// Free an inode by clearing its bit in the inode bitmap.
    ///
    /// The whole bitmap/descriptor/superblock read-modify-write runs under
    /// `alloc_lock` (see `alloc_block`).
    pub fn free_inode(&self, absolute_inode: u32, is_dir: bool) -> Result<(), ()> {
        let _alloc = self.alloc_lock.lock();

        let inodes_per_group = { self.superblock.lock().inodes_per_group };

        if absolute_inode == 0 {
            return Err(());
        }
        // Same bound as read_inode: an inode number past the table can only
        // come from corruption, and its group index would address the wrong
        // bitmap (possibly a padding bit).
        if absolute_inode as u64 > self.groups_count as u64 * inodes_per_group as u64 {
            return Err(());
        }
        let relative = absolute_inode - 1;
        let group = relative / inodes_per_group;
        let bit_idx = (relative % inodes_per_group) as usize;

        let mut desc = self.read_group_desc(group)?;
        // Same guard as free_block: an uninitialised inode bitmap must not
        // be written back after clearing a single bit.
        if desc.inode_bitmap_uninit() {
            return Err(());
        }
        let bitmap_block = desc.inode_bitmap();

        let mut buf = alloc::vec![0u8; self.block_size as usize];
        self.read_block(bitmap_block, &mut buf)?;

        // The bit must actually be set: clearing an already-clear bit and
        // bumping the count anyway would be a fake success (double free).
        if !Self::test_and_clear_bit(&mut buf, bit_idx) {
            crate::dprintln!(
                "[ext4-inv] free_inode: inode {} already free (group {}, bit {})",
                absolute_inode,
                group,
                bit_idx
            );
            return Err(());
        }

        let orig_desc = desc;
        let valid_bits = if group + 1 == self.groups_count {
            let used = self.inodes_count().saturating_sub(group as u64 * inodes_per_group as u64) as u32;
            core::cmp::min(used, inodes_per_group)
        } else {
            inodes_per_group
        };
        self.commit_bitmap(&mut desc, &mut buf, valid_bits, true);
        let free_ino = desc.free_inodes_count().saturating_add(1);
        desc.free_inodes_count_lo = free_ino as u16;
        desc.free_inodes_count_hi = (free_ino >> 16) as u16;
        if is_dir {
            let used_dirs = desc.used_dirs_count().saturating_sub(1);
            desc.used_dirs_count_lo = used_dirs as u16;
            desc.used_dirs_count_hi = (used_dirs >> 16) as u16;
        }

        // Same store order and rollback as alloc_block: descriptor first,
        // bitmap last (the commit point).
        self.write_group_desc(group, &desc)?;
        if self.write_block(bitmap_block, &buf).is_err() {
            if self.write_group_desc(group, &orig_desc).is_err() {
                crate::dprintln!(
                    "[ext4-inv] free_inode: bitmap store failed and descriptor rollback failed (group {}, inode {})",
                    group,
                    absolute_inode
                );
            }
            return Err(());
        }

        {
            let mut sb = self.superblock.lock();
            sb.free_inodes_count = sb.free_inodes_count.saturating_add(1);
        }
        Ok(())
    }

    // ── Inode table ──────────────────────────────────────────────────────

    /// Read an inode by number (1-based, as on disk).
    pub fn read_inode(&self, ino: u32) -> Result<Inode, ()> {
        let sb = self.superblock.lock();
        let inodes_per_group = sb.inodes_per_group;
        drop(sb);

        // Inode numbers are 1-based and must lie inside the table the
        // group descriptors describe. `ino - 1` on 0 would wrap to a
        // group no descriptor exists for.
        if ino == 0 || ino as u64 > self.groups_count as u64 * inodes_per_group as u64 {
            crate::dprintln!("[ext4] read_inode({}) out of range", ino);
            return Err(());
        }

        let group = (ino - 1) / inodes_per_group;
        let index = (ino - 1) % inodes_per_group;

        let desc = match self.read_group_desc(group) {
            Ok(d) => d,
            Err(_) => {
                crate::dprintln!("[ext4] read_inode({}) group_desc(group={}) failed", ino, group);
                return Err(());
            }
        };
        let table_block = desc.inode_table();
        let byte_offset = index as u64 * self.inode_size as u64;
        // Checked: a corrupt descriptor's 64-bit inode-table start could
        // wrap this addition past the filesystem's block count and back
        // into a valid low block, which read_block would then happily
        // return as an inode block.
        let block_num = table_block
            .checked_add(byte_offset / self.block_size as u64)
            .ok_or(())?;
        let offset_in_block = (byte_offset % self.block_size as u64) as usize;

        // inode_size divides block_size (validated at mount), so an
        // inode never straddles a block boundary.
        if offset_in_block + self.inode_size as usize > self.block_size as usize {
            return Err(());
        }

        let mut buf = alloc::vec![0u8; self.block_size as usize];
        if self.read_block(block_num, &mut buf).is_err() {
            crate::dprintln!(
                "[ext4] read_inode({}) read_block({}) failed (table={} idx={})",
                ino, block_num, table_block, index
            );
            return Err(());
        }

        // A stale or partially-transferred inode-table block parses as a
        // plausible inode (wrong size, wrong block map) and surfaces far
        // from here as a truncated directory or a bogus ENOENT. Verify.
        if self.has_metadata_csum() {
            let raw = &buf[offset_in_block..offset_in_block + self.inode_size as usize];
            if !self.inode_csum_matches(ino, raw) {
                crate::dprintln!(
                    "[ext4] inode {} checksum mismatch; re-reading block {} directly",
                    ino,
                    block_num
                );
                self.read_block_direct(block_num, &mut buf)?;
                let raw = &buf[offset_in_block..offset_in_block + self.inode_size as usize];
                if !self.inode_csum_matches(ino, raw) {
                    crate::dprintln!("[ext4] inode {} still corrupt after direct re-read", ino);
                    return Err(());
                }
                self.repair_cached_block(block_num, &buf)?;
            }
        }

        let mut inode = Inode::default();
        let copy_size = core::cmp::min(self.inode_size as usize, core::mem::size_of::<Inode>());
        unsafe {
            core::ptr::copy_nonoverlapping(
                buf[offset_in_block..].as_ptr(),
                &mut inode as *mut Inode as *mut u8,
                copy_size,
            );
        }
        Ok(inode)
    }

    /// The block (and the byte offset within it) holding the on-disk image
    /// of inode `ino`. Shared by [`write_inode`] and the per-file fsync
    /// path (the inode image carries the extent root, size and timestamps,
    /// so it is part of every file's durability set).
    pub fn inode_table_block(&self, ino: u32) -> Result<(u64, usize), ()> {
        let sb = self.superblock.lock();
        let inodes_per_group = sb.inodes_per_group;
        drop(sb);

        if ino == 0 || ino as u64 > self.groups_count as u64 * inodes_per_group as u64 {
            return Err(());
        }

        let group = (ino - 1) / inodes_per_group;
        let index = (ino - 1) % inodes_per_group;

        let desc = self.read_group_desc(group)?;
        let table_block = desc.inode_table();
        let byte_offset = index as u64 * self.inode_size as u64;
        // Checked: a corrupt descriptor's 64-bit inode-table start could
        // wrap this addition past the filesystem's block count and back
        // into a valid low block, which read_block would then happily
        // return as an inode block.
        let block_num = table_block
            .checked_add(byte_offset / self.block_size as u64)
            .ok_or(())?;
        let offset_in_block = (byte_offset % self.block_size as u64) as usize;
        if offset_in_block + self.inode_size as usize > self.block_size as usize {
            return Err(());
        }
        Ok((block_num, offset_in_block))
    }

    /// Write an inode back to the on-disk table.
    pub fn write_inode(&self, ino: u32, inode: &Inode) -> Result<(), ()> {
        let (block_num, offset_in_block) = self.inode_table_block(ino)?;

        let mut buf = alloc::vec![0u8; self.block_size as usize];
        self.read_block(block_num, &mut buf)?;

        let copy_size = core::cmp::min(self.inode_size as usize, core::mem::size_of::<Inode>());
        unsafe {
            core::ptr::copy_nonoverlapping(
                inode as *const Inode as *const u8,
                buf[offset_in_block..].as_mut_ptr(),
                copy_size,
            );
        }

        // Recompute the inode checksum over the full on-disk inode, which may
        // be larger than our `Inode` struct (bytes past the struct are
        // whatever we read back, and must still be covered).
        //
        // `ext2fs_inode_csum` zeroes i_checksum_lo (0x7C) and, when the inode
        // is long enough to have it, i_checksum_hi (0x82), then CRCs the whole
        // inode contiguously. The zeroed bytes are part of the hashed stream,
        // so they must be written as zeros rather than skipped.
        if self.has_metadata_csum() {
            let isize = self.inode_size as usize;
            if offset_in_block + isize <= buf.len() {
                let raw = &mut buf[offset_in_block..offset_in_block + isize];
                // i_extra_isize (u16 at 0x80) decides whether the high half of
                // the checksum is inside this inode at all. It exists only
                // when the inode is larger than the 128-byte old format.
                let extra_isize = if isize > EXT4_GOOD_OLD_INODE_SIZE {
                    u16::from_le_bytes([raw[0x80], raw[0x81]]) as usize
                } else {
                    0
                };
                let has_hi = isize > EXT4_GOOD_OLD_INODE_SIZE && extra_isize >= 4;

                raw[0x7C] = 0;
                raw[0x7D] = 0;
                if has_hi {
                    raw[0x82] = 0;
                    raw[0x83] = 0;
                }

                let mut csum = self.object_csum_seed(ino, inode.generation);
                crc32c::crc32c(&mut csum, raw);

                raw[0x7C..0x7E].copy_from_slice(&(csum as u16).to_le_bytes());
                if has_hi {
                    raw[0x82..0x84].copy_from_slice(&((csum >> 16) as u16).to_le_bytes());
                }
            }
        }

        self.write_block(block_num, &buf)
    }

    // ── Extent-based block mapping ───────────────────────────────────────

    /// Translate a logical file block to a physical disk block for `inode`.
    ///
    /// Handles both extent-tree and classic indirect block map inodes
    /// (the latter via the ext2 fallback — not yet implemented for ext4).
    /// Maps a logical block of an inode to a physical block.
    ///
    /// `Ok(None)` is a **hole**: the block is not backed by anything and
    /// reads as zeros. `Err` is a **failed lookup**: the extent tree could
    /// not be walked (a block of the tree could not be read). The two must
    /// not be conflated: a failed lookup that is reported as a hole hands
    /// the reader zeros where the file's data should be, and a program that
    /// parses the result -- the dynamic loader, for one -- then walks off
    /// the end of a structure and dereferences a null pointer.
    pub fn logical_to_physical(&self, inode: &Inode, logical_block: u64) -> Result<Option<u64>, ()> {
        if inode.uses_extents() {
            // The inode `block` field (60 bytes) is the root of the extent tree.
            let root_data: [u8; 60] = unsafe {
                core::mem::transmute(inode.block)
            };
            let bs = self.block_size;
            let result = extents::lookup_extent(&root_data, logical_block, |blk| {
                let mut buf = alloc::vec![0u8; bs as usize];
                self.read_block(blk, &mut buf)?;
                Ok(buf)
            })
            .ok_or(())?;
            match result {
                extents::ExtentLookup::Mapped { phys_block, .. } => Ok(Some(phys_block)),
                extents::ExtentLookup::Hole { .. } => Ok(None),
            }
        } else {
            // Classic indirect block map (ext2/ext3 style).
            let p = self.block_size / 4; // pointers per block
            if logical_block < 12 {
                let phys = inode.block[logical_block as usize];
                if phys == 0 { Ok(None) } else { Ok(Some(phys as u64)) }
            } else {
                let mut rel_idx = (logical_block - 12) as u32;
                
                // A zero pointer is a hole; a failed block read is an error.
                let read_ptr = |block: u32, index: u32| -> Result<Option<u64>, ()> {
                    if block == 0 { return Ok(None); }
                    // index is a slot in a p-entry pointer block; a larger
                    // one would slice past the buffer below.
                    if index >= p { return Err(()); }
                    let mut buf = alloc::vec![0u8; self.block_size as usize];
                    self.read_block(block as u64, &mut buf)?;
                    let offset = index as usize * 4;
                    let ptr = u32::from_le_bytes(buf[offset..offset+4].try_into().unwrap());
                    if ptr == 0 { Ok(None) } else { Ok(Some(ptr as u64)) }
                };

                if rel_idx < p {
                    read_ptr(inode.block[12], rel_idx)
                } else {
                    rel_idx -= p;
                    if rel_idx < p * p {
                        let ind1 = read_ptr(inode.block[13], rel_idx / p)?.ok_or(())?;
                        read_ptr(ind1 as u32, rel_idx % p)
                    } else {
                        rel_idx -= p * p;
                        // Past the triple-indirect range there is no mapping
                        // at all; without this guard the tind index below
                        // exceeds a pointer block and read_ptr slices past it.
                        if rel_idx as u64 >= (p as u64) * (p as u64) * (p as u64) {
                            return Err(());
                        }
                        let ind1 = read_ptr(inode.block[14], rel_idx / (p * p))?.ok_or(())?;
                        let ind2 = read_ptr(ind1 as u32, (rel_idx / p) % p)?.ok_or(())?;
                        read_ptr(ind2 as u32, rel_idx % p)
                    }
                }
            }
        }
    }

    /// Allocate (if needed) the physical block for `logical_block` of a
    /// classic indirect-block-map inode (no EXTENTS flag), mirroring the
    /// ext2 driver: direct blocks 0-11 plus single indirect via block[12].
    /// Mutates `inode` in place; the caller persists it with write_inode.
    pub fn classic_get_or_alloc(&self, ino: u32, inode: &mut Inode, logical: u64) -> Result<u64, ()> {
        let bs = self.block_size as usize;
        let p = (bs / 4) as u64; // pointers per indirect block
        if logical < 12 {
            let i = logical as usize;
            if inode.block[i] == 0 {
                inode.block[i] = self.alloc_block()? as u32;
                inode.blocks_lo += (bs / 512) as u32;
                self.write_inode(ino, inode)?;
            }
            return Ok(inode.block[i] as u64);
        }
        let rel = logical - 12;
        if rel >= p {
            // Double/triple indirect allocation unsupported (same limit as ext2).
            return Err(());
        }
        if inode.block[12] == 0 {
            inode.block[12] = self.alloc_block()? as u32;
            inode.blocks_lo += (bs / 512) as u32;
            self.write_inode(ino, inode)?;
        }
        let indirect = inode.block[12];
        let mut buf = alloc::vec![0u8; bs];
        self.read_block(indirect as u64, &mut buf)?;
        let off = rel as usize * 4;
        let mut ptr = u32::from_le_bytes(buf[off..off + 4].try_into().map_err(|_| ())?);
        if ptr == 0 {
            ptr = self.alloc_block()? as u32;
            buf[off..off + 4].copy_from_slice(&ptr.to_le_bytes());
            self.write_block(indirect as u64, &buf)?;
            inode.blocks_lo += (bs / 512) as u32;
            self.write_inode(ino, inode)?;
        }
        Ok(ptr as u64)
    }

    /// Recursively free all blocks mapped in the extent tree.
    pub fn free_extent_tree(&self, inode: &Inode) -> Result<(), ()> {
        if !inode.uses_extents() { return Ok(()); }
        let root_data: [u8; 60] = unsafe { core::mem::transmute(inode.block) };
        self.free_extent_node(&root_data)
    }

    fn free_extent_node(&self, node_data: &[u8]) -> Result<(), ()> {
        let hdr = extents::read_header(node_data, 0);
        if hdr.magic != EXT4_EXT_MAGIC { return Err(()); }
        // entries comes off the disk: bound it by what this node holds.
        let capacity = (node_data.len().saturating_sub(extents::HEADER_SIZE)) / extents::ENTRY_SIZE;
        if hdr.entries as usize > capacity { return Err(()); }
        
        if hdr.depth == 0 {
            // Leaf node: free all extents
            for i in 0..hdr.entries as usize {
                let ext = extents::read_extent(node_data, extents::HEADER_SIZE + i * extents::ENTRY_SIZE);
                let start_phys = ((ext.start_hi as u64) << 32) | (ext.start_lo as u64);
                // The extent length is limited to 32768, so loop is fine
                for offset in 0..ext.len as u64 {
                    let _ = self.free_block(start_phys + offset);
                }
            }
        } else {
            // Index node: free all child nodes and then the blocks themselves
            for i in 0..hdr.entries as usize {
                let idx = extents::read_idx(node_data, extents::HEADER_SIZE + i * extents::ENTRY_SIZE);
                let child_phys = idx.leaf();
                
                let mut buf = alloc::vec![0u8; self.block_size as usize];
                if self.read_block(child_phys, &mut buf).is_ok() {
                    let _ = self.free_extent_node(&buf);
                }
                let _ = self.free_block(child_phys);
            }
        }
        Ok(())
    }

    /// Free all blocks mapped to an inode, supporting both extent trees and classic indirect mapping.
    pub fn free_all_inode_blocks(&self, inode: &mut Inode) -> Result<(), ()> {
        if inode.uses_extents() {
            self.free_extent_tree(inode)?;
            let hdr = ExtentHeader {
                magic: EXT4_EXT_MAGIC,
                entries: 0,
                max: 4,
                depth: 0,
                generation: 0,
            };
            unsafe {
                core::ptr::write_unaligned(
                    core::ptr::addr_of_mut!(inode.block) as *mut ExtentHeader,
                    hdr,
                );
            }
        } else {
            let bs = self.block_size as usize;
            for i in 0..12 {
                let blk = inode.block[i];
                if blk != 0 {
                    let _ = self.free_block(blk as u64);
                    inode.block[i] = 0;
                }
            }
            if inode.block[12] != 0 {
                let ind = inode.block[12];
                let mut ibuf = alloc::vec![0u8; bs];
                if self.read_block(ind as u64, &mut ibuf).is_ok() {
                    for chunk in ibuf.chunks_exact(4) {
                        let b = u32::from_le_bytes(chunk.try_into().unwrap_or([0; 4]));
                        if b != 0 {
                            let _ = self.free_block(b as u64);
                        }
                    }
                }
                let _ = self.free_block(ind as u64);
                inode.block[12] = 0;
            }
            if inode.block[13] != 0 {
                let dind = inode.block[13];
                let mut dbuf = alloc::vec![0u8; bs];
                if self.read_block(dind as u64, &mut dbuf).is_ok() {
                    for dchunk in dbuf.chunks_exact(4) {
                        let ind = u32::from_le_bytes(dchunk.try_into().unwrap_or([0; 4]));
                        if ind != 0 {
                            let mut ibuf = alloc::vec![0u8; bs];
                            if self.read_block(ind as u64, &mut ibuf).is_ok() {
                                for chunk in ibuf.chunks_exact(4) {
                                    let b = u32::from_le_bytes(chunk.try_into().unwrap_or([0; 4]));
                                    if b != 0 {
                                        let _ = self.free_block(b as u64);
                                    }
                                }
                            }
                            let _ = self.free_block(ind as u64);
                        }
                    }
                }
                let _ = self.free_block(dind as u64);
                inode.block[13] = 0;
            }
            if inode.block[14] != 0 {
                let tind = inode.block[14];
                let mut tbuf = alloc::vec![0u8; bs];
                if self.read_block(tind as u64, &mut tbuf).is_ok() {
                    for tchunk in tbuf.chunks_exact(4) {
                        let dind = u32::from_le_bytes(tchunk.try_into().unwrap_or([0; 4]));
                        if dind != 0 {
                            let mut dbuf = alloc::vec![0u8; bs];
                            if self.read_block(dind as u64, &mut dbuf).is_ok() {
                                for dchunk in dbuf.chunks_exact(4) {
                                    let ind = u32::from_le_bytes(dchunk.try_into().unwrap_or([0; 4]));
                                    if ind != 0 {
                                        let mut ibuf = alloc::vec![0u8; bs];
                                        if self.read_block(ind as u64, &mut ibuf).is_ok() {
                                            for chunk in ibuf.chunks_exact(4) {
                                                let b = u32::from_le_bytes(chunk.try_into().unwrap_or([0; 4]));
                                                if b != 0 {
                                                    let _ = self.free_block(b as u64);
                                                }
                                            }
                                        }
                                        let _ = self.free_block(ind as u64);
                                    }
                                }
                            }
                            let _ = self.free_block(dind as u64);
                        }
                    }
                }
                let _ = self.free_block(tind as u64);
                inode.block[14] = 0;
            }
        }
        inode.blocks_lo = 0;
        inode.size_lo = 0;
        inode.size_hi = 0;
        Ok(())
    }

    // ── Data reading ─────────────────────────────────────────────────────

    /// Read `count` bytes from `inode` starting at byte `offset`.
    ///
    /// Returns the bytes actually read (may be < count at EOF).
    pub fn read_inode_data(
        &self,
        inode: &Inode,
        offset: usize,
        buf: &mut [u8],
    ) -> Result<usize, ()> {
        let file_size = inode.size() as usize;
        if offset >= file_size {
            return Ok(0);
        }
        let count = core::cmp::min(buf.len(), file_size - offset);

        // Fast symlink: target stored directly in the inode's block array.
        // ext4 keeps it inline only when the target is STRICTLY shorter than
        // 60 bytes (EXT4_N_BLOCKS * 4, ext4_inode_is_fast_symlink): a target
        // of exactly 60 is a SLOW symlink whose i_block holds block
        // pointers, which the <= comparison misread as the target string
        // (garbage path -> fontconfig "partial character" on every conf.d
        // entry whose target is exactly 60 bytes).
        if inode.is_symlink() && file_size < 60 {
            let root_data: [u8; 60] = unsafe { core::mem::transmute(inode.block) };
            buf[..count].copy_from_slice(&root_data[offset..offset + count]);
            return Ok(count);
        }

        // Inline data (data stored in inode body & xattrs).
        if (inode.flags & EXT4_INLINE_DATA_FL) != 0 {
            if file_size <= 60 {
                let root_data: [u8; 60] = unsafe { core::mem::transmute(inode.block) };
                buf[..count].copy_from_slice(&root_data[offset..offset + count]);
                return Ok(count);
            } else {
                crate::println!("ext4: large inline data reading not yet supported");
                return Err(());
            }
        }

        let bs = self.block_size as usize;

        let mut bytes_read = 0;
        let mut pos = offset;

        // One partial block at a time (head/tail), grouped runs in the
        // aligned middle (one cache/device batch per contiguous run).
        let mut one_block = |pos: usize, bytes_read: usize, count: usize, buf: &mut [u8]| -> Result<usize, ()> {
            let logical_block = (pos / bs) as u64;
            let offset_in_block = pos % bs;
            let chunk = core::cmp::min(bs - offset_in_block, count - bytes_read);
            if let Some(phys) = self.logical_to_physical(inode, logical_block)? {
                let mut block_buf = alloc::vec![0u8; bs];
                self.read_block(phys, &mut block_buf)?;
                buf[bytes_read..bytes_read + chunk]
                    .copy_from_slice(&block_buf[offset_in_block..offset_in_block + chunk]);
            } else {
                for b in &mut buf[bytes_read..bytes_read + chunk] {
                    *b = 0;
                }
            }
            Ok(chunk)
        };

        if pos % bs != 0 && bytes_read < count {
            let chunk = one_block(pos, bytes_read, count, buf)?;
            bytes_read += chunk;
            pos += chunk;
        }

        while count - bytes_read >= bs {
            let logical_block = (pos / bs) as u64;
            let Some(phys0) = self.logical_to_physical(inode, logical_block)? else {
                // Hole: one zero block, then re-group.
                for b in &mut buf[bytes_read..bytes_read + bs] {
                    *b = 0;
                }
                bytes_read += bs;
                pos += bs;
                continue;
            };
            // Contiguous run of device blocks (extent cache hits make
            // the probes cheap; the device read itself is one batch).
            let max_blocks = ((count - bytes_read) / bs) as u64;
            let mut run = 1u64;
            while run < max_blocks {
                match self.logical_to_physical(inode, logical_block + run) {
                    Ok(Some(p)) if p == phys0 + run => run += 1,
                    _ => break,
                }
            }
            let run_bytes = (run as usize) * bs;
            self.read_blocks_into(
                phys0,
                &mut buf[bytes_read..bytes_read + run_bytes],
            )?;
            bytes_read += run_bytes;
            pos += run_bytes;
        }

        if bytes_read < count {
            let chunk = one_block(pos, bytes_read, count, buf)?;
            bytes_read += chunk;
        }
        Ok(bytes_read)
    }

    // ── Directory iteration ──────────────────────────────────────────────

    /// Iterate over directory entries in `inode`, calling `callback` for each.
    ///
    /// `dir_ino` is the inode number `inode` was read from; the directory
    /// block checksum is seeded with it (and the inode's generation).
    ///
    /// Returns `Ok(())` on success (including a callback that asked to
    /// stop) or `Err(())` on I/O error or an invalid directory block.
    /// A malformed block is an error, not an early end: silently
    /// returning the entries parsed before it is exactly how a partial
    /// listing (or a spurious ENOENT) is produced with nothing logged.
    pub fn iter_dir<F>(&self, dir_ino: u32, inode: &Inode, mut callback: F) -> Result<(), ()>
    where
        F: FnMut(u32, &str, u8) -> bool, // (inode_num, name, file_type) -> continue?
    {
        if !inode.is_dir() {
            return Err(());
        }
        let size = inode.size() as usize;
        let bs = self.block_size as usize;
        // A directory always holds at least "." and "..": a zero size is a
        // corrupt inode, and returning an empty listing for it would make
        // every lookup inside it a silent ENOENT.
        if size == 0 {
            crate::dprintln!("[ext4] dir ino={} zero size", dir_ino);
            return Err(());
        }
        // An inode whose i_size exceeds the whole filesystem is corrupt;
        // scanning it would walk millions of hole blocks.
        if size as u64 > self.total_blocks.saturating_mul(self.block_size as u64) {
            crate::dprintln!("[ext4] dir ino={} absurd size {}", dir_ino, size);
            return Err(());
        }
        let mut buf = alloc::vec![0u8; bs];

        for lb in 0..size.div_ceil(bs) {
            let offset = lb * bs;
            let chunk = core::cmp::min(bs, size - offset);
            let n = self.read_inode_data(inode, offset, &mut buf[..chunk])?;
            // read_inode_data promises all-or-error today; check it rather
            // than trusting that: a short read would leave the previous
            // block's tail in `buf` and parse it as this block's entries.
            if n != chunk {
                crate::dprintln!(
                    "[ext4] dir ino={} block {} short read {}/{}",
                    dir_ino,
                    lb,
                    n,
                    chunk
                );
                return Err(());
            }

            // Verify the block before parsing it. A wrong block (stale
            // cache entry, partial transfer) otherwise parses as a
            // directory that simply ends early at the first bad rec_len.
            //
            // `csum_state` is kept so the parser below can tell a block that
            // *verified* from one that carries no checksum at all: `None`
            // (no dir_entry_tail) is only legitimate for htree root/index
            // blocks, and must not silently cover a linear block whose tail
            // was lost.
            let mut csum_state: Option<bool> = None;
            if chunk == bs && self.has_metadata_csum() {
                csum_state = self.dir_block_csum(dir_ino, inode, &buf[..bs]);
                match csum_state {
                    Some(true) | None => {}
                    Some(false) => {
                        let phys = self.logical_to_physical(inode, lb as u64)?;
                        let Some(phys) = phys else {
                            crate::dprintln!(
                                "[ext4] dir ino={} block {} checksum mismatch in a hole",
                                dir_ino,
                                lb
                            );
                            return Err(());
                        };
                        crate::dprintln!(
                            "[ext4] dir ino={} block {} checksum mismatch; re-reading block {} directly",
                            dir_ino,
                            lb,
                            phys
                        );
                        self.read_block_direct(phys, &mut buf[..bs])?;
                        if self.dir_block_csum(dir_ino, inode, &buf[..bs]) == Some(false) {
                            crate::dprintln!(
                                "[ext4] dir ino={} block {} still corrupt after direct re-read",
                                dir_ino,
                                lb
                            );
                            return Err(());
                        }
                        self.repair_cached_block(phys, &buf[..bs])?;
                        csum_state = Some(true);
                    }
                }
            }

            let mut pos = 0usize;
            let mut saw_real = false;
            while pos + 8 <= chunk {
                let entry = unsafe {
                    core::ptr::read_unaligned(buf[pos..].as_ptr() as *const DirEntry)
                };
                let rec_len = entry.rec_len as usize;
                // ext4_check_dir_entry's rules: a real dirent has a
                // 4-aligned rec_len of at least 8 that stays inside the
                // block and leaves room for its name.
                if rec_len == 0 || rec_len < 8 || rec_len % 4 != 0 || pos + rec_len > chunk {
                    crate::dprintln!(
                        "[ext4] dir ino={} block {} bad dirent at pos={} rec_len={}",
                        dir_ino,
                        lb,
                        pos,
                        rec_len
                    );
                    return Err(());
                }
                if 8 + entry.name_len as usize > rec_len {
                    crate::dprintln!(
                        "[ext4] dir ino={} block {} dirent at pos={} name_len {} > rec_len {}",
                        dir_ino,
                        lb,
                        pos,
                        entry.name_len,
                        rec_len
                    );
                    return Err(());
                }
                if entry.inode != 0 && entry.name_len > 0 {
                    saw_real = true;
                    let name_end = pos + 8 + entry.name_len as usize;
                    // ext4 names are arbitrary bytes; the VFS compares
                    // UTF-8 strings. An invalid name must not silently
                    // become "" (it then can never match a lookup and the
                    // entry looks absent) -- keep the old fallback, but say
                    // so.
                    let name = match core::str::from_utf8(&buf[pos + 8..name_end]) {
                        Ok(n) => n,
                        Err(_) => {
                            crate::dprintln!(
                                "[ext4-inv] dir ino={} block {} non-UTF-8 name at pos={}",
                                dir_ino,
                                lb,
                                pos
                            );
                            ""
                        }
                    };
                    if !callback(entry.inode, name, entry.file_type) {
                        return Ok(());
                    }
                }
                pos += rec_len;
            }
            // Entries tile a full block exactly (a dir_entry_tail or a dx
            // fake dirent covers the remainder). A stream that ends short
            // is malformed -- and for a partially-corrupt block this is
            // the check that fires even when the checksum was skipped.
            if chunk == bs && pos != bs {
                crate::dprintln!(
                    "[ext4] dir ino={} block {} entry stream ends at {} of {}",
                    dir_ino,
                    lb,
                    pos,
                    bs
                );
                return Err(());
            }
            // A full block on a checksummed filesystem ends in a
            // dir_entry_tail -- except the htree root block (lb 0, holds
            // "." and "..") and htree index blocks (a single fake dirent
            // with inode 0 covering the block). No tail *and* real entries
            // means the tail was lost and this block was parsed with no
            // integrity check at all: exactly the silent-truncation path
            // this function exists to close. Diagnostic only for now --
            // upgrade to Err once a boot confirms no legitimate block hits
            // it.
            if csum_state.is_none() && chunk == bs && lb > 0 && saw_real {
                crate::dprintln!(
                    "[ext4-inv] dir ino={} block {}: real entries but no dir_entry_tail; parsed unverified",
                    dir_ino,
                    lb
                );
            }
        }
        Ok(())
    }
}

// ── Per-file/directory node ──────────────────────────────────────────────────

pub struct Ext4Node {
    pub fs: Arc<Ext4Fs>,
    pub ino: u32,
    pub inode: SleepMutex<Inode>,
    /// Runtime mutation generation for this node handle. Bumped (under
    /// `inode` lock) by every method that changes size, block mapping, or
    /// data contents: `write_at`, `truncate`, and the directory-block
    /// mutators `add_entry`/`unlink`. `read_at` snapshots the `Inode` copy
    /// and this counter under the lock, drops the lock for the data read,
    /// then rechecks: a changed generation means a mutator ran mid-read
    /// (its blocks may have been freed/reallocated under the snapshot), so
    /// the read retries once from a fresh snapshot instead of returning
    /// another file's data. Coverage is per-`Ext4Node`-Arc (same open
    /// file): distinct opens create distinct nodes with distinct cached
    /// `Inode` copies, a pre-existing divergence this counter does not
    /// attempt to fix. Metadata-only mutators (chmod/chown/set_times)
    /// leave size/mapping/data untouched and do not bump.
    pub mutation_gen: AtomicU64,
}

impl Ext4Node {
    /// Open an inode by number, reading it from disk.
    pub fn new(fs: Arc<Ext4Fs>, ino: u32) -> Result<Self, ()> {
        let inode = fs.read_inode(ino)?;
        Ok(Self {
            fs,
            ino,
            inode: SleepMutex::new(inode),
            mutation_gen: AtomicU64::new(0),
        })
    }

    /// Build the swap-file geometry for `swapon(2)`: a regular, 4 KiB-block
    /// aligned file whose every page has a mapped (non-hole) physical block.
    pub fn swap_geometry(
        &self,
    ) -> Result<(Arc<dyn SectorReader>, Vec<u64>, usize), u64> {
        let inode = self.inode.lock();
        if !inode.is_regular() {
            return Err(crate::errno::sys::EINVAL);
        }
        let bs = self.fs.block_size as usize;
        if bs != PAGE_SIZE as usize {
            return Err(crate::errno::sys::EINVAL);
        }
        let size = inode.size() as usize;
        if size == 0 || size % (PAGE_SIZE as usize) != 0 {
            return Err(crate::errno::sys::EINVAL);
        }
        let pages = size / (PAGE_SIZE as usize);
        if pages > 1_048_576 {
            return Err(crate::errno::sys::EINVAL);
        }
        let mut blocks = Vec::with_capacity(pages);
        for logical in 0..pages as u64 {
            match self.fs.logical_to_physical(&inode, logical) {
                Ok(Some(phys)) if phys < self.fs.total_blocks => blocks.push(phys),
                _ => return Err(crate::errno::sys::EINVAL),
            }
        }
        Ok((self.fs.reader.clone(), blocks, bs))
    }

    /// Advance the mutation generation. Mutators call this while holding
    /// `inode` lock (the `add_entry`/`unlink` dir-block bumps happen just
    /// after their guard drops, but after the block write itself, and
    /// `fetch_add` is atomic regardless), so the bump is ordered w.r.t.
    /// `read_at` snapshots, which load `mutation_gen` under the same lock.
    /// Wrapping is fine: a read only compares equality across one attempt.
    fn bump_gen(&self) {
        self.mutation_gen.fetch_add(1, Ordering::AcqRel);
    }

    pub(crate) fn add_entry(&self, name: &str, child_ino: u32, file_type: u8) -> Result<(), u64> {
        let parent = self.inode.lock();
        if !parent.is_dir() { return Err(crate::errno::sys::ENOTDIR); }
        let bs = self.fs.block_size as usize;
        let parent_size = parent.size() as usize;
        let required_len = ((8 + name.len() + 3) & !3) as u16;
        let mut found_space = false;
        let mut pos = 0;
        let mut target_block_buf = alloc::vec![0u8; bs];
        while pos < parent_size {
            let logical_block = (pos / bs) as u64;
            if let Some(phys_block) = self
                .fs
                .logical_to_physical(&parent, logical_block)
                .map_err(|_| EIO)?
            {
                if self.fs.read_block(phys_block, &mut target_block_buf).is_ok() {
                    let mut block_pos = 0;
                    while block_pos + 8 <= bs {
                        let mut entry = unsafe { core::ptr::read_unaligned(target_block_buf[block_pos..].as_ptr() as *const DirEntry) };
                        if entry.rec_len == 0 { break; }
                        // The trailing dir_entry_tail of a checksummed
                        // directory looks like free space (inode 0) but holds
                        // the block CRC. It is always the last 12 bytes of
                        // the block, so stop here rather than reusing it.
                        if entry.file_type == EXT4_FT_DIR_TAIL { break; }
                        // A bad rec_len would make the split below write
                        // past the block; treat it as the end of usable space.
                        if entry.rec_len < 8 || block_pos + entry.rec_len as usize > bs {
                            break;
                        }
                        let actual_len = if entry.inode == 0 { 0 } else { ((8 + entry.name_len as u16 + 3) & !3) };
                        if entry.rec_len >= actual_len + required_len {
                            if entry.inode != 0 {
                                let old_rec_len = entry.rec_len;
                                entry.rec_len = actual_len;
                                unsafe { core::ptr::write_unaligned(target_block_buf[block_pos..].as_mut_ptr() as *mut DirEntry, entry); }
                                block_pos += actual_len as usize;
                                let new_entry = DirEntry { inode: child_ino, rec_len: old_rec_len - actual_len, name_len: name.len() as u8, file_type };
                                unsafe { core::ptr::write_unaligned(target_block_buf[block_pos..].as_mut_ptr() as *mut DirEntry, new_entry); }
                                target_block_buf[block_pos + 8..block_pos + 8 + name.len()].copy_from_slice(name.as_bytes());
                            } else {
                                let old_rec_len = entry.rec_len;
                                let new_entry = DirEntry { inode: child_ino, rec_len: old_rec_len, name_len: name.len() as u8, file_type };
                                unsafe { core::ptr::write_unaligned(target_block_buf[block_pos..].as_mut_ptr() as *mut DirEntry, new_entry); }
                                target_block_buf[block_pos + 8..block_pos + 8 + name.len()].copy_from_slice(name.as_bytes());
                            }
                            self.fs.update_dir_block_csum(self.ino, &parent, &mut target_block_buf);
                            let _ = self.fs.write_block(phys_block, &target_block_buf);
                            found_space = true;
                            break;
                        }
                        block_pos += entry.rec_len as usize;
                    }
                }
            }
            if found_space { break; }
            pos += bs;
        }
        if !found_space {
            let mut new_block = alloc::vec![0u8; bs];
            // A checksummed directory reserves the last 12 bytes of every
            // block for the dir_entry_tail, so the entry stops short of it.
            let usable = if self.fs.has_metadata_csum() { bs - 12 } else { bs };
            let new_entry = DirEntry { inode: child_ino, rec_len: usable as u16, name_len: name.len() as u8, file_type };
            unsafe { core::ptr::write_unaligned(new_block.as_mut_ptr() as *mut DirEntry, new_entry); }
            new_block[8..8 + name.len()].copy_from_slice(name.as_bytes());
            self.fs.init_dir_block_tail(self.ino, &parent, &mut new_block);
            drop(parent);
            self.write_at(parent_size, &new_block)?;
        }
        self.bump_gen();
        Ok(())
    }

}

/// Bring DSO-cached frames covering `[offset, offset + buf.len())` in line
/// with bytes just written to the backing file.
///
/// The mmap read path serves a cached frame without ever calling `read_at`
/// (`filemmap::preload_file_page` -> `dsocache::lookup_and_retain`), so a
/// write(2) that only updated the disk would leave a later mmap read
/// returning stale bytes -- and a dirty MAP_SHARED writeback of the stale
/// frame would clobber the written data. Copy the written bytes into the
/// cached frame instead (the same write-through the tmpfs F5 fix does in
/// `TmpFsNode::write_at`).
///
/// Lock order: the caller holds the node's inode lock; DSO_CACHE is taken
/// inside it exactly like the tmpfs read/write paths (node lock ->
/// DSO_CACHE, AGENTS.md §1). No mm lock may be held. `cache_id` is computed
/// by the caller before it takes the inode guard: a `self.cache_id()` call
/// next to the guard would borrow all of `self`.
fn sync_dso_cache(cache_id: u64, offset: usize, buf: &[u8]) {
    let mut done = 0usize;
    while done < buf.len() {
        let pos = offset + done;
        let page_off = pos & !(PAGE_SIZE as usize - 1);
        let in_page = pos - page_off;
        let chunk = (PAGE_SIZE as usize - in_page).min(buf.len() - done);
        if let Some(frame) = dsocache::lookup_and_retain(cache_id, page_off as u64) {
            // SAFETY: `lookup_and_retain` holds one reference on the frame,
            // it is a whole PAGE_SIZE block reachable through the HHDM
            // direct map, and the copy is bounded to that one page.
            // `copy`, not `copy_nonoverlapping`: the caller can be the
            // writeback path itself, passing the cached frame as `buf`.
            let dst = (frame.0 + HHDM_BASE.0) as *mut u8;
            unsafe {
                core::ptr::copy(buf[done..].as_ptr(), dst.add(in_page), chunk);
            }
            dsocache::release(cache_id, page_off as u64);
        }
        done += chunk;
    }
}

/// Zero DSO-cached bytes in `[start, end)` after a truncate changed the file
/// size. The mmap path serves a cached frame without consulting the inode
/// size, so bytes the file no longer has (shrink) or that the extend path
/// zeroed on disk must be zeroed in the cache too.
///
/// Lock order: same as `sync_dso_cache` (node lock -> DSO_CACHE).
fn zero_dso_cache(cache_id: u64, start: usize, end: usize) {
    if end <= start {
        return;
    }
    // Nothing cached in range: skip the page walk entirely. This matters for
    // a huge sparse size (ftruncate takes an arbitrary u64): without it a
    // truncate of a multi-GiB range would probe one DSO lookup per page.
    if dsocache::stats_for_range(cache_id, start as u64, end as u64).nr_cache == 0 {
        return;
    }
    let mut page_off = start & !(PAGE_SIZE as usize - 1);
    while page_off < end {
        let from = start.max(page_off) - page_off;
        let to = end.min(page_off + PAGE_SIZE as usize) - page_off;
        if let Some(frame) = dsocache::lookup_and_retain(cache_id, page_off as u64) {
            // SAFETY: `lookup_and_retain` holds one reference on the frame,
            // it is a whole PAGE_SIZE block reachable through the HHDM
            // direct map, and `[from, to)` lies inside that one page.
            let dst = (frame.0 + HHDM_BASE.0) as *mut u8;
            unsafe {
                core::ptr::write_bytes(dst.add(from), 0, to - from);
            }
            dsocache::release(cache_id, page_off as u64);
        }
        page_off += PAGE_SIZE as usize;
    }
}

impl FileNode for Ext4Node {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize, u64> {
        // Snapshot-drop-recheck (Ferrite shape + generation guard).
        // Ferrite copies (size, flags, i_block) under a brief spinlock
        // and reads unlocked; DragOS reverted that shape bare because
        // a concurrent truncate/realloc could free the snapshot's
        // blocks mid-read and return another file's data. The
        // generation counter closes that window without holding the
        // inode lock across device latency: mutators bump `mutation_gen` under
        // the lock (see `bump_gen` call sites), so a snapshot taken
        // before a mutation is detected by the recheck and retried
        // from a fresh snapshot; a snapshot taken after waits for the
        // mutator's lock and sees post-mutation state. `mutation_gen` is loaded
        // while holding the lock, paired with the `Inode` copy, so the
        // pair is consistent. On a second mismatch the read fails
        // with EIO rather than returning suspect bytes (the mmap fault
        // path maps Err to its fault-fail return).
        for attempt in 0..2 {
            if attempt > 0 {
                // A retry may read fewer bytes than the failed attempt
                // (e.g. the file shrank); stale bytes from attempt 0
                // must not leak into the caller's buffer.
                buf.fill(0);
            }
            let (snap, gen0) = {
                let inode = self.inode.lock();
                (*inode, self.mutation_gen.load(Ordering::Acquire))
            };
            match self.fs.read_inode_data(&snap, offset, buf) {
                Ok(n) => {
                    let gen1 = {
                        let _inode = self.inode.lock();
                        self.mutation_gen.load(Ordering::Acquire)
                    };
                    if gen1 == gen0 {
                        return Ok(n);
                    }
                }
                Err(_) => return Err(EIO),
            }
        }
        Err(EIO)
    }

    fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize, u64> {
        // Cache identity before the inode guard: `cache_id()` borrows all of
        // `self`, which the guard's field borrow would conflict with.
        let cache_id = self.cache_id();
        let mut inode = self.inode.lock();

        let to_write = buf.len();
        if to_write == 0 {
            return Ok(0);
        }
        // Entry bump: any snapshot taken before this write is invalidated
        // even if the write then fails part-way after allocating blocks
        // or overwriting data in place. The lock is held for the whole
        // write, so the completion bump below is what closes snapshots
        // racing the entry bump; both are cheap and monotonic.
        self.bump_gen();

        let new_size = core::cmp::max(inode.size() as usize, offset + to_write);
        
        // Cannot easily support inline data expansion yet.
        if (inode.flags & EXT4_INLINE_DATA_FL) != 0 && new_size > 60 {
            return Err(EIO);
        }

        // Fast symlink overwrite (strictly < 60, see the read path)
        if inode.is_symlink() && new_size < 60 {
            let mut root_data: [u8; 60] = unsafe { core::mem::transmute(inode.block) };
            root_data[offset..offset + to_write].copy_from_slice(buf);
            inode.block = unsafe { core::mem::transmute(root_data) };
            inode.size_lo = new_size as u32;
            self.fs.write_inode(self.ino, &inode).map_err(|_| EIO)?;
            self.bump_gen();
            return Ok(to_write);
        }

        let mut current_offset = offset;
        let mut bytes_written = 0;
        let bs = self.fs.block_size as usize;

        let mut block_buf = alloc::vec![0u8; bs];

        while bytes_written < to_write {
            let logical_block = (current_offset / bs) as u64;
            let offset_in_block = current_offset % bs;
            let chunk = core::cmp::min(bs - offset_in_block, to_write - bytes_written);

            let phys_block = match self
                .fs
                .logical_to_physical(&inode, logical_block)
                .map_err(|_| EIO)?
            {
                Some(phys) => phys,
                None => {
                    // Need to allocate!
                    if !inode.uses_extents() {
                        // Classic indirect-block-map file (e.g. no-extents disk).
                        self.fs
                            .classic_get_or_alloc(self.ino, &mut inode, logical_block)
                            .map_err(|_| EIO)?
                    } else {
                        let new_phys = self.fs.alloc_block().map_err(|_| EIO)?;
                        let mut root_data: [u8; 60] = unsafe { core::mem::transmute(inode.block) };

                        extents::insert_extent(
                            &mut root_data,
                            logical_block,
                            new_phys,
                            bs,
                            |blk| {
                                let mut bbuf = alloc::vec![0u8; bs];
                                self.fs.read_block(blk, &mut bbuf).map(|_| bbuf)
                            },
                            |blk, data| self.fs.write_block(blk, data),
                            || self.fs.alloc_block()
                        ).map_err(|_| EIO)?;

                        inode.block = unsafe { core::mem::transmute(root_data) };
                        inode.blocks_lo += (bs / 512) as u32;
                        new_phys
                    }
                }
            };

            if chunk < bs {
                self.fs.read_block(phys_block, &mut block_buf).map_err(|_| EIO)?;
            }
            
            block_buf[offset_in_block..offset_in_block + chunk]
                .copy_from_slice(&buf[bytes_written..bytes_written + chunk]);
                
            self.fs.write_block(phys_block, &block_buf).map_err(|_| EIO)?;

            // Keep the DSO page cache coherent with the bytes just written
            // (see sync_dso_cache): the mmap read path serves a cached frame
            // without calling read_at, and a later MAP_SHARED writeback of
            // that frame would clobber this write.
            sync_dso_cache(
                cache_id,
                current_offset,
                &buf[bytes_written..bytes_written + chunk],
            );

            bytes_written += chunk;
            current_offset += chunk;
        }

        let now = current_time_sec();
        inode.mtime = now;
        inode.ctime = now;
        if new_size > inode.size() as usize {
            inode.size_lo = new_size as u32;
            inode.size_hi = (new_size >> 32) as u32;
        }
        
        self.fs.write_inode(self.ino, &inode).map_err(|_| EIO)?;
        self.bump_gen();
        Ok(bytes_written)
    }

    /// Per-file fsync/fdatasync: flush exactly this file's dirty state.
    ///
    /// Order matters:
    /// 1. This inode's dirty MAP_SHARED pages (DSO cache) are written into
    ///    the block cache first — their `write_at` can allocate blocks and
    ///    dirty metadata that the block-set flush below must see. Shared
    ///    pages only, clamped to EOF (Linux writeback semantics).
    /// 2. Writebacks queued by unmap for this inode are drained (the idle
    ///    drain may not have reached them; fdatasync must not return while
    ///    they are still pending).
    /// 3. The durability set is computed from a snapshot of the inode:
    ///    the inode-table block (extent root, size, timestamps), the data
    ///    and structural blocks, and — conservatively — every group's
    ///    block/inode bitmap and the group-descriptor table. An allocation
    ///    for THIS file may have dirtied any group's bitmap since the last
    ///    global sync; if such a bitmap were lost across a crash, a block
    ///    this sync just made durable could be handed to another file.
    ///    Only the dirty members of the set are written.
    /// 4. [`Ext4Fs::sync_blocks`] flushes the set (journal commit +
    ///    checkpoint when a journal is live, direct home writes otherwise).
    ///
    /// A concurrent write racing this call is outside the contract (Linux
    /// does not linearize fdatasync against concurrent writers either).
    /// fdatasync(75) and fsync(74) share this path: the flush granularity
    /// is already per-file, and the inode image (which carries the size
    /// and extent metadata fdatasync must preserve) is one block either
    /// way.
    fn sync_file(&self) -> Result<(), u64> {
        // 1. Dirty shared mmap pages -> block cache.
        let cache_id = self.cache_id();
        crate::memory::filemmap::msync_writeback_range(cache_id, 0, u64::MAX);
        // 2. Unmap-queued writebacks for this inode.
        crate::memory::space::drain_deferred_writebacks_for(cache_id);

        // 3. Durability set from an inode snapshot (Inode is Copy).
        let snap = { *self.inode.lock() };
        let mut set: BTreeSet<u32> = BTreeSet::new();
        fn push(set: &mut BTreeSet<u32>, b: u64) {
            // The block cache keys on u32 (write_block rejects anything
            // above it), so a block number outside that range can never be
            // dirty and is skipped.
            if b <= u32::MAX as u64 {
                let _ = set.insert(b as u32);
            }
        }

        // 3a. The inode's own on-disk image.
        if let Ok((blk, _off)) = self.fs.inode_table_block(self.ino) {
            push(&mut set, blk);
        }

        // 3b. Data + structural blocks.
        if (snap.flags & EXT4_INLINE_DATA_FL) != 0
            || (snap.is_symlink() && snap.size() < 60)
        {
            // Inline data (<= 60 bytes) and fast symlinks keep their
            // payload inside the inode image (the same <60 bound the
            // read/write paths use); the inode-table block above covers
            // it. A fast symlink's i_block holds the target bytes, not
            // block pointers, so no block walk applies.
        } else if snap.uses_extents() {
            // SAFETY: `snap.block` is `[u32; 15]` (60 bytes); the transmute
            // reinterprets those exact bytes as the extent-tree root the
            // read/write paths already treat it as (see write_at /
            // logical_to_physical).
            let root_data: [u8; 60] = unsafe { core::mem::transmute(snap.block) };
            let max_logical = snap.size().div_ceil(self.fs.block_size as u64);
            let mut data = Vec::new();
            let mut index = Vec::new();
            extents::collect_mapped_blocks(
                &root_data,
                max_logical,
                |blk| {
                    let mut buf = alloc::vec![0u8; self.fs.block_size as usize];
                    self.fs.read_block(blk, &mut buf)?;
                    Ok(buf)
                },
                &mut data,
                &mut index,
            );
            for b in data {
                push(&mut set, b);
            }
            for b in index {
                push(&mut set, b);
            }
        } else {
            // Classic indirect map: data blocks via the tested per-logical
            // lookup, structural blocks from i_block[12..15] plus one level
            // of their entries. Deeper levels of a triple-indirect map are
            // not walked: this kernel's writer never creates them
            // (classic_get_or_alloc rejects beyond single indirect), so a
            // file needing them can only come from an external mkfs.
            let nblocks = snap.size().div_ceil(self.fs.block_size as u64);
            for l in 0..nblocks {
                if let Ok(Some(p)) = self.fs.logical_to_physical(&snap, l) {
                    push(&mut set, p);
                }
            }
            for slot in [12usize, 13, 14] {
                let ind = snap.block[slot] as u64;
                if ind == 0 {
                    continue;
                }
                push(&mut set, ind);
                if slot >= 13 {
                    // One level of index blocks under a double/triple
                    // pointer (their entries are data, covered above).
                    let mut buf = alloc::vec![0u8; self.fs.block_size as usize];
                    if self.fs.read_block(ind, &mut buf).is_ok() {
                        let p = (self.fs.block_size / 4) as usize;
                        for i in 0..p {
                            let ptr =
                                u32::from_le_bytes(buf[i * 4..i * 4 + 4].try_into().unwrap());
                            if ptr != 0 {
                                push(&mut set, ptr as u64);
                            }
                        }
                    }
                }
            }
        }

        // 3c. Group metadata: every group's block + inode bitmap and the
        //     group-descriptor table blocks (only dirty ones get written).
        for g in 0..self.fs.groups_count {
            if let Ok(desc) = self.fs.read_group_desc(g) {
                push(&mut set, desc.block_bitmap());
                push(&mut set, desc.inode_bitmap());
            }
        }
        let gdt_block: u64 = if self.fs.block_size == 1024 { 2 } else { 1 };
        let gdt_blocks = ((self.fs.groups_count as u64) * (self.fs.desc_size as u64))
            .div_ceil(self.fs.block_size as u64);
        for i in 0..gdt_blocks {
            push(&mut set, gdt_block + i);
        }
        // 3d. Superblock block (written only if dirty; the in-memory free
        //     counts are not part of this contract — Linux fdatasync does
        //     not persist the superblock either).
        push(&mut set, if self.fs.block_size == 1024 { 1 } else { 0 });

        // 4. Flush the set's dirty blocks.
        self.fs.sync_blocks(&set).map_err(|_| EIO)?;
        Ok(())
    }

    fn lookup(&self, name: &str) -> Result<Arc<dyn FileNode>, u64> {
        let inode = self.inode.lock();
        if !inode.is_dir() {
            return Err(ENOTDIR);
        }

        let mut found_ino: Option<u32> = None;
        // TEMP-DIAG (intermittent /bin/sh ENOENT): dump the scanned directory
        // when the name we are looking for is "sh".
        let mut diag_left: u32 = 40;
        let iter = self.fs.iter_dir(self.ino, &inode, |child_ino, child_name, _ft| {
            if name == "sh" && diag_left > 0 {
                diag_left -= 1;
                crate::dprintln!(
                    "[ext4-diag] dir ino={} entry ino={} name={:?}",
                    self.ino, child_ino, child_name
                );
            }
            if child_name == name {
                found_ino = Some(child_ino);
                false // stop iterating
            } else {
                true
            }
        });

        if name == "sh" {
            crate::dprintln!(
                "[ext4-diag] lookup {:?} in ino={} -> {:?} (iter={:?})",
                name, self.ino, found_ino, iter.is_ok()
            );
        }
        // A failed scan is not "the name is absent": reporting it as
        // ENOENT is what turned an intermittent read fault into a
        // phantom missing file. Only a completed scan can say ENOENT.
        iter.map_err(|_| EIO)?;
        match found_ino {
            Some(child_ino) => {
                let node = Ext4Node::new(self.fs.clone(), child_ino).map_err(|_| EIO)?;
                Ok(Arc::new(node))
            }
            None => Err(ENOENT),
        }
    }

    
    fn create(&self, name: &str, is_dir: bool, mode: u32, uid: u32, gid: u32) -> Result<Arc<dyn FileNode>, u64> {
        let mut parent = self.inode.lock();
        if !parent.is_dir() { return Err(ENOTDIR); }
        let child_ino = self.fs.alloc_inode(is_dir).map_err(|_| EIO)?;
        let mut child_inode = Inode::default();
        let now = current_time_sec();
        child_inode.atime = now;
        child_inode.mtime = now;
        child_inode.ctime = now;
        child_inode.crtime = now;
        // The caller's request, umasked by the syscall layer; the type bits
        // come from is_dir. Never a hardcoded 0755/0644 that ignores umask.
        let type_bits = if is_dir { EXT4_S_IFDIR } else { EXT4_S_IFREG };
        child_inode.mode = type_bits | mode as u16;
        child_inode.uid = uid as u16;
        child_inode.gid = gid as u16;
        child_inode.links_count = if is_dir { 2 } else { 1 };
        // ponytail: don't mark extents on a classic-mapping filesystem; fsck
        // errors otherwise ("extent format but missing EXTENTS feature").
        if self.fs.superblock.lock().has_extents() {
            child_inode.flags = EXT4_EXTENTS_FL;
            let hdr = ExtentHeader { magic: EXT4_EXT_MAGIC, entries: 0, max: 4, depth: 0, generation: 0 };
            unsafe { core::ptr::write_unaligned(core::ptr::addr_of_mut!(child_inode.block) as *mut ExtentHeader, hdr); }
        }
        self.fs.write_inode(child_ino, &child_inode).map_err(|_| EIO)?;
        if is_dir {
            // New directories start with "." and ".." in block 0 (fsck-clean,
            // and ".." lookups resolve). Written via write_at so extent and
            // classic disks share the path.
            let bs = self.fs.block_size as usize;
            let mut blk = alloc::vec![0u8; bs];
            // ".." stops short of the dir_entry_tail on a checksummed fs.
            let dotdot_len = if self.fs.has_metadata_csum() { bs - 12 } else { bs };
            write_dirent(&mut blk, 0, child_ino, 12, EXT4_FT_DIR, b".");
            write_dirent(&mut blk, 12, self.ino, dotdot_len as u16, EXT4_FT_DIR, b"..");
            self.fs.init_dir_block_tail(child_ino, &child_inode, &mut blk);
            let child_node = Ext4Node::new(self.fs.clone(), child_ino).map_err(|_| EIO)?;
            child_node.write_at(0, &blk).map_err(|_| EIO)?;
            // A subdirectory adds one link to its parent (.. entry).
            parent.links_count += 1;
            parent.mtime = now;
            parent.ctime = now;
            self.fs.write_inode(self.ino, &parent).map_err(|_| EIO)?;
        }
        drop(parent);

        self.add_entry(name, child_ino, if is_dir { EXT4_FT_DIR } else { EXT4_FT_REG_FILE })?;
        Ok(Arc::new(Ext4Node::new(self.fs.clone(), child_ino).map_err(|_| EIO)?))
    }

    

    /// Removes the child from the directory, decrements its link count, and frees it if 0.
    fn unlink(&self, name: &str) -> Result<(), u64> {
        let mut parent = self.inode.lock();
        if !parent.is_dir() { return Err(ENOTDIR); }
        
        let bs = self.fs.block_size as usize;
        let parent_size = parent.size() as usize;
        let mut pos = 0;
        let mut target_block_buf = alloc::vec![0u8; bs];
        
        while pos < parent_size {
            let logical_block = (pos / bs) as u64;
            if let Some(phys_block) = self
                .fs
                .logical_to_physical(&parent, logical_block)
                .map_err(|_| EIO)?
            {
                if self.fs.read_block(phys_block, &mut target_block_buf).is_ok() {
                    let mut block_pos = 0;
                    let mut prev_block_pos = None;
                    while block_pos < bs {
                        let mut entry = unsafe { core::ptr::read_unaligned(target_block_buf[block_pos..].as_ptr() as *const DirEntry) };
                        let rec_len = entry.rec_len as usize;
                        if rec_len == 0 { break; }
                        if rec_len < 8 || rec_len % 4 != 0 || block_pos + rec_len > bs {
                            break;
                        }
                        
                        if entry.inode != 0 {
                            if block_pos + 8 + entry.name_len as usize > bs {
                                break;
                            }
                            let entry_name = core::str::from_utf8(&target_block_buf[block_pos + 8..block_pos + 8 + entry.name_len as usize]).unwrap_or("");
                            if entry_name == name {
                                let child_ino = entry.inode;
                                let child_is_dir = entry.file_type == EXT4_FT_DIR;

                                let mut child_inode = self.fs.read_inode(child_ino).map_err(|_| EIO)?;
                                if child_is_dir {
                                    let mut has_entries = false;
                                    let scan = self.fs.iter_dir(child_ino, &child_inode, |_ino, dname, _ft| {
                                        if dname != "." && dname != ".." {
                                            has_entries = true;
                                            false
                                        } else {
                                            true
                                        }
                                    });
                                    // A failed scan cannot prove emptiness:
                                    // refuse the unlink rather than delete a
                                    // directory that might have children.
                                    scan.map_err(|_| EIO)?;
                                    if has_entries {
                                        return Err(crate::errno::sys::ENOTEMPTY);
                                    }
                                }

                                if let Some(prev_pos) = prev_block_pos {
                                    let mut prev_entry = unsafe { core::ptr::read_unaligned(target_block_buf[prev_pos..].as_ptr() as *const DirEntry) };
                                    prev_entry.rec_len += entry.rec_len;
                                    unsafe { core::ptr::write_unaligned(target_block_buf[prev_pos..].as_mut_ptr() as *mut DirEntry, prev_entry); }
                                } else {
                                    entry.inode = 0;
                                    unsafe { core::ptr::write_unaligned(target_block_buf[block_pos..].as_mut_ptr() as *mut DirEntry, entry); }
                                }
                                // Freeing an entry changes the block, so the
                                // dir_entry_tail CRC has to be redone. The tail
                                // itself is never the entry being removed (it
                                // has inode 0), so its position is unchanged.
                                self.fs.update_dir_block_csum(self.ino, &parent, &mut target_block_buf);
                                let _ = self.fs.write_block(phys_block, &target_block_buf);
                                
                                let now = current_time_sec();
                                parent.mtime = now;
                                parent.ctime = now;
                                if child_is_dir && parent.links_count > 2 {
                                    parent.links_count -= 1;
                                }
                                let _ = self.fs.write_inode(self.ino, &parent);
                                drop(parent);

                                // Update child inode
                                if child_is_dir {
                                    child_inode.links_count = 0;
                                } else if child_inode.links_count > 0 {
                                    child_inode.links_count -= 1;
                                }

                                if child_inode.links_count == 0 {
                                    child_inode.dtime = now;
                                    let _ = self.fs.free_all_inode_blocks(&mut child_inode);
                                    let _ = self.fs.write_inode(child_ino, &child_inode);
                                    let _ = self.fs.free_inode(child_ino, child_inode.is_dir());
                                } else {
                                    child_inode.ctime = now;
                                    let _ = self.fs.write_inode(child_ino, &child_inode);
                                }
                                self.bump_gen();
                                return Ok(());
                            }
                        }
                        prev_block_pos = Some(block_pos);
                        block_pos += entry.rec_len as usize;
                    }
                }
            }
            pos += bs;
        }
        Err(ENOENT)
    }

    fn truncate(&self, size: usize) -> Result<(), u64> {
        use crate::errno::sys::EISDIR;
        // Cache identity before the inode guard (see write_at).
        let cache_id = self.cache_id();
        let mut inode = self.inode.lock();
        if inode.is_dir() {
            return Err(EISDIR);
        }
        // ponytail: inline-data/fast-symlink files only support shrink-to-fit
        // within their 60-byte bodies; larger grows go through write_at.
        let cur = inode.size() as usize;
        if size == cur {
            return Ok(());
        }
        // Entry bump (under lock, before any block is freed or the lock
        // is dropped for grow tail-zeroing below): invalidates snapshots
        // taken before this truncate. The grow path drops the lock
        // mid-operation, so a snapshot taken during that window records
        // this generation; the completion bumps on each exit path are
        // what invalidate those snapshots.
        self.bump_gen();
        let bs = self.fs.block_size as usize;
        if size > cur {
            // Grow: unmapped blocks read back as zeros, but the tail of the
            // last partially-used block may hold stale bytes past old EOF —
            // zero that range so the extension reads as zeros (Linux ftruncate
            // semantics). At most one block, no new allocation.
            let tail_end = core::cmp::min(size, cur.div_ceil(bs).saturating_mul(bs));
            let tail_map = if tail_end > cur {
                let lb = (cur / bs) as u64;
                self.fs
                    .logical_to_physical(&inode, lb)
                    .map_err(|_| EIO)?
                    .map(|p| (p, cur % bs, tail_end % bs))
            } else {
                None
            };
            if let Some((phys, from, to)) = tail_map {
                let to = if to == 0 { bs } else { to };
                drop(inode);
                let mut zbuf = alloc::vec![0u8; bs];
                self.fs.read_block(phys, &mut zbuf).map_err(|_| EIO)?;
                for b in &mut zbuf[from..to] {
                    *b = 0;
                }
                self.fs.write_block(phys, &zbuf).map_err(|_| EIO)?;
                inode = self.inode.lock();
            }
            let now = current_time_sec();
            inode.mtime = now;
            inode.ctime = now;
            inode.size_lo = size as u32;
            inode.size_hi = (size >> 32) as u32;
            self.fs.write_inode(self.ino, &inode).map_err(|_| EIO)?;
            self.bump_gen();
            // The disk tail was just zeroed; zero the same cached range so a
            // later mmap read cannot serve the pre-truncate bytes.
            zero_dso_cache(cache_id, cur, tail_end);
            return Ok(());
        }
        // Shrink: free every mapped block at logical index >= keep_blocks,
        // then drop the mappings so freed blocks can be safely reallocated.
        let keep = size.div_ceil(bs) as u64;
        let cur_blocks = cur.div_ceil(bs) as u64;
        // Snapshot survivors first (logical_to_physical borrows nothing).
        let mut survivors = alloc::vec::Vec::new();
        for lb in 0..keep {
            if let Some(phys) = self.fs.logical_to_physical(&inode, lb).map_err(|_| EIO)? {
                survivors.push((lb, phys));
            }
        }
        for lb in keep..cur_blocks {
            if let Some(phys) = self.fs.logical_to_physical(&inode, lb).map_err(|_| EIO)? {
                let _ = self.fs.free_block(phys);
                inode.blocks_lo = inode.blocks_lo.saturating_sub((bs / 512) as u32);
            }
        }
        if inode.uses_extents() {
            // Collect and free structural (index/leaf) blocks of depth > 0 tree
            let old_root_data: [u8; 60] = unsafe { core::mem::transmute(inode.block) };
            let structural_blocks = extents::collect_structural_blocks(&old_root_data, |blk| {
                let mut buf = alloc::vec![0u8; bs];
                self.fs.read_block(blk, &mut buf).map(|_| buf)
            });
            for s_blk in structural_blocks {
                let _ = self.fs.free_block(s_blk);
                inode.blocks_lo = inode.blocks_lo.saturating_sub((bs / 512) as u32);
            }

            // Rebuild a fresh leaf tree containing only survivors (reuses the
            // tested insert path; depth collapses back to 0 when it fits).
            let hdr = ExtentHeader {
                magic: EXT4_EXT_MAGIC,
                entries: 0,
                max: 4,
                depth: 0,
                generation: 0,
            };
            unsafe {
                core::ptr::write_unaligned(
                    core::ptr::addr_of_mut!(inode.block) as *mut ExtentHeader,
                    hdr,
                );
            }
            let mut root_data: [u8; 60] = unsafe { core::mem::transmute(inode.block) };
            for (lb, phys) in survivors {
                let r = extents::insert_extent(
                    &mut root_data,
                    lb,
                    phys,
                    bs,
                    |blk| {
                        let mut bbuf = alloc::vec![0u8; bs];
                        self.fs.read_block(blk, &mut bbuf).map(|_| bbuf)
                    },
                    |blk, data| self.fs.write_block(blk, data),
                    || self.fs.alloc_block(),
                );
                if r.is_err() {
                    break;
                }
            }
            inode.block = unsafe { core::mem::transmute(root_data) };
        } else {
            // Classic: clear direct pointers and indirect entries >= keep.
            for lb in keep..cur_blocks {
                if lb < 12 {
                    let blk = inode.block[lb as usize];
                    if blk != 0 {
                        let _ = self.fs.free_block(blk as u64);
                        inode.block[lb as usize] = 0;
                        inode.blocks_lo = inode.blocks_lo.saturating_sub((bs / 512) as u32);
                    }
                } else {
                    let rel = (lb - 12) as usize;
                    let p = bs / 4;
                    if rel < p && inode.block[12] != 0 {
                        let ind = inode.block[12];
                        let mut ibuf = alloc::vec![0u8; bs];
                        if self.fs.read_block(ind as u64, &mut ibuf).is_ok() {
                            let blk = u32::from_le_bytes(ibuf[rel * 4..rel * 4 + 4].try_into().unwrap_or([0; 4]));
                            if blk != 0 {
                                let _ = self.fs.free_block(blk as u64);
                                inode.blocks_lo = inode.blocks_lo.saturating_sub((bs / 512) as u32);
                            }
                            ibuf[rel * 4..rel * 4 + 4].copy_from_slice(&0u32.to_le_bytes());
                            let _ = self.fs.write_block(ind as u64, &ibuf);
                        }
                    }
                }
            }
            // Free the indirect block itself when fully emptied.
            if keep <= 12 && inode.block[12] != 0 {
                let ind = inode.block[12];
                let mut ibuf = alloc::vec![0u8; bs];
                let mut used = false;
                if self.fs.read_block(ind as u64, &mut ibuf).is_ok() {
                    for chunk in ibuf.chunks_exact(4) {
                        if u32::from_le_bytes(chunk.try_into().unwrap_or([0; 4])) != 0 {
                            used = true;
                            break;
                        }
                    }
                }
                if !used {
                    let _ = self.fs.free_block(ind as u64);
                    inode.block[12] = 0;
                    inode.blocks_lo = inode.blocks_lo.saturating_sub((bs / 512) as u32);
                }
            }
        }
        let now = current_time_sec();
        inode.mtime = now;
        inode.ctime = now;
        inode.size_lo = size as u32;
        inode.size_hi = (size >> 32) as u32;
        self.fs.write_inode(self.ino, &inode).map_err(|_| EIO)?;
        self.bump_gen();
        // Pages past the new EOF must not survive in the DSO cache: the
        // mmap path serves them without consulting the inode size.
        zero_dso_cache(cache_id, size, cur);
        Ok(())
    }

    fn stat(&self) -> Stat {
        let inode = self.inode.lock();
        let mut st = Stat::default();
        // Per-instance device id: (st_dev, st_ino) is what glibc dedups
        // loaded objects on, so it must be unique across filesystems.
        st.st_dev = self.fs.dev_id;
        st.st_ino = self.ino as u64;
        st.st_mode = inode.mode as u32;
        st.st_nlink = inode.links_count as u64;
        st.st_uid = inode.uid as u32;
        st.st_gid = inode.gid as u32;
        st.st_size = inode.size() as i64;
        st.st_blksize = self.fs.block_size as i64;
        st.st_blocks = inode.blocks() as i64;
        st.st_atime = inode.atime_64();
        st.st_mtime = inode.mtime_64();
        st.st_ctime = inode.ctime_64();
        st
    }

    fn set_times(&self, atime: Option<(i64, u32)>, mtime: Option<(i64, u32)>) -> Result<(), u64> {
        let mut copy = *self.inode.lock();
        if let Some((sec, nsec)) = atime {
            // Our Inode layout has no atime_extra field, so atime keeps
            // second precision (low 32 bits + existing epoch bits).
            copy.atime = sec as u32;
            let _ = nsec;
        }
        if let Some((sec, nsec)) = mtime {
            copy.mtime = sec as u32;
            copy.mtime_extra = ((sec >> 32) as u32 & 3) | ((nsec << 2) & 0xFFFF_FFFC);
        }
        self.fs.write_inode(self.ino, &copy).map_err(|_| EIO)?;
        Ok(())
    }

    fn is_dir(&self) -> bool {
        self.inode.lock().is_dir()
    }

    fn size(&self) -> usize {
        self.inode.lock().size() as usize
    }

    fn list_dir(&self) -> Result<Vec<(alloc::string::String, bool)>, u64> {
        let inode = self.inode.lock();
        if !inode.is_dir() {
            return Err(ENOTDIR);
        }

        let mut entries = Vec::new();
        let result = self.fs.iter_dir(self.ino, &inode, |child_ino, name, file_type| {
            if name == "." || name == ".." {
                return true;
            }
            let is_dir = if file_type == EXT4_FT_UNKNOWN {
                // Fallback for filesystems without the FILETYPE feature.
                if let Ok(child_inode) = self.fs.read_inode(child_ino) {
                    child_inode.is_dir()
                } else {
                    false
                }
            } else {
                file_type == EXT4_FT_DIR
            };
            entries.push((alloc::string::String::from(name), is_dir));
            true
        });
        result.map_err(|_| EIO)?;
        Ok(entries)
    }

    


    fn rename(&self, new_name: &str) -> Result<(), u64> {
        // Renaming in the same directory (Ext4Node represents the parent dir here? No, Ext4Node represents the file!)
        // Wait, VFS rename is usually called on the parent directory `dir.rename(old_name, new_name)` or on the file itself?
        // DragOS vfs.rs doesn't specify. The prompt had `fn rename(&self, new_name: &str)`. 
        // This implies `self` is the file, and we rename it? That requires knowing the parent directory!
        // VFS `rename` is usually `parent.rename(old, new)`. Let's assume VFS does `parent.rename(old, new)`
        Err(crate::errno::sys::ENOSYS)
    }

    fn link(&self, name: &str, target: alloc::sync::Arc<dyn crate::fs::vfs::FileNode>) -> Result<(), u64> {
        let target_ino = target.stat().st_ino as u32;
        if target_ino == 0 { return Err(crate::errno::sys::EINVAL); }
        
        // Increment link count on target
        let mut target_inode = self.fs.read_inode(target_ino).map_err(|_| crate::errno::sys::EIO)?;
        target_inode.links_count += 1;
        self.fs.write_inode(target_ino, &target_inode).map_err(|_| crate::errno::sys::EIO)?;
        
        let file_type = if target.is_dir() { EXT4_FT_DIR } else { EXT4_FT_REG_FILE };
        self.add_entry(name, target_ino, file_type)?;
        Ok(())
    }

    fn symlink(&self, name: &str, target_path: &str) -> Result<alloc::sync::Arc<dyn crate::fs::vfs::FileNode>, u64> {
        let child_ino = self.fs.alloc_inode(false).map_err(|_| EIO)?;
        let mut child_inode = Inode::default();
        child_inode.mode = EXT4_S_IFLNK | 0o777;
        child_inode.links_count = 1;
        child_inode.size_lo = target_path.len() as u32;
        child_inode.flags = EXT4_EXTENTS_FL;

        // Same strict bound as the read path: ext4 stores the target inline
        // only when it is shorter than 60 bytes (EXT4_N_BLOCKS*4 - 1 max);
        // exactly 60 must be a slow symlink or the reader (following Linux)
        // treats i_block as block pointers.
        if target_path.len() < 60 {
            // Fast symlink
            unsafe {
                core::ptr::copy_nonoverlapping(target_path.as_ptr(), core::ptr::addr_of_mut!(child_inode.block) as *mut u8, target_path.len());
            }
            self.fs.write_inode(child_ino, &child_inode).map_err(|_| EIO)?;
        } else {
            // Slow symlink
            let hdr = ExtentHeader { magic: EXT4_EXT_MAGIC, entries: 0, max: 4, depth: 0, generation: 0 };
            unsafe { core::ptr::write_unaligned(core::ptr::addr_of_mut!(child_inode.block) as *mut ExtentHeader, hdr); }
            self.fs.write_inode(child_ino, &child_inode).map_err(|_| EIO)?;
            let child_node = Ext4Node::new(self.fs.clone(), child_ino).map_err(|_| EIO)?;
            child_node.write_at(0, target_path.as_bytes())?;
        }

        self.add_entry(name, child_ino, EXT4_FT_SYMLINK)?;
        Ok(alloc::sync::Arc::new(Ext4Node::new(self.fs.clone(), child_ino).map_err(|_| EIO)?))
    }

    fn chmod(&self, mode: u32) -> Result<(), u64> {
        let mut inode = self.inode.lock();
        inode.mode = (inode.mode & !0o7777) | (mode as u16 & 0o7777);
        inode.ctime = current_time_sec();
        self.fs.write_inode(self.ino, &inode).map_err(|_| crate::errno::sys::EIO)
    }

    fn chown(&self, uid: u32, gid: u32) -> Result<(), u64> {
        let mut inode = self.inode.lock();
        inode.uid = uid as u16;
        inode.gid = gid as u16;
        inode.ctime = current_time_sec();
        self.fs.write_inode(self.ino, &inode).map_err(|_| crate::errno::sys::EIO)
    }

    fn read_link(&self) -> Result<alloc::string::String, u64> {
        // ponytail: readlink on non-symlinks must fail EINVAL — without this
        // it returned file content, breaking fontconfig (it readlinks configs).
        if !self.inode.lock().is_symlink() {
            return Err(crate::errno::sys::EINVAL);
        }
        let size = self.size();
        let mut buf = alloc::vec![0u8; size];
        let n = self.read_at(0, &mut buf).map_err(|_| crate::errno::sys::EIO)?;
        buf.truncate(n);
        alloc::string::String::from_utf8(buf).map_err(|_| crate::errno::sys::EINVAL)
    }

    fn cache_id(&self) -> u64 {
        // Unique across filesystems, and within one filesystem the inode
        // number is unique, so the pair identifies the file.
        (self.fs.fs_id << 32) | self.ino as u64
    }

    /// Downcast hook: the mmap fault path (filemmap::read_vnode_snapshot)
    /// drops the OpenFile lock across `read_at` only for nodes whose
    /// concrete type is Ext4Node -- the only FileNode whose unlocked
    /// read is protected by the mutation-generation recheck above.
    fn as_any(&self) -> &dyn core::any::Any {
        self
    }
}
