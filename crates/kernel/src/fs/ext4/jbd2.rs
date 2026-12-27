// ext4 JBD2 journal crash recovery (mount-time replay).
//
// Ported from Ferrite's `fs/jbd2.rs` recovery path (PASS_SCAN -> PASS_REVOKE
// -> PASS_REPLAY), adapted to DragOS's Ext4Fs/BlockCache block I/O. Only the
// recovery half is ported: DragOS still writes metadata directly through the
// block cache, so our own writes are not journaled — but a filesystem left
// dirty by Linux (or any other JBD2 writer) is now replayed to a consistent
// state instead of being mounted blind. Replay is idempotent: the journal
// superblock is only marked clean (s_start = 0) after the home blocks are
// flushed, and the ext4 RECOVER incompat bit is cleared last, so a crash
// mid-recovery simply replays again on the next mount.
//
// Supported: journal superblock v1/v2, incompat REVOKE | 64BIT, old-style
// (non-checksum) descriptor tags — the format `mkfs.ext4` writes by default.
// Anything else (CSUM_V2/V3 descriptor checksums, external journals) returns
// Err and the caller refuses the mount rather than mounting a dirty fs.

#![allow(unused)]

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use super::Ext4Fs;
use crate::fs::ext2::cache::HomeWrite;

const JBD2_MAGIC: u32 = 0xC03B_3998;
const JBD2_DESCRIPTOR_BLOCK: u32 = 1;
const JBD2_COMMIT_BLOCK: u32 = 2;
const JBD2_SUPERBLOCK_V1: u32 = 3;
const JBD2_SUPERBLOCK_V2: u32 = 4;
const JBD2_REVOKE_BLOCK: u32 = 5;

const JBD2_FLAG_ESCAPE: u16 = 0x01;
const JBD2_FLAG_SAME_UUID: u16 = 0x02;
const JBD2_FLAG_LAST_TAG: u16 = 0x08;

const JBD2_FEATURE_INCOMPAT_REVOKE: u32 = 0x01;
const JBD2_FEATURE_INCOMPAT_64BIT: u32 = 0x02;
const JBD2_SUPPORTED_INCOMPAT: u32 = JBD2_FEATURE_INCOMPAT_REVOKE | JBD2_FEATURE_INCOMPAT_64BIT;

fn be16(b: &[u8], o: usize) -> u16 {
    u16::from_be_bytes([b[o], b[o + 1]])
}
fn be32(b: &[u8], o: usize) -> u32 {
    u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}
fn be64(b: &[u8], o: usize) -> u64 {
    u64::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3], b[o + 4], b[o + 5], b[o + 6], b[o + 7]])
}
fn put_be32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_be_bytes());
}
fn put_be16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_be_bytes());
}
fn put_be64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_be_bytes());
}

/// RFC 1982 / JBD2 wrapping sequence comparison: true if `a` is strictly after `b`.
#[inline]
fn seq_after(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) > 0
}

#[derive(Clone, Copy)]
struct ReplayTag {
    fs_blk: u64,
    jdata_blk: u32,
    escaped: bool,
}

struct ScannedTx {
    seq: u32,
    tags: Vec<ReplayTag>,
}

/// A mapped journal: logical journal blocks -> physical filesystem blocks.
struct JournalMap {
    /// (first logical block, first physical block, length in blocks)
    extents: Vec<(u32, u64, u32)>,
    block_size: usize,
    maxlen: u32,
    first: u32,
    incompat: u32,
}

impl JournalMap {
    fn is_64bit(&self) -> bool {
        (self.incompat & JBD2_FEATURE_INCOMPAT_64BIT) != 0
    }
    fn tag_base_size(&self) -> usize {
        if self.is_64bit() { 12 } else { 8 }
    }
    fn next_jblk(&self, cur: u32) -> u32 {
        let n = cur + 1;
        if n >= self.maxlen { self.first } else { n }
    }
    fn map_jblk(&self, jblk: u32) -> Result<u64, ()> {
        for &(logical, phys, len) in &self.extents {
            if jblk >= logical && jblk < logical.saturating_add(len) {
                return Ok(phys + (jblk - logical) as u64);
            }
        }
        Err(())
    }
    fn read_jblk(&self, fs: &Ext4Fs, jblk: u32, dst: &mut [u8]) -> Result<(), ()> {
        let p = self.map_jblk(jblk)?;
        fs.read_block(p, dst)
    }
    fn write_jblk(&self, fs: &Ext4Fs, jblk: u32, src: &[u8]) -> Result<(), ()> {
        let p = self.map_jblk(jblk)?;
        fs.write_block(p, src)
    }

    /// Parse descriptor block tags (non-CSUM_V3 format).
    fn parse_descriptor_tags(&self, blk: &[u8]) -> Vec<(u64, bool)> {
        let mut out = Vec::new();
        let mut off = 12usize;
        let base_sz = self.tag_base_size();
        while off + base_sz <= self.block_size {
            if blk[off..off + base_sz].iter().all(|&b| b == 0) {
                break; // zero padding after the final tag
            }
            let blk_lo = be32(blk, off) as u64;
            let flags = be16(blk, off + 6);
            let blk_hi = if self.is_64bit() { be32(blk, off + 8) as u64 } else { 0 };
            let fs_blk = (blk_hi << 32) | blk_lo;
            out.push((fs_blk, (flags & JBD2_FLAG_ESCAPE) != 0));
            off += base_sz;
            if (flags & JBD2_FLAG_SAME_UUID) == 0 {
                off += 16;
            }
            if (flags & JBD2_FLAG_LAST_TAG) != 0 {
                break;
            }
        }
        out
    }
}

/// A live JBD2 journal opened at mount: recovery replay has already run
/// (if the journal was dirty), and `commit_tx`/`checkpoint` drive the
/// write path from `Ext4Fs::sync_all` (data=journal semantics: every
/// dirty block is committed to the ring before its home location is
/// written by checkpoint).
pub struct Journal {
    map: JournalMap,
    sb_raw: alloc::vec::Vec<u8>,
    sequence: u32,
    head: u32,
    start: u32,
    uuid: [u8; 16],
    uncheckpointed: u32,
    /// Home images of committed transactions, keyed by home block, with the
    /// generation of the cache copy each was drained from. A late commit of
    /// an older drain never replaces a newer pending image, and `checkpoint`
    /// consults the cache's durable generation before writing one home.
    uncheckpointed_home: BTreeMap<u64, (u64, alloc::vec::Vec<u8>)>,
}

/// Open `fs`'s journal, replaying committed transactions if dirty.
/// Returns `(journal, (transactions, blocks) replayed)`; journal is
/// `None` only when the fs has no on-device journal inode (external
/// journals unsupported — writes fall back to plain cache flush).
/// `Err(())` means recovery could not be completed safely (unsupported
/// journal format, corrupt journal superblock, I/O failure); the caller
/// must refuse the mount in that case.
pub fn open(fs: &Ext4Fs) -> Result<(Option<Journal>, (u32, u32)), ()> {
    let journal_inum = fs.superblock.lock().journal_inum;
    if journal_inum == 0 {
        return Ok((None, (0, 0))); // no on-device journal (external journals unsupported)
    }
    let inode = fs.read_inode(journal_inum)?;
    if inode.mode == 0 {
        return Err(());
    }
    let bs = fs.block_size as usize;
    let nblocks = inode.size().div_ceil(fs.block_size as u64) as u32;

    // Build the logical->physical extent map of the journal inode.
    let mut extents: Vec<(u32, u64, u32)> = Vec::new();
    {
        let mut logical = 0u32;
        while logical < nblocks {
            let phys = fs.logical_to_physical(&inode, logical as u64)?.ok_or(())?;
            let mut len = 1u32;
            while logical + len < nblocks {
                match fs.logical_to_physical(&inode, (logical + len) as u64) {
                    Ok(Some(p)) if p == phys + len as u64 => len += 1,
                    _ => break,
                }
            }
            extents.push((logical, phys, len));
            logical += len;
        }
    }

    // Parse the journal superblock (logical block 0).
    let mut sb_raw = alloc::vec![0u8; bs];
    {
        let mut jm0 = JournalMap { extents: extents.clone(), block_size: bs, maxlen: 0, first: 0, incompat: 0 };
        jm0.read_jblk(fs, 0, &mut sb_raw)?;
    }
    let btype = be32(&sb_raw, 4);
    if be32(&sb_raw, 0) != JBD2_MAGIC || (btype != JBD2_SUPERBLOCK_V1 && btype != JBD2_SUPERBLOCK_V2) {
        return Err(());
    }
    let j_bs = be32(&sb_raw, 12) as usize;
    let maxlen = be32(&sb_raw, 16);
    let first = be32(&sb_raw, 20);
    let sequence = be32(&sb_raw, 24).max(1);
    let start = be32(&sb_raw, 28);
    let incompat = if btype == JBD2_SUPERBLOCK_V2 { be32(&sb_raw, 40) } else { 0 };
    if j_bs != bs || first == 0 || maxlen <= first + 4 || maxlen > nblocks {
        return Err(());
    }
    if (incompat & !JBD2_SUPPORTED_INCOMPAT) != 0 {
        return Err(());
    }
    let mut uuid = [0u8; 16];
    uuid.copy_from_slice(&sb_raw[48..64]);
    if start == 0 {
        // Journal clean — nothing committed to replay.
        let jm = JournalMap { extents, block_size: bs, maxlen, first, incompat };
        return Ok((
            Some(Journal {
                map: jm,
                sb_raw,
                sequence,
                head: first,
                start: 0,
                uuid,
                uncheckpointed: 0,
                uncheckpointed_home: BTreeMap::new(),
            }),
            (0, 0),
        ));
    }
    if start < first || start >= maxlen {
        return Err(());
    }

    let jm = JournalMap { extents, block_size: bs, maxlen, first, incompat };
    let (txs, blks, next_seq) = replay(fs, &jm, sequence, start)?;

    // Home blocks are durable (replay() synced); now mark the journal clean:
    // s_start = 0, s_sequence = next transaction to write.
    put_be32(&mut sb_raw, 24, next_seq);
    put_be32(&mut sb_raw, 28, 0);
    jm.write_jblk(fs, 0, &sb_raw)?;
    fs.cache.sync()?;
    Ok((
        Some(Journal {
            map: jm,
            sb_raw,
            sequence: next_seq,
            head: first,
            start: 0,
            uuid,
            uncheckpointed: 0,
            uncheckpointed_home: BTreeMap::new(),
        }),
        (txs, blks),
    ))
}

/// Standard 3-pass JBD2 recovery: PASS_SCAN -> PASS_REVOKE -> PASS_REPLAY.
/// Returns (committed transactions, replayed blocks, next sequence number).
fn replay(fs: &Ext4Fs, jm: &JournalMap, sequence: u32, start: u32) -> Result<(u32, u32, u32), ()> {
    let mut blk = alloc::vec![0u8; jm.block_size];
    let mut cur = start;
    let mut seq = sequence;
    let mut visited = 0u32;
    let max_scan = jm.maxlen - jm.first;

    // Pass 1: PASS_SCAN — find all complete committed transactions.
    let mut committed: Vec<ScannedTx> = Vec::new();
    let mut pending_tags: Vec<ReplayTag> = Vec::new();
    let mut revoke_blocks: Vec<(u32, u32)> = Vec::new(); // (jblk, tx_seq)

    while visited < max_scan {
        jm.read_jblk(fs, cur, &mut blk)?;
        if be32(&blk, 0) != JBD2_MAGIC {
            break;
        }
        let btype = be32(&blk, 4);
        let bseq = be32(&blk, 8);
        if bseq != seq {
            break;
        }
        match btype {
            JBD2_DESCRIPTOR_BLOCK => {
                let tags = jm.parse_descriptor_tags(&blk);
                cur = jm.next_jblk(cur);
                visited += 1;
                if visited + tags.len() as u32 > max_scan {
                    break;
                }
                for (fs_blk, escaped) in tags {
                    pending_tags.push(ReplayTag { fs_blk, jdata_blk: cur, escaped });
                    cur = jm.next_jblk(cur);
                    visited += 1;
                }
            }
            JBD2_REVOKE_BLOCK => {
                revoke_blocks.push((cur, seq));
                cur = jm.next_jblk(cur);
                visited += 1;
            }
            JBD2_COMMIT_BLOCK => {
                let tags = core::mem::take(&mut pending_tags);
                committed.push(ScannedTx { seq, tags });
                seq = seq.wrapping_add(1);
                if seq == 0 {
                    seq = 1;
                }
                cur = jm.next_jblk(cur);
                visited += 1;
            }
            _ => break,
        }
    }

    // Pass 2: PASS_REVOKE — fs_blk -> highest committed revoke sequence.
    let max_commit_seq = committed.last().map(|t| t.seq);
    let mut revoked: BTreeMap<u64, u32> = BTreeMap::new();
    if let Some(max_seq) = max_commit_seq {
        let entry_sz = if jm.is_64bit() { 8 } else { 4 };
        for (r_jblk, r_seq) in revoke_blocks {
            if seq_after(r_seq, max_seq) {
                continue; // revoke from an uncommitted transaction: ignore
            }
            jm.read_jblk(fs, r_jblk, &mut blk)?;
            let count = (be32(&blk, 12) as usize).min(jm.block_size);
            let mut off = 16usize;
            while off + entry_sz <= count {
                let fs_blk = if entry_sz == 8 { be64(&blk, off) } else { be32(&blk, off) as u64 };
                let entry = revoked.entry(fs_blk).or_insert(r_seq);
                if seq_after(r_seq, *entry) {
                    *entry = r_seq;
                }
                off += entry_sz;
            }
        }
    }

    // Pass 3: PASS_REPLAY — apply non-revoked blocks from committed transactions.
    let mut replayed_blks = 0u32;
    for tx in &committed {
        for tag in &tx.tags {
            if let Some(&r_seq) = revoked.get(&tag.fs_blk) {
                if !seq_after(tx.seq, r_seq) {
                    continue;
                }
            }
            jm.read_jblk(fs, tag.jdata_blk, &mut blk)?;
            if tag.escaped {
                put_be32(&mut blk, 0, JBD2_MAGIC);
            }
            fs.write_block(tag.fs_blk, &blk)?;
            replayed_blks += 1;
        }
    }

    // Make the replayed home blocks durable before the caller clears the
    // journal superblock.
    fs.cache.sync()?;
    Ok((committed.len() as u32, replayed_blks, seq))
}

// ── Write path: commit + checkpoint (adapted from Ferrite's jbd2.rs) ────────

impl Journal {
    fn write_sb(&mut self, fs: &Ext4Fs) -> Result<(), ()> {
        put_be32(&mut self.sb_raw, 24, self.sequence);
        put_be32(&mut self.sb_raw, 28, self.start);
        let p = self.map.map_jblk(0)?;
        fs.cache.write_direct(p as u32, &self.sb_raw)
    }

    fn supports_revoke(&self) -> bool {
        self.map.incompat & JBD2_FEATURE_INCOMPAT_REVOKE != 0
    }

    /// Atomically journal a batch of dirty blocks (+ optional revoke
    /// entries). Home locations are NOT written here (checkpoint does
    /// that); once the commit block is flushed, the transaction is
    /// crash-recoverable. Returns true if a checkpoint ran at the end.
    pub fn commit_tx(
        &mut self,
        fs: &Ext4Fs,
        dirty: &BTreeMap<u64, (u64, Vec<u8>)>,
        revokes: &[u64],
    ) -> Result<bool, ()> {
        if dirty.is_empty() && revokes.is_empty() {
            return Ok(false);
        }
        let entries: Vec<(u64, &(u64, Vec<u8>))> =
            dirty.iter().map(|(&k, v)| (k, v)).collect();
        self.commit_entries(fs, &entries, revokes)
    }

    /// Commit a block set that may exceed one ring transaction: split it
    /// into chunks that fit the ring (commit_tx refuses a transaction at or
    /// past half the ring and auto-checkpoints at a quarter), commit each
    /// chunk, then checkpoint everything committed. This is the per-file
    /// fsync path's entry point — a large file's durability set can span
    /// more blocks than one transaction holds. The caller keeps ownership
    /// of `dirty` (chunks borrow it), so a mid-way failure leaves the full
    /// set available for its own dirt-restore retry.
    pub fn commit_subset(
        &mut self,
        fs: &Ext4Fs,
        dirty: &BTreeMap<u64, (u64, Vec<u8>)>,
    ) -> Result<(), ()> {
        if dirty.is_empty() {
            return Ok(());
        }
        let ring_cap = (self.map.maxlen - self.map.first) as usize;
        if ring_cap == 0 {
            return Err(());
        }
        // ring_cap/4 blocks per commit keeps `needed = descs + blocks + 1`
        // well under the ring_cap/2 refusal threshold; commit_entries
        // checkpoints on its own once a quarter ring is uncheckpointed.
        let chunk = (ring_cap / 4).max(1);
        let all: Vec<(u64, &(u64, Vec<u8>))> =
            dirty.iter().map(|(&k, v)| (k, v)).collect();
        for part in all.chunks(chunk) {
            self.commit_entries(fs, part, &[])?;
        }
        self.checkpoint(fs)?;
        Ok(())
    }

    /// The transaction body of [`commit_tx`]/[`commit_subset`]: one
    /// descriptor+payload+commit sequence for `entries`. See commit_tx for
    /// the durability contract.
    fn commit_entries(
        &mut self,
        fs: &Ext4Fs,
        entries: &[(u64, &(u64, Vec<u8>))],
        revokes: &[u64],
    ) -> Result<bool, ()> {
        if entries.is_empty() && revokes.is_empty() {
            return Ok(false);
        }
        let bs = self.map.block_size;
        if bs < 512 {
            return Err(());
        }
        let base_sz = self.map.tag_base_size();
        let ring_cap = self.map.maxlen - self.map.first;
        if bs < 12 + base_sz + 16 || ring_cap == 0 {
            return Err(());
        }
        let max_tags_per_desc = 1 + (bs - 12 - base_sz - 16) / base_sz;
        let num_blks = entries.len();
        let num_descs = if num_blks > 0 { num_blks.div_ceil(max_tags_per_desc) } else { 0 };
        let revoke_entry_sz = if self.map.is_64bit() { 8 } else { 4 };
        let max_revokes_per_blk = (bs - 16) / revoke_entry_sz;
        let emit_revokes = !revokes.is_empty() && self.supports_revoke();
        let num_revoke_blks = if emit_revokes {
            revokes.len().div_ceil(max_revokes_per_blk)
        } else {
            0
        };
        let needed = (num_descs + num_blks + num_revoke_blks + 1) as u32;
        if needed >= ring_cap / 2 {
            return Err(());
        }
        if self.uncheckpointed + needed >= ring_cap / 4 {
            self.checkpoint(fs)?;
        }
        // Transition clean -> active (`s_start = head`). The activation
        // superblock must be durable before the first ring block is
        // overwritten, and the in-memory state must not get ahead of it: if
        // the write fails and `start` stays non-zero in memory, every later
        // commit skips the activation write while the on-disk journal still
        // says clean -- the ring could then be reused under a clean journal
        // and a crash would lose committed transactions silently.
        if self.start == 0 {
            self.start = self.head;
            if self.write_sb(fs).is_err() || fs.cache.flush_direct().is_err() {
                self.start = 0;
                return Err(());
            }
        }
        let seq = self.sequence;
        let mut cursor = self.head;
        let mut desc_buf = alloc::vec![0u8; bs];
        // 1. Descriptor block(s) + payload copies into the ring.
        for chunk in entries.chunks(max_tags_per_desc) {
            desc_buf.fill(0);
            put_be32(&mut desc_buf, 0, JBD2_MAGIC);
            put_be32(&mut desc_buf, 4, JBD2_DESCRIPTOR_BLOCK);
            put_be32(&mut desc_buf, 8, seq);
            let mut off = 12usize;
            for (idx, &(fs_blk, data)) in chunk.iter().enumerate() {
                if data.1.len() != bs {
                    return Err(());
                }
                let mut flags = 0u16;
                if data.1.len() >= 4 && be32(&data.1, 0) == JBD2_MAGIC {
                    flags |= JBD2_FLAG_ESCAPE;
                }
                if idx > 0 {
                    flags |= JBD2_FLAG_SAME_UUID;
                }
                if idx + 1 == chunk.len() {
                    flags |= JBD2_FLAG_LAST_TAG;
                }
                put_be32(&mut desc_buf, off, (fs_blk & 0xffff_ffff) as u32);
                put_be16(&mut desc_buf, off + 4, 0); // checksum (none)
                put_be16(&mut desc_buf, off + 6, flags);
                if self.map.is_64bit() {
                    put_be32(&mut desc_buf, off + 8, (fs_blk >> 32) as u32);
                }
                off += base_sz;
                if idx == 0 {
                    desc_buf[off..off + 16].copy_from_slice(&self.uuid);
                    off += 16;
                }
            }
            let dp = self.map.map_jblk(cursor)?;
            fs.cache.write_direct(dp as u32, &desc_buf)?;
            cursor = self.map.next_jblk(cursor);
            for &(_, data) in chunk {
                let p = self.map.map_jblk(cursor)?;
                if data.1.len() >= 4 && be32(&data.1, 0) == JBD2_MAGIC {
                    let mut copy = data.1.clone();
                    copy[0..4].fill(0);
                    fs.cache.write_direct(p as u32, &copy)?;
                } else {
                    fs.cache.write_direct(p as u32, &data.1)?;
                }
                cursor = self.map.next_jblk(cursor);
            }
        }
        // 1b. Revoke block(s) for freed previously-journaled blocks.
        if emit_revokes {
            for rchunk in revokes.chunks(max_revokes_per_blk) {
                desc_buf.fill(0);
                put_be32(&mut desc_buf, 0, JBD2_MAGIC);
                put_be32(&mut desc_buf, 4, JBD2_REVOKE_BLOCK);
                put_be32(&mut desc_buf, 8, seq);
                put_be32(&mut desc_buf, 12, (16 + rchunk.len() * revoke_entry_sz) as u32);
                let mut off = 16usize;
                for &fs_blk in rchunk {
                    if revoke_entry_sz == 8 {
                        put_be64(&mut desc_buf, off, fs_blk);
                    } else {
                        put_be32(&mut desc_buf, off, fs_blk as u32);
                    }
                    off += revoke_entry_sz;
                }
                let rp = self.map.map_jblk(cursor)?;
                fs.cache.write_direct(rp as u32, &desc_buf)?;
                cursor = self.map.next_jblk(cursor);
            }
        }
        // 2. Barrier, then commit block (durability point — the block
        // layer completes writes synchronously; see flush_direct).
        fs.cache.flush_direct()?;
        desc_buf.fill(0);
        put_be32(&mut desc_buf, 0, JBD2_MAGIC);
        put_be32(&mut desc_buf, 4, JBD2_COMMIT_BLOCK);
        put_be32(&mut desc_buf, 8, seq);
        let cp = self.map.map_jblk(cursor)?;
        fs.cache.write_direct(cp as u32, &desc_buf)?;
        cursor = self.map.next_jblk(cursor);
        fs.cache.flush_direct()?;

        self.sequence = seq.wrapping_add(1);
        if self.sequence == 0 {
            self.sequence = 1;
        }
        self.head = cursor;
        self.uncheckpointed += needed;
        for &(fs_blk, data) in entries {
            // A late commit of an older drain must not overwrite a newer
            // pending image for the same home block.
            match self.uncheckpointed_home.get(&fs_blk) {
                Some((existing, _)) if *existing >= data.0 => {}
                _ => {
                    self.uncheckpointed_home.insert(fs_blk, (data.0, data.1.clone()));
                }
            }
        }
        if emit_revokes {
            for &fs_blk in revokes {
                self.uncheckpointed_home.remove(&fs_blk);
            }
        }
        if self.uncheckpointed_home.len() >= 512 {
            self.checkpoint(fs)?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Write all checkpoint-pending blocks to their home locations and
    /// mark the journal clean (`s_start = 0`).
    ///
    /// Failure discipline: a home write that fails stays pending (the
    /// transaction is still uncheckpointed) and the journal is not marked
    /// clean. The journal superblock that publishes the clean state is
    /// written before the in-memory state is cleared, and the clear is
    /// rolled back if that write fails -- otherwise memory would say clean
    /// while the disk still points into the ring, and the next commit would
    /// skip the activation write and overwrite unreplayed transactions.
    /// Home writes are idempotent, so a retry after a partial run is safe.
    ///
    /// Ordering with `BlockCache` writeback: each home image carries the
    /// generation of the cache copy it was drained from, and
    /// `BlockCache::checkpoint_write` takes the writeback mutex before
    /// deciding. A cache copy newer than the image keeps it pending
    /// (`HeldByCache`) and the journal active; an image already superseded
    /// on the device is dropped (`AlreadyNewer`). Lock order:
    /// `fs.journal` (held by the caller) -> `BlockCache` writeback ->
    /// `BlockCache` inner -> limbo.
    pub fn checkpoint(&mut self, fs: &Ext4Fs) -> Result<(), ()> {
        // Home writes first, entry by entry: an entry is removed only once
        // its image is on the device or provably superseded, so a failure
        // leaves the rest pending.
        let mut held_by_cache = false;
        while let Some((blk, (generation, data))) = self.uncheckpointed_home.pop_first() {
            match fs.cache.checkpoint_write(blk as u32, generation, &data) {
                Ok(HomeWrite::Written) | Ok(HomeWrite::AlreadyNewer) => {}
                Ok(HomeWrite::HeldByCache) => {
                    self.uncheckpointed_home.insert(blk, (generation, data));
                    held_by_cache = true;
                }
                Err(()) => {
                    self.uncheckpointed_home.insert(blk, (generation, data));
                    return Err(());
                }
            }
        }
        if held_by_cache {
            // A newer cached version of a pending home block is not durable
            // yet: keep the journal active so a retry resolves it.
            return Ok(());
        }
        if self.start == 0 {
            self.uncheckpointed = 0;
            return Ok(());
        }
        // All home blocks are on the device; make the clean superblock
        // durable before forgetting the ring position in memory.
        fs.cache.flush_direct()?;
        let (old_start, old_head, old_uncheckpointed) =
            (self.start, self.head, self.uncheckpointed);
        self.start = 0;
        self.head = self.map.first;
        self.uncheckpointed = 0;
        if self.write_sb(fs).is_err() {
            self.start = old_start;
            self.head = old_head;
            self.uncheckpointed = old_uncheckpointed;
            return Err(());
        }
        fs.cache.flush_direct()?;
        Ok(())
    }
}
