//! VFAT (FAT12/16/32) filesystem for DragOS, read-write.
//!
//! Backs `mount -t vfat /dev/part /mnt` (and the ESP at `/efi`). The
//! implementation follows Linux's vfat driver for the part of its semantics
//! the DragOS VFS surface can express:
//!
//! - 8.3 short names, the NT lowercase case flags (`lcase` bits 3/4) and
//!   VFAT long names. Long names are checksum- and sequence-validated on
//!   read and emitted in the standard `n|0x40, n-1, ..., 1, short` order on
//!   write; lookup matches both the long and the short name, like
//!   `fat_search_long`.
//! - FAT12/16/32 cluster chains, the fixed FAT12/16 root area vs the FAT32
//!   root chain, coherent FAT copies (every entry write goes to all copies),
//!   the FAT32 FSInfo free-cluster/next-free hints, and the boot-sector
//!   dirty state byte (`fat_set_state`).
//! - file create/write/truncate/extend, directory create/remove, rename
//!   within and across directories (including the `..` rewrite of a moved
//!   directory), unlink with chain free, and the Linux errno table.
//!
//! ## Concurrency rule
//!
//! VFAT holds **no lock across I/O** - it has no lock at all, matching the
//! implementation this replaces. Every operation reads and writes through
//! the `SectorReader` (`BLK_DEV` serializes device I/O down at the driver
//! level). Concurrent writers to one mount are therefore not serialized;
//! that is a pre-existing limitation, unchanged here.
//!
//! ## Time policy
//!
//! FAT timestamps carry no timezone. This driver treats them as **UTC**
//! (both directions), so a timestamp written here reads back identically on
//! any mount of the image; Linux's `tz=`/local-time default is deliberately
//! not imitated because the kernel has no per-mount timezone option.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use crate::sync::spinlock::SpinLock;
use crate::syscalls::Stat;
use crate::errno::sys::{EACCES, EBUSY, EEXIST, EINVAL, EIO, EISDIR, ENOENT, ENOTDIR, ENOTEMPTY, EPERM, EROFS};
use crate::fs::mount::{Filesystem, MountSource};
use crate::fs::reader::SectorReader;
use crate::fs::vfs::FileNode;

// ── Errno values missing from `syscalls::mod`'s table ──────────────────────
//
// Same shape as `vfs::ENXIO`: derive from Linux's errno numbers instead of
// duplicating a literal at each use. `syscalls/mod.rs` is not ours to edit.

/// `ENOSPC` (28): no free cluster / no free directory slot.
const ENOSPC: u64 = (-28i64) as u64;
/// `EFBIG` (27): beyond FAT's 4 GiB - 1 file size limit.
const EFBIG: u64 = (-27i64) as u64;
/// `ENAMETOOLONG` (36): a name longer than VFAT's 255 UTF-16 units.
const ENAMETOOLONG: u64 = (-36i64) as u64;
/// `ESTALE` (116): the node no longer names the live directory entry of the
/// live mount instance. Linux returns the same for a file handle the
/// filesystem cannot resolve any more.
const ESTALE: u64 = (-116i64) as u64;

// ── Directory-entry attribute bits (Linux <linux/msdos_fs.h>) ─────────────

const ATTR_RO: u8 = 0x01;
const ATTR_VOLUME: u8 = 0x08;
const ATTR_DIR: u8 = 0x10;
const ATTR_ARCHIVE: u8 = 0x20;
const ATTR_LFN: u8 = 0x0F;

/// NT reserved byte case flags (`lcase` in Linux's `struct msdos_dir_entry`).
const CASE_LOWER_BASE: u8 = 0x08;
const CASE_LOWER_EXT: u8 = 0x10;

const DELETED_FLAG: u8 = 0xE5;
const DIR_ENTRY_SIZE: usize = 32;
/// VFAT long-name limit (255 UTF-16 units, 20 slots).
const MAX_NAME_UNITS: usize = 255;

const S_IFDIR: u32 = 0o040000;
const S_IFREG: u32 = 0o100000;

// FAT32 FSInfo signatures.
const FSINFO_LEAD_SIG: u32 = 0x4161_5252;
const FSINFO_STRUC_SIG: u32 = 0x6141_7272;
const FSINFO_TRAIL_SIG: u32 = 0xAA55_0000;

// Boot-sector dirty-state byte offsets (Linux `fat16.state` / `fat32.state`).
const FAT16_STATE_OFF: usize = 37;
const FAT32_STATE_OFF: usize = 65;
const FAT_STATE_DIRTY: u8 = 0x01;

// ── FAT date/time (UTC policy, see the module docs) ────────────────────────
//
// date: bits 15-9 year-1980, 8-5 month, 4-0 day
// time: bits 15-11 hour, 10-5 minute, 4-0 second/2

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Unix seconds -> FAT `(date, time)` (UTC, clamped to
/// 1980-01-01 .. 2107-12-31 like `fat_time_unix2fat`).
fn unix_to_fat(secs: i64) -> (u16, u16) {
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let (y, m, d) = civil_from_days(days);
    let (y, m, d) = if y < 1980 {
        (1980, 1, 1)
    } else if y > 2107 {
        (2107, 12, 31)
    } else {
        (y, m, d)
    };
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    let date = (((y - 1980) as u16) << 9) | ((m as u16) << 5) | (d as u16);
    let time = ((hour as u16) << 11) | ((min as u16) << 5) | ((sec / 2) as u16);
    (date, time)
}

/// FAT `(date, time)` -> Unix seconds (UTC).
fn fat_to_unix(date: u16, time: u16) -> i64 {
    let y = 1980 + (date >> 9) as i64;
    let m = ((date >> 5) & 0xF) as i64;
    let d = (date & 0x1F) as i64;
    let m = if m == 0 { 1 } else { m };
    let d = if d == 0 { 1 } else { d };
    let days = days_from_civil(y, m, d);
    let secs = ((time & 0x1F) as i64) * 2
        + (((time >> 5) & 0x3F) as i64) * 60
        + ((time >> 11) as i64) * 3600;
    days * 86400 + secs
}

/// Wall clock now, as a FAT `(date, time)` pair.
fn fat_now() -> (u16, u16) {
    let nanos = crate::time::realtime_nanos();
    let secs = if nanos > 0 {
        nanos / 1_000_000_000
    } else {
        1725838000 // same boot-time fallback ext4 uses
    };
    unix_to_fat(secs)
}

// ── Name helpers ───────────────────────────────────────────────────────────

/// Uppercase one character into its on-disk short-name form.
/// The second value is true when the character could not be represented
/// verbatim, which forces a long name next to the short alias.
fn short_char(c: char) -> (u8, bool) {
    let u = c.to_ascii_uppercase();
    if u.is_ascii_alphanumeric() {
        (u as u8, false)
    } else if "$%'-_@~`!(){}^#&".contains(u) {
        (u as u8, false)
    } else {
        (b'_', true)
    }
}

/// Split a leaf name into (base, extension) the way FAT's 8.3 form does:
/// at the last dot, unless the name is all leading dots.
fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(p) if p > 0 => (&name[..p], &name[p + 1..]),
        Some(_) => (name.trim_start_matches('.'), ""),
        None => (name, ""),
    }
}

/// The 8.3 rendering of a name plus whether a long name must accompany it.
struct ShortName {
    raw: [u8; 11],
    nt: u8,
    needs_lfn: bool,
}

fn build_short_name(name: &str) -> ShortName {
    let (base_s, ext_s) = split_ext(name);
    let mut raw = [b' '; 11];
    let mut lossy = false;

    let mut base_len = 0usize;
    let mut base_lower = true;
    let mut base_upper = true;
    for c in base_s.chars() {
        if base_len >= 8 {
            lossy = true;
            break;
        }
        let (b, l) = short_char(c);
        lossy |= l;
        if c.is_ascii_alphabetic() {
            if c.is_ascii_lowercase() {
                base_upper = false;
            } else {
                base_lower = false;
            }
        }
        raw[base_len] = b;
        base_len += 1;
    }
    if base_len == 0 {
        return ShortName {
            raw,
            nt: 0,
            needs_lfn: true,
        };
    }
    if base_len > 0 && !base_lower && !base_upper {
        // Mixed case cannot be represented by the short name alone.
        lossy = true;
    }

    let mut ext_len = 0usize;
    let mut ext_lower = true;
    let mut ext_upper = true;
    for c in ext_s.chars() {
        if ext_len >= 3 {
            lossy = true;
            break;
        }
        let (b, l) = short_char(c);
        lossy |= l;
        if c.is_ascii_alphabetic() {
            if c.is_ascii_lowercase() {
                ext_upper = false;
            } else {
                ext_lower = false;
            }
        }
        raw[8 + ext_len] = b;
        ext_len += 1;
    }
    if ext_len > 0 && !ext_lower && !ext_upper {
        lossy = true;
    }

    let mut nt = 0u8;
    if base_len > 0 && base_lower && !base_upper {
        nt |= CASE_LOWER_BASE;
    }
    if ext_len > 0 && ext_lower && !ext_upper {
        nt |= CASE_LOWER_EXT;
    }
    ShortName {
        raw,
        nt,
        needs_lfn: lossy,
    }
}

/// The short name as a string, honoring the NT lowercase flags
/// (`fat_parse_short`'s `CASE_LOWER_BASE`/`CASE_LOWER_EXT`).
fn short_entry_name(e: &[u8]) -> String {
    let nt = e[12];
    let mut s = String::new();
    for i in 0..8 {
        let mut b = e[i];
        if b == b' ' {
            break;
        }
        if i == 0 && b == 0x05 {
            b = 0xE5;
        }
        if nt & CASE_LOWER_BASE != 0 {
            b = b.to_ascii_lowercase();
        }
        s.push(b as char);
    }
    let mut ext = String::new();
    for i in 8..11 {
        let mut b = e[i];
        if b == b' ' {
            break;
        }
        if nt & CASE_LOWER_EXT != 0 {
            b = b.to_ascii_lowercase();
        }
        ext.push(b as char);
    }
    if !ext.is_empty() {
        s.push('.');
        s.push_str(&ext);
    }
    s
}

fn lfn_checksum(short: &[u8; 11]) -> u8 {
    let mut sum: u8 = 0;
    for &b in short.iter() {
        sum = if sum & 1 != 0 {
            (sum >> 1) + 0x80
        } else {
            sum >> 1
        };
        sum = sum.wrapping_add(b);
    }
    sum
}

fn decode_lfn_slot(e: &[u8]) -> [u16; 13] {
    let mut chars = [0u16; 13];
    for i in 0..5 {
        chars[i] = u16::from_le_bytes([e[1 + i * 2], e[2 + i * 2]]);
    }
    for i in 0..6 {
        chars[5 + i] = u16::from_le_bytes([e[14 + i * 2], e[15 + i * 2]]);
    }
    for i in 0..2 {
        chars[11 + i] = u16::from_le_bytes([e[28 + i * 2], e[29 + i * 2]]);
    }
    chars
}

/// Build the LFN slot run for `name`, in on-disk order
/// (`n|0x40, n-1, ..., 1`), checksummed against the short name.
fn build_lfn_entries(name: &str, short: &[u8; 11]) -> Result<Vec<[u8; 32]>, u64> {
    let mut units: Vec<u16> = Vec::new();
    for c in name.chars() {
        let mut tmp = [0u16; 2];
        units.extend_from_slice(c.encode_utf16(&mut tmp));
    }
    if units.len() > MAX_NAME_UNITS {
        return Err(ENAMETOOLONG);
    }
    let slots = (units.len() + 12) / 13;
    let cksum = lfn_checksum(short);
    let mut out = Vec::with_capacity(slots);
    for seq in (1..=slots).rev() {
        let mut e = [0u8; 32];
        e[0] = seq as u8 | if seq == slots { 0x40 } else { 0 };
        e[11] = ATTR_LFN;
        e[13] = cksum;
        let base = (seq - 1) * 13;
        for k in 0..13 {
            let u = if base + k < units.len() {
                units[base + k]
            } else if base + k == units.len() {
                0u16
            } else {
                0xFFFFu16
            };
            let pos = if k < 5 {
                1 + k * 2
            } else if k < 11 {
                14 + (k - 5) * 2
            } else {
                28 + (k - 11) * 2
            };
            e[pos] = (u & 0xFF) as u8;
            e[pos + 1] = (u >> 8) as u8;
        }
        out.push(e);
    }
    Ok(out)
}

/// Reject names VFAT cannot store (`vfat_valid_longname` + our own limits).
fn validate_name(name: &str) -> Result<(), u64> {
    if name.is_empty() || name == "." || name == ".." {
        return Err(EINVAL);
    }
    // FAT uses both separators on disk; neither may appear in a leaf, and
    // NUL terminates the on-disk name field.
    if name.contains('/') || name.contains('\\') || name.contains('\0') {
        return Err(EINVAL);
    }
    if name.starts_with(' ') || name.ends_with(' ') || name.ends_with('.') {
        return Err(EINVAL);
    }
    if name.chars().any(|c| (c as u32) < 0x20) {
        return Err(EINVAL);
    }
    if name.encode_utf16().count() > MAX_NAME_UNITS {
        return Err(ENAMETOOLONG);
    }
    Ok(())
}

fn set_start(e: &mut [u8], cluster: u32) {
    e[20] = (cluster >> 16) as u8;
    e[21] = (cluster >> 24) as u8;
    e[26] = cluster as u8;
    e[27] = (cluster >> 8) as u8;
}

fn get_start(e: &[u8]) -> u32 {
    let hi = u16::from_le_bytes([e[20], e[21]]) as u32;
    let lo = u16::from_le_bytes([e[26], e[27]]) as u32;
    (hi << 16) | lo
}

const DOT_NAME: [u8; 11] = [
    b'.', b' ', b' ', b' ', b' ', b' ', b' ', b' ', b' ', b' ', b' ',
];
const DOTDOT_NAME: [u8; 11] = [
    b'.', b'.', b' ', b' ', b' ', b' ', b' ', b' ', b' ', b' ', b' ',
];

// ── Directory image ────────────────────────────────────────────────────────

/// A whole directory's bytes plus the cluster chain that backs them.
/// Directory mutations are done on this image and flushed back whole,
/// which is what lets LFN runs and their short entry be edited atomically.
#[derive(Clone)]
struct DirImage {
    data: Vec<u8>,
    /// Cluster chain, empty for the FAT12/16 fixed root area.
    chain: Vec<u32>,
    is_fixed_root: bool,
    /// Usable slots in the fixed root (`BPB_RootEntCnt`).
    fixed_slots: usize,
}

/// One parsed on-disk entry (short entry + its LFN run).
struct DirEntry {
    /// Slot index of the short entry.
    slot: usize,
    /// Slot index of the first LFN slot (== `slot` when there is none).
    first_slot: usize,
    /// Number of slots the entry occupies (LFN run + short).
    slot_count: usize,
    name: String,
    short_name: [u8; 11],
    attr: u8,
    first_cluster: u32,
    size: u32,
}

fn parse_entries(img: &DirImage) -> Vec<DirEntry> {
    let mut out = Vec::new();
    let slots = img.data.len() / DIR_ENTRY_SIZE;
    let mut lfn = [0u16; MAX_NAME_UNITS + 5];
    let mut lfn_start = 0usize;
    let mut lfn_count = 0usize;
    let mut lfn_expect = 0usize;
    let mut lfn_sum = 0u8;
    for slot in 0..slots {
        let off = slot * DIR_ENTRY_SIZE;
        let e = &img.data[off..off + DIR_ENTRY_SIZE];
        if e[0] == 0 {
            break;
        }
        if e[0] == DELETED_FLAG {
            lfn_count = 0;
            continue;
        }
        let attr = e[11];
        if attr == ATTR_LFN {
            let ord = (e[0] & 0x1F) as usize;
            if e[0] & 0x40 != 0 {
                lfn = [0u16; MAX_NAME_UNITS + 5];
                lfn_start = slot;
                lfn_count = ord;
                lfn_expect = ord.saturating_sub(1);
                lfn_sum = e[13];
            } else if lfn_count > 0 && ord >= 1 && ord == lfn_expect {
                lfn_expect -= 1;
            } else {
                lfn_count = 0;
                continue;
            }
            if ord >= 1 && ord <= 20 {
                let base = (ord - 1) * 13;
                let chars = decode_lfn_slot(e);
                for k in 0..13 {
                    lfn[base + k] = chars[k];
                }
            }
            continue;
        }
        if attr & ATTR_VOLUME != 0 {
            lfn_count = 0;
            continue;
        }
        let mut short = [0u8; 11];
        short.copy_from_slice(&e[0..11]);
        let lfn_ok = lfn_count > 0 && lfn_expect == 0 && lfn_sum == lfn_checksum(&short);
        let name = if lfn_ok {
            let mut units: Vec<u16> = Vec::new();
            for k in 0..(lfn_count * 13).min(MAX_NAME_UNITS) {
                if lfn[k] == 0 {
                    break;
                }
                if lfn[k] == 0xFFFF {
                    continue;
                }
                units.push(lfn[k]);
            }
            String::from_utf16_lossy(&units)
        } else {
            short_entry_name(e)
        };
        out.push(DirEntry {
            slot,
            first_slot: if lfn_ok { lfn_start } else { slot },
            slot_count: if lfn_ok { lfn_count + 1 } else { 1 },
            name,
            short_name: short,
            attr,
            first_cluster: get_start(e),
            size: u32::from_le_bytes([e[28], e[29], e[30], e[31]]),
        });
        lfn_count = 0;
    }
    out
}

fn find_entry(img: &DirImage, name: &str) -> Option<DirEntry> {
    let want = name.trim_end_matches('/');
    parse_entries(img).into_iter().find(|e| {
        e.name.eq_ignore_ascii_case(want)
            || short_entry_name_11(&e.short_name).eq_ignore_ascii_case(want)
    })
}

fn short_entry_name_11(short: &[u8; 11]) -> String {
    let mut e = [0u8; 32];
    e[0..11].copy_from_slice(short);
    short_entry_name(&e)
}

/// Find where `need` entries can go. Returns `(slot, at_terminator)`.
///
/// A 0x00 end-of-directory marker is returned immediately: everything from it
/// on is unused, even if the run crosses the end of the current cluster (the
/// caller extends the chain when it does). A run of deleted (0xE5) slots is
/// only returned when it is `need` long and inside the usable area.
fn find_free_run(img: &DirImage, need: usize) -> Option<(usize, bool)> {
    let slots = img.data.len() / DIR_ENTRY_SIZE;
    let limit = if img.is_fixed_root {
        img.fixed_slots.min(slots)
    } else {
        slots
    };
    let mut i = 0usize;
    while i < limit {
        let b = img.data[i * DIR_ENTRY_SIZE];
        if b == 0 {
            return Some((i, true));
        }
        if b == DELETED_FLAG {
            let mut k = 1usize;
            while k < need && i + k < limit && img.data[(i + k) * DIR_ENTRY_SIZE] == DELETED_FLAG {
                k += 1;
            }
            if k >= need {
                return Some((i, false));
            }
        }
        i += 1;
    }
    None
}

// ── Filesystem handle ──────────────────────────────────────────────────────

// ── Mount identity / stale-node guard ─────────────────────────────────────
//
// A VFAT node caches the cluster-chain head of one directory entry. After
// the entry is unlinked (its chain freed) or the image is remounted (a
// second `VfatFs` instance over the same medium), that cached head can name
// a chain now owned by another file: reads return another file's data and
// writes/truncates extend or free it. Every node therefore carries the
// generation of the mount instance that created it, and every operation
// first proves (a) that generation is still the newest one for the medium
// and (b) the directory entry still names the node's cluster head.
//
// (a) is lock-free on the I/O path: the newest generation of a medium lives
// in a shared atomic slot (`live_gen`), and mounting the same medium again
// bumps it. The registry below only maps a medium to its newest slot and is
// touched at mount time only -- it never holds a VFAT lock, and no VFAT lock
// is held while it is taken.

/// Identity of the medium a VFAT instance was mounted from: the backing
/// file's `(st_dev, st_ino)` for loopback mounts, or a fixed key for the boot
/// block device (`GlobalReader` always names that one device).
#[derive(Clone, Copy, PartialEq, Eq)]
struct BackingId {
    kind: u8,
    dev: u64,
    ino: u64,
}

impl BackingId {
    const BLOCK: Self = Self {
        kind: 0,
        dev: 0,
        ino: 0,
    };

    /// `kind = 1` keeps a file key distinct from `BLOCK` even when the
    /// backing filesystem's `stat` is a stub that reports zeros.
    fn file(node: &Arc<dyn FileNode>) -> Self {
        let st = node.stat();
        Self {
            kind: 1,
            dev: st.st_dev,
            ino: st.st_ino,
        }
    }
}

/// Newest live generation per backing medium. Weak, so a closed mount leaves
/// nothing behind; entries are pruned on every mount.
static VFAT_LIVE: SpinLock<Vec<(BackingId, Weak<AtomicU64>)>> = SpinLock::new(Vec::new());

/// Register a new mount of `backing`: returns its generation and the shared
/// slot holding the newest generation for that medium.
///
/// The generation is allocated *under* the registry lock, so registration
/// order and generation order cannot disagree -- two concurrent mounts of
/// one medium can never both consider themselves newest. Every previous
/// slot for the medium is bumped to the new generation, staling all of its
/// nodes at their next check; the registry then keeps only the new slot.
fn register_mount(backing: BackingId) -> (u64, Arc<AtomicU64>) {
    let mut live = VFAT_LIVE.lock();
    live.retain(|(_, w)| w.strong_count() > 0);
    let generation = crate::fs::mount::alloc_mount_id();
    for (k, w) in live.iter() {
        if *k == backing {
            if let Some(slot) = w.upgrade() {
                slot.store(generation, Ordering::Release);
            }
        }
    }
    live.retain(|(k, _)| *k != backing);
    let slot = Arc::new(AtomicU64::new(generation));
    live.push((backing, Arc::downgrade(&slot)));
    (generation, slot)
}

pub struct VfatFs {
    reader: Arc<dyn SectorReader>,
    /// BPB units: bytes per logical sector (512/1024/2048/4096).
    bytes_per_sector: u32,
    sectors_per_cluster: u8,
    num_fats: u8,
    /// BPB sectors per FAT.
    fat_size: u32,
    /// 512-byte LBA of cluster 2.
    data_start_sector: u64,
    root_cluster: u32,
    fat_type: u32,
    root_entries: u16,
    /// 512-byte LBA of FAT copy 0.
    fat_start_sector: u64,
    /// 512-byte LBA of the FAT12/16 fixed root area.
    root_dir_start: u64,
    /// Highest valid data cluster number.
    max_cluster: u32,
    /// 512-byte LBA of the FAT32 FSInfo sector (0 = none / invalid).
    fsinfo_sector: u64,
    /// Free cluster count (-1 = unknown), mirrored to FSInfo on sync.
    free_count: AtomicI32,
    /// Next-free hint, mirrored to FSInfo on sync.
    next_free: AtomicU32,
    /// Boot-sector dirty byte offset (0 = FAT12-style, state not tracked).
    state_offset: usize,
    /// The volume was already dirty at mount: Linux never clears that.
    was_dirty: bool,
    /// We have set the dirty bit this mount.
    dirty: AtomicBool,
    read_only: bool,
    /// An id that is unique among the mounted filesystems, reported as
    /// `st_dev`.
    ///
    /// This replaces the FAT volume serial (`volume_id`) as the device id.
    /// The serial is a property of the *image*, not of the mount: two mounts
    /// of the same image reported the same st_dev, and glibc's loader --
    /// which dedups loaded objects on `(st_dev, st_ino)` -- could alias their
    /// files. A per-instance id from `vfs::next_fs_dev` is unique by
    /// construction.
    dev_id: u64,
    /// Generation of the mount that created this instance (from the same
    /// monotonic, never-reused space as `Mount::id`).
    mount_gen: u64,
    /// Newest generation mounted from the same backing medium; a later mount
    /// bumps it (see `VFAT_LIVE`). A node is stale once its own generation
    /// no longer equals this slot.
    live_gen: Arc<AtomicU64>,
}

impl VfatFs {
    pub fn open(reader: Arc<dyn SectorReader>) -> Option<Self> {
        let mut boot = [0u8; 512];
        reader.read_sector(0, &mut boot).ok()?;
        if boot[510] != 0x55 || boot[511] != 0xaa {
            return None;
        }
        let bps = u16::from_le_bytes([boot[11], boot[12]]) as u32;
        let spc = boot[13] as u32;
        let reserved = u16::from_le_bytes([boot[14], boot[15]]) as u32;
        let num_fats = boot[16];
        let root_entries = u16::from_le_bytes([boot[17], boot[18]]);
        let tot16 = u16::from_le_bytes([boot[19], boot[20]]) as u32;
        let fat_sz16 = u16::from_le_bytes([boot[22], boot[23]]) as u32;
        let tot32 = u32::from_le_bytes([boot[32], boot[33], boot[34], boot[35]]);
        let fat_sz32 = u32::from_le_bytes([boot[36], boot[37], boot[38], boot[39]]);

        // BPB sanity (Linux fat_read_bpb + MS spec validity rules).
        if !matches!(bps, 512 | 1024 | 2048 | 4096) {
            return None;
        }
        if spc == 0 || spc > 128 || spc & (spc - 1) != 0 {
            return None;
        }
        if reserved == 0 || num_fats == 0 || num_fats > 4 {
            return None;
        }
        let total_sectors = if tot16 != 0 { tot16 } else { tot32 };
        if total_sectors == 0 {
            return None;
        }
        let fat_sz = if fat_sz16 != 0 { fat_sz16 } else { fat_sz32 };
        if fat_sz == 0 {
            return None;
        }
        // The root directory entry count must be a whole number of logical
        // sectors of entries (Linux fat_fill_super rejects anything else).
        if root_entries as u32 % (bps / 32) != 0 {
            return None;
        }

        // The FAT type is a function of the cluster count (MS spec:
        // "the type is determined by the count of clusters"), except that a
        // BPB with no 16-bit FAT size but a 32-bit one is FAT32 by layout
        // (Linux fat_fill_super: `!fat_length && fat32_length`). The 16-bit
        // total-sector field is NOT part of that test: mkfs.vfat fills it in
        // on small FAT32 volumes even though the spec says it must be 0.
        let fat32_layout = fat_sz16 == 0 && fat_sz32 != 0;
        let root_secs = ((root_entries as u32 * 32) + bps - 1) / bps;
        let fat_type = if fat32_layout {
            32
        } else {
            let data = reserved + num_fats as u32 * fat_sz + root_secs;
            let clusters = total_sectors.saturating_sub(data) / spc;
            if clusters < 4085 {
                12
            } else if clusters < 65525 {
                16
            } else {
                32
            }
        };
        if fat_type != 32 && root_entries == 0 {
            return None;
        }
        let root_secs = if fat_type == 32 { 0 } else { root_secs };
        let data_start_bpb = reserved + num_fats as u32 * fat_sz + root_secs;
        if total_sectors <= data_start_bpb {
            return None;
        }
        let mut cluster_count = (total_sectors - data_start_bpb) / spc;
        if cluster_count == 0 {
            return None;
        }
        // The FAT itself bounds the addressable clusters (Linux
        // calc_fat_clusters): a BPB claiming more data clusters than the
        // FAT has entries for would let a valid cluster number read as EOC.
        let fat_entries = ((bps as u64 * 8) / fat_type as u64) * fat_sz as u64;
        cluster_count = cluster_count.min(fat_entries.saturating_sub(2) as u32);
        // Reserved entry values (EOC/bad) must stay above every real
        // cluster (Linux's max_fat check).
        let max_fat: u32 = match fat_type {
            12 => 0x0FF5,
            16 => 0xFFF5,
            _ => 0x0FFF_FFF5,
        };
        if cluster_count == 0 || cluster_count > max_fat {
            return None;
        }
        let lba_per = (bps / 512) as u64;
        let max_cluster = cluster_count + 1;

        let root_cluster = if fat_type == 32 {
            let rc = u32::from_le_bytes([boot[44], boot[45], boot[46], boot[47]]);
            if rc < 2 || rc > max_cluster {
                return None;
            }
            rc
        } else {
            0
        };

        // The reader must cover the volume.
        let capacity = reader.capacity();
        if capacity != 0 && (total_sectors as u64) * lba_per > capacity {
            return None;
        }

        let fat_start_sector = reserved as u64 * lba_per;
        let root_dir_start = (reserved + num_fats as u32 * fat_sz) as u64 * lba_per;
        let data_start_sector = data_start_bpb as u64 * lba_per;

        // FAT32 FSInfo (reserved-area sector; Linux defaults a 0 field to
        // sector 1). Validate the signatures before trusting the hints; a
        // bad FSInfo is ignored, as Linux does.
        let mut fsinfo_sector = 0u64;
        let mut free_count: i32 = -1;
        let mut next_free: u32 = 0;
        if fat_type == 32 {
            let fsi_raw = u16::from_le_bytes([boot[48], boot[49]]) as u32;
            let fsi = if fsi_raw == 0 { 1 } else { fsi_raw };
            if fsi != 0xFFFF && fsi < reserved {
                let lba = fsi as u64 * lba_per;
                let mut sec = [0u8; 512];
                if reader.read_sector(lba, &mut sec).is_ok() {
                    let lead = u32::from_le_bytes([sec[0], sec[1], sec[2], sec[3]]);
                    let struc = u32::from_le_bytes([sec[484], sec[485], sec[486], sec[487]]);
                    let trail = u32::from_le_bytes([sec[508], sec[509], sec[510], sec[511]]);
                    if lead == FSINFO_LEAD_SIG
                        && struc == FSINFO_STRUC_SIG
                        && trail == FSINFO_TRAIL_SIG
                    {
                        fsinfo_sector = lba;
                        let fc = u32::from_le_bytes([sec[488], sec[489], sec[490], sec[491]]);
                        if fc != 0xFFFF_FFFF && fc <= cluster_count {
                            free_count = fc as i32;
                        }
                        let nf = u32::from_le_bytes([sec[492], sec[493], sec[494], sec[495]]);
                        if nf >= 2 && nf <= max_cluster {
                            next_free = nf;
                        }
                    }
                }
            }
        }

        let state_offset = if fat_type == 32 {
            FAT32_STATE_OFF
        } else {
            FAT16_STATE_OFF
        };
        let was_dirty = boot[state_offset] & FAT_STATE_DIRTY != 0;

        Some(Self {
            reader,
            bytes_per_sector: bps,
            sectors_per_cluster: spc as u8,
            num_fats,
            fat_size: fat_sz,
            data_start_sector,
            root_cluster,
            fat_type,
            root_entries,
            fat_start_sector,
            root_dir_start,
            max_cluster,
            fsinfo_sector,
            free_count: AtomicI32::new(free_count),
            next_free: AtomicU32::new(next_free),
            state_offset,
            was_dirty,
            dirty: AtomicBool::new(false),
            read_only: false,
            dev_id: crate::fs::vfs::next_fs_dev(),
            mount_gen: 0,
            live_gen: Arc::new(AtomicU64::new(0)),
        })
    }

    fn with_read_only(mut self, ro: bool) -> Self {
        self.read_only = ro;
        self
    }

    /// Stamp the instance with its mount generation and the shared
    /// newest-generation slot of its backing medium (see `VFAT_LIVE`).
    fn with_mount_identity(mut self, mount_gen: u64, live_gen: Arc<AtomicU64>) -> Self {
        self.mount_gen = mount_gen;
        self.live_gen = live_gen;
        self
    }

    /// True while `generation` is still the newest mount generation of this
    /// instance's backing medium.
    fn is_live(&self, generation: u64) -> bool {
        generation == self.mount_gen && self.live_gen.load(Ordering::Acquire) == generation
    }

    /// First cluster named by the live directory entry at `(sector, offset)`.
    /// `None` when the slot was deleted (`0xE5`), is past the directory end
    /// (`0x00`), or cannot be read -- each meaning the node's entry is gone.
    fn live_entry_start(&self, sector: u64, offset: usize) -> Option<u32> {
        let e = self.read_entry(sector, offset)?;
        if e[0] == 0 || e[0] == DELETED_FLAG {
            return None;
        }
        Some(get_start(&e))
    }

    fn lba_per_sector(&self) -> u64 {
        (self.bytes_per_sector / 512) as u64
    }

    pub fn cluster_size(&self) -> usize {
        self.sectors_per_cluster as usize * self.bytes_per_sector as usize
    }

    fn spc_lba(&self) -> u64 {
        self.sectors_per_cluster as u64 * self.lba_per_sector()
    }

    pub fn fat_type(&self) -> u32 {
        self.fat_type
    }

    pub fn eoc_value(&self) -> u32 {
        match self.fat_type {
            12 => 0x0FFF,
            16 => 0xFFFF,
            32 => 0x0FFF_FFFF,
            _ => 0xFFFF_FFFF,
        }
    }

    pub fn is_end(&self, c: u32) -> bool {
        match self.fat_type {
            12 => c >= 0x0FF8,
            16 => c >= 0xFFF8,
            32 => c >= 0x0FFF_FFF8,
            _ => true,
        }
    }

    fn is_bad(&self, c: u32) -> bool {
        match self.fat_type {
            12 => c == 0x0FF7,
            16 => c == 0xFFF7,
            32 => c == 0x0FFF_FFF7,
            _ => false,
        }
    }

    fn writable(&self) -> Result<(), u64> {
        if self.read_only { Err(EROFS) } else { Ok(()) }
    }

    /// Mark the volume dirty (boot sector state byte, Linux `fat_set_state`).
    fn mark_dirty(&self) {
        if self.read_only || self.was_dirty {
            return;
        }
        if self.dirty.swap(true, Ordering::SeqCst) {
            return;
        }
        let mut boot = [0u8; 512];
        if self.reader.read_sector(0, &mut boot).is_err() {
            return;
        }
        boot[self.state_offset] |= FAT_STATE_DIRTY;
        let _ = self.reader.write_sector(0, &boot);
    }

    /// Clear the dirty state and mirror the FSInfo hints (Linux
    /// `fat_set_state(..., 0, 0)` + `fat_clusters_flush`).
    pub fn sync_all(&self) -> Result<(), ()> {
        if self.read_only {
            return Ok(());
        }
        if !self.was_dirty && self.dirty.load(Ordering::SeqCst) {
            let mut boot = [0u8; 512];
            if self.reader.read_sector(0, &mut boot).is_ok() {
                boot[self.state_offset] &= !FAT_STATE_DIRTY;
                let _ = self.reader.write_sector(0, &boot);
                self.dirty.store(false, Ordering::SeqCst);
            }
        }
        self.update_fsinfo();
        Ok(())
    }

    fn update_fsinfo(&self) {
        if self.read_only || self.fsinfo_sector == 0 {
            return;
        }
        let mut sec = [0u8; 512];
        if self
            .reader
            .read_sector(self.fsinfo_sector, &mut sec)
            .is_err()
        {
            return;
        }
        let lead = u32::from_le_bytes([sec[0], sec[1], sec[2], sec[3]]);
        let struc = u32::from_le_bytes([sec[484], sec[485], sec[486], sec[487]]);
        let trail = u32::from_le_bytes([sec[508], sec[509], sec[510], sec[511]]);
        if lead != FSINFO_LEAD_SIG || struc != FSINFO_STRUC_SIG || trail != FSINFO_TRAIL_SIG {
            return;
        }
        let fc = self.free_count.load(Ordering::SeqCst);
        if fc >= 0 {
            sec[488..492].copy_from_slice(&(fc as u32).to_le_bytes());
        }
        let nf = self.next_free.load(Ordering::SeqCst);
        if nf >= 2 {
            sec[492..496].copy_from_slice(&nf.to_le_bytes());
        }
        let _ = self.reader.write_sector(self.fsinfo_sector, &sec);
    }

    // ── FAT access ────────────────────────────────────────────────────────

    /// Byte offset of `cluster`'s entry within one FAT copy. FAT12 packs two
    /// 12-bit entries into three bytes, so its offset is `cluster * 3 / 2`
    /// (the entry is the low 12 bits of that word for even clusters, the high
    /// 12 bits for odd ones).
    fn fat_byte_offset(&self, cluster: u32) -> u64 {
        match self.fat_type {
            12 => (cluster as u64 * 3) / 2,
            16 => cluster as u64 * 2,
            _ => cluster as u64 * 4,
        }
    }

    /// Read one FAT entry. All FAT copies are identical by invariant, so
    /// copy 0 is authoritative. Unreadable/out-of-range entries read as 0.
    pub fn fat_entry(&self, cluster: u32) -> u32 {
        if self.fat_type == 0 || cluster > self.max_cluster {
            return 0;
        }
        let off = self.fat_byte_offset(cluster);
        let sec = self.fat_start_sector + off / 512;
        let in_sec = (off % 512) as usize;
        let need = if self.fat_type == 12 {
            2
        } else {
            (self.fat_type / 8) as usize
        };
        let mut s0 = [0u8; 512];
        if self.reader.read_sector(sec, &mut s0).is_err() {
            return 0;
        }
        let mut raw = [0u8; 4];
        for i in 0..need {
            let pos = in_sec + i;
            raw[i] = if pos < 512 {
                s0[pos]
            } else {
                let mut s1 = [0u8; 512];
                if self.reader.read_sector(sec + 1, &mut s1).is_err() {
                    return 0;
                }
                s1[pos - 512]
            };
        }
        match self.fat_type {
            12 => {
                let w = u16::from_le_bytes([raw[0], raw[1]]);
                if cluster & 1 == 0 {
                    (w & 0x0FFF) as u32
                } else {
                    (w >> 4) as u32
                }
            }
            16 => u16::from_le_bytes([raw[0], raw[1]]) as u32,
            _ => u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]) & 0x0FFF_FFFF,
        }
    }

    /// Write one FAT entry to **every** FAT copy. Returns false on I/O error.
    pub fn set_fat_entry(&self, cluster: u32, value: u32) -> bool {
        if self.read_only || self.fat_type == 0 || cluster > self.max_cluster {
            return false;
        }
        let off = self.fat_byte_offset(cluster);
        let sec_in_fat = off / 512;
        let in_sec = (off % 512) as usize;
        let need = if self.fat_type == 12 {
            2
        } else {
            (self.fat_type / 8) as usize
        };
        let crosses = in_sec + need > 512;
        for copy in 0..self.num_fats as u64 {
            let base = self.fat_start_sector
                + copy * self.fat_size as u64 * self.lba_per_sector()
                + sec_in_fat;
            let mut s0 = [0u8; 512];
            if self.reader.read_sector(base, &mut s0).is_err() {
                return false;
            }
            let mut s1 = [0u8; 512];
            if crosses && self.reader.read_sector(base + 1, &mut s1).is_err() {
                return false;
            }
            let mut old = [0u8; 4];
            for i in 0..need {
                let pos = in_sec + i;
                old[i] = if pos < 512 { s0[pos] } else { s1[pos - 512] };
            }
            let mut new = old;
            match self.fat_type {
                12 => {
                    let mut w = u16::from_le_bytes([old[0], old[1]]);
                    if cluster & 1 == 0 {
                        w = (w & 0xF000) | (value as u16 & 0x0FFF);
                    } else {
                        w = (w & 0x000F) | ((value as u16 & 0x0FFF) << 4);
                    }
                    let le = w.to_le_bytes();
                    new[0] = le[0];
                    new[1] = le[1];
                }
                16 => {
                    let le = (value as u16).to_le_bytes();
                    new[0] = le[0];
                    new[1] = le[1];
                }
                _ => {
                    // Bits 31-28 are reserved: preserve them (MS spec).
                    let hi = u32::from_le_bytes(old) & 0xF000_0000;
                    new.copy_from_slice(&(hi | (value & 0x0FFF_FFFF)).to_le_bytes());
                }
            }
            for i in 0..need {
                let pos = in_sec + i;
                if pos < 512 {
                    s0[pos] = new[i];
                } else {
                    s1[pos - 512] = new[i];
                }
            }
            if self.reader.write_sector(base, &s0).is_err() {
                return false;
            }
            if crosses && self.reader.write_sector(base + 1, &s1).is_err() {
                return false;
            }
        }
        true
    }

    // ── Cluster I/O and chains ──────────────────────────────────────────

    pub fn cluster_lba(&self, cluster: u32) -> u64 {
        self.data_start_sector + (cluster as u64 - 2) * self.spc_lba()
    }

    pub fn read_cluster(&self, cluster: u32, buf: &mut [u8]) -> Result<(), &'static str> {
        self.reader.read_sectors(self.cluster_lba(cluster), buf)
    }

    pub fn write_cluster(&self, cluster: u32, data: &[u8]) -> Result<(), &'static str> {
        self.reader.write_sectors(self.cluster_lba(cluster), data)
    }

    /// Follow a chain from `first`, returning the clusters in order.
    /// Stops at EOC, a bad/zero/looping entry, or the volume bound.
    fn chain_of(&self, first: u32) -> Vec<u32> {
        let mut out = Vec::new();
        let mut cur = first;
        while cur >= 2 && cur <= self.max_cluster && out.len() < 1_000_000 {
            out.push(cur);
            let n = self.fat_entry(cur);
            if self.is_end(n) || n < 2 || n > self.max_cluster || n == cur || self.is_bad(n) {
                break;
            }
            cur = n;
        }
        out
    }

    /// Allocate one cluster, claiming it in the FAT. Returns None when full.
    fn allocate_cluster(&self) -> Option<u32> {
        let total = self.max_cluster.saturating_sub(1);
        let hint = self.next_free.load(Ordering::SeqCst);
        let mut c = if hint >= 2 && hint <= self.max_cluster {
            hint
        } else {
            2
        };
        for _ in 0..total {
            if c < 2 || c > self.max_cluster {
                c = 2;
            }
            if self.fat_entry(c) == 0 {
                if !self.set_fat_entry(c, self.eoc_value()) {
                    return None;
                }
                let fc = self.free_count.load(Ordering::SeqCst);
                if fc > 0 {
                    self.free_count.store(fc - 1, Ordering::SeqCst);
                }
                self.next_free.store(
                    if c < self.max_cluster { c + 1 } else { 2 },
                    Ordering::SeqCst,
                );
                return Some(c);
            }
            c += 1;
        }
        None
    }

    /// Free an entire cluster chain (each cluster set to 0 in every FAT).
    fn free_chain(&self, first: u32) {
        for c in self.chain_of(first) {
            if self.set_fat_entry(c, 0) {
                let fc = self.free_count.load(Ordering::SeqCst);
                if fc >= 0 {
                    self.free_count.store(fc + 1, Ordering::SeqCst);
                }
            }
        }
    }

    /// Make the chain starting at `first` at least `want` clusters long,
    /// zero-filling appended clusters. Returns the chain (first element is
    /// `first` when it was nonzero).
    fn ensure_chain(&self, first: u32, want: usize) -> Result<Vec<u32>, u64> {
        let mut chain = if first >= 2 {
            self.chain_of(first)
        } else {
            Vec::new()
        };
        if first >= 2 && chain.is_empty() {
            return Err(EIO);
        }
        while chain.len() < want {
            let c = self.allocate_cluster().ok_or(ENOSPC)?;
            if let Some(&prev) = chain.last() {
                if !self.set_fat_entry(prev, c) {
                    return Err(EIO);
                }
            }
            let cs = self.cluster_size();
            let zeros = vec![0u8; cs];
            if self.write_cluster(c, &zeros).is_err() {
                return Err(EIO);
            }
            chain.push(c);
        }
        Ok(chain)
    }

    /// Shorten the chain to `keep` clusters (0 frees everything).
    fn trim_chain(&self, first: u32, keep: usize) -> Result<u32, u64> {
        let chain = self.chain_of(first);
        if keep >= chain.len() {
            return Ok(first);
        }
        for c in &chain[keep..] {
            if self.set_fat_entry(*c, 0) {
                let fc = self.free_count.load(Ordering::SeqCst);
                if fc >= 0 {
                    self.free_count.store(fc + 1, Ordering::SeqCst);
                }
            }
        }
        if keep == 0 {
            Ok(0)
        } else {
            self.set_fat_entry(chain[keep - 1], self.eoc_value());
            Ok(chain[0])
        }
    }

    // ── Directory images ────────────────────────────────────────────────

    fn root_id(&self) -> u32 {
        if self.fat_type == 32 {
            self.root_cluster
        } else {
            0
        }
    }

    fn norm_dir(&self, c: u32) -> u32 {
        if c == 0 { self.root_id() } else { c }
    }

    fn read_dir_image(&self, dir_cluster: u32) -> Result<DirImage, u64> {
        if self.fat_type != 32 && dir_cluster == 0 {
            let slots = self.root_entries as usize;
            let bytes = ((slots * DIR_ENTRY_SIZE + 511) / 512) * 512;
            let mut data = vec![0u8; bytes];
            for i in 0..bytes / 512 {
                self.reader
                    .read_sector(
                        self.root_dir_start + i as u64,
                        &mut data[i * 512..(i + 1) * 512],
                    )
                    .map_err(|_| EIO)?;
            }
            return Ok(DirImage {
                data,
                chain: Vec::new(),
                is_fixed_root: true,
                fixed_slots: slots,
            });
        }
        let first = if dir_cluster == 0 {
            self.root_cluster
        } else {
            dir_cluster
        };
        if first < 2 || first > self.max_cluster {
            return Err(ENOENT);
        }
        let cs = self.cluster_size();
        let mut data = Vec::new();
        let mut chain = Vec::new();
        let mut cur = first;
        while cur >= 2 && cur <= self.max_cluster && chain.len() < 1_000_000 {
            chain.push(cur);
            let mut b = vec![0u8; cs];
            self.read_cluster(cur, &mut b).map_err(|_| EIO)?;
            data.extend_from_slice(&b);
            let n = self.fat_entry(cur);
            if self.is_end(n) || n < 2 || n > self.max_cluster || n == cur || self.is_bad(n) {
                break;
            }
            cur = n;
        }
        Ok(DirImage {
            data,
            chain,
            is_fixed_root: false,
            fixed_slots: 0,
        })
    }

    fn flush_dir_image(&self, img: &DirImage) -> Result<(), u64> {
        self.writable()?;
        if img.is_fixed_root {
            let slots = self.root_entries as usize;
            let bytes = ((slots * DIR_ENTRY_SIZE + 511) / 512) * 512;
            for i in 0..bytes / 512 {
                self.reader
                    .write_sector(
                        self.root_dir_start + i as u64,
                        &img.data[i * 512..(i + 1) * 512],
                    )
                    .map_err(|_| EIO)?;
            }
            return Ok(());
        }
        let cs = self.cluster_size();
        for (idx, c) in img.chain.iter().enumerate() {
            let off = idx * cs;
            if off + cs > img.data.len() {
                break;
            }
            self.write_cluster(*c, &img.data[off..off + cs])
                .map_err(|_| EIO)?;
        }
        Ok(())
    }

    /// Physical `(512-byte sector, byte offset)` of a slot in a directory image.
    fn slot_location(&self, img: &DirImage, slot: usize) -> Option<(u64, usize)> {
        let byte = slot * DIR_ENTRY_SIZE;
        if img.is_fixed_root {
            return Some((self.root_dir_start + (byte / 512) as u64, byte % 512));
        }
        let cs = self.cluster_size();
        let idx = byte / cs;
        if idx >= img.chain.len() {
            return None;
        }
        let in_cluster = byte % cs;
        Some((
            self.cluster_lba(img.chain[idx]) + (in_cluster / 512) as u64,
            in_cluster % 512,
        ))
    }

    /// Append `extra` zeroed slots (whole clusters) to a directory image,
    /// linking each new cluster into the chain. The fixed root cannot grow.
    fn dir_grow(&self, img: &mut DirImage, extra_slots: usize) -> Result<(), u64> {
        if img.is_fixed_root {
            return Err(ENOSPC);
        }
        let cs = self.cluster_size();
        let per = cs / DIR_ENTRY_SIZE;
        let clusters = (extra_slots + per - 1) / per;
        let mut last = *img.chain.last().ok_or(EIO)?;
        for _ in 0..clusters {
            let c = self.allocate_cluster().ok_or(ENOSPC)?;
            if !self.set_fat_entry(last, c) {
                return Err(EIO);
            }
            img.chain.push(c);
            img.data.extend_from_slice(&vec![0u8; cs]);
            last = c;
        }
        Ok(())
    }

    /// Insert `entries` into a directory image, extending the chain when the
    /// directory is full (never for the fixed root). Returns the first slot.
    fn dir_insert(&self, img: &mut DirImage, entries: &[[u8; 32]]) -> Result<usize, u64> {
        let need = entries.len();
        let (start, ret) = match find_free_run(img, need) {
            Some(x) => x,
            None => {
                if img.is_fixed_root {
                    return Err(ENOSPC);
                }
                let old_slots = img.data.len() / DIR_ENTRY_SIZE;
                self.dir_grow(img, need)?;
                (old_slots, true)
            }
        };
        if ret {
            // The run starts at the end-of-directory marker, which may be
            // close to the current end: grow until the whole run fits.
            let have = img.data.len() / DIR_ENTRY_SIZE;
            if start + need > have {
                self.dir_grow(img, start + need - have)?;
            }
            if img.is_fixed_root && start + need > img.fixed_slots {
                return Err(ENOSPC);
            }
        }
        for (i, e) in entries.iter().enumerate() {
            let off = (start + i) * DIR_ENTRY_SIZE;
            img.data[off..off + DIR_ENTRY_SIZE].copy_from_slice(e);
        }
        // If the run consumed the old 0x00 terminator, re-terminate after it:
        // the slots beyond were never part of the directory and may hold stale
        // bytes that would otherwise parse as entries.
        if ret {
            let after = (start + need) * DIR_ENTRY_SIZE;
            if after + DIR_ENTRY_SIZE <= img.data.len() && img.data[after] != 0 {
                img.data[after] = 0;
            }
        }
        Ok(start)
    }

    fn mark_deleted(&self, img: &mut DirImage, first_slot: usize, count: usize) {
        for k in 0..count {
            let off = (first_slot + k) * DIR_ENTRY_SIZE;
            if off < img.data.len() {
                img.data[off] = DELETED_FLAG;
            }
        }
    }

    // ── Single-entry I/O (by physical location) ─────────────────────────

    fn read_entry(&self, sector: u64, offset: usize) -> Option<[u8; 32]> {
        if sector == 0 || offset + DIR_ENTRY_SIZE > 512 {
            return None;
        }
        let mut sec = [0u8; 512];
        self.reader.read_sector(sector, &mut sec).ok()?;
        let mut e = [0u8; 32];
        e.copy_from_slice(&sec[offset..offset + DIR_ENTRY_SIZE]);
        Some(e)
    }

    fn write_entry(&self, sector: u64, offset: usize, e: &[u8; 32]) -> Result<(), u64> {
        self.writable()?;
        if sector == 0 || offset + DIR_ENTRY_SIZE > 512 {
            return Err(EIO);
        }
        let mut sec = [0u8; 512];
        self.reader.read_sector(sector, &mut sec).map_err(|_| EIO)?;
        sec[offset..offset + DIR_ENTRY_SIZE].copy_from_slice(e);
        self.reader.write_sector(sector, &sec).map_err(|_| EIO)
    }

    /// Update the directory entry at `(sector, offset)` iff it is still live.
    fn update_entry<F: FnOnce(&mut [u8; 32])>(
        &self,
        sector: u64,
        offset: usize,
        f: F,
    ) -> Result<(), u64> {
        let mut e = match self.read_entry(sector, offset) {
            Some(e) => e,
            None => return Err(EIO),
        };
        if e[0] == 0 || e[0] == DELETED_FLAG {
            // The entry was removed while the node stayed open (Linux keeps
            // the inode alive; FAT has no inode, so there is nothing to
            // update). The data write itself already happened.
            return Ok(());
        }
        f(&mut e);
        self.write_entry(sector, offset, &e)
    }

    // ── Directory queries ───────────────────────────────────────────────

    fn dir_is_empty(&self, cluster: u32) -> Result<bool, u64> {
        if cluster < 2 {
            return Ok(true);
        }
        let img = self.read_dir_image(cluster)?;
        for e in parse_entries(&img) {
            if e.name == "." || e.name == ".." {
                continue;
            }
            return Ok(false);
        }
        Ok(true)
    }

    /// First cluster stored in the `..` entry of `cluster` (None if absent).
    fn dotdot_of(&self, cluster: u32) -> Option<u32> {
        if cluster < 2 {
            return None;
        }
        let img = self.read_dir_image(cluster).ok()?;
        for e in parse_entries(&img) {
            if e.name == ".." {
                return Some(e.first_cluster);
            }
        }
        None
    }

    /// True when `start` is `ancestor` or lies below it in the directory tree.
    fn is_in_subtree(&self, ancestor: u32, start: u32) -> bool {
        let root = self.root_id();
        let mut cur = start;
        for _ in 0..1_000_000 {
            if cur == ancestor {
                return true;
            }
            if cur == root || cur < 2 {
                return false;
            }
            match self.dotdot_of(cur) {
                Some(p) if p != cur => cur = p,
                _ => return false,
            }
        }
        false
    }

    fn update_dotdot(&self, dir_cluster: u32, new_parent: u32) -> Result<(), u64> {
        if dir_cluster < 2 {
            return Ok(());
        }
        let img = self.read_dir_image(dir_cluster)?;
        for e in parse_entries(&img) {
            if e.name == ".." {
                let (sec, off) = self.slot_location(&img, e.slot).ok_or(EIO)?;
                let p = if new_parent == 0 {
                    self.root_id()
                } else {
                    new_parent
                };
                return self.update_entry(sec, off, |b| set_start(b, p));
            }
        }
        Ok(())
    }

    // ── Rename ─────────────────────────────────────────────────────────

    /// Move the entry at `(src_parent, name)` to `(dst_parent, new_name)`.
    /// Returns the new short-entry location. Linux `vfat_rename` semantics:
    /// an existing target is replaced (ENOTEMPTY for a non-empty dir),
    /// EISDIR/ENOTDIR on type mismatch, EINVAL when moving a dir into itself.
    fn rename_entry(
        &self,
        src_parent: u32,
        src_name: &str,
        dst_parent: u32,
        new_name: &str,
    ) -> Result<(u64, usize), u64> {
        self.writable()?;
        validate_name(new_name)?;
        let src_parent = self.norm_dir(src_parent);
        let dst_parent = self.norm_dir(dst_parent);
        let same = src_parent == dst_parent;

        let mut src_img = self.read_dir_image(src_parent)?;
        let src_entry = find_entry(&src_img, src_name).ok_or(ENOENT)?;
        let src_is_dir = src_entry.attr & ATTR_DIR != 0;
        let src_cluster = src_entry.first_cluster;

        if src_is_dir && !same && self.is_in_subtree(src_cluster, dst_parent) {
            return Err(EINVAL);
        }

        let mut dst_img = if same {
            src_img.clone()
        } else {
            self.read_dir_image(dst_parent)?
        };

        // Replace an existing destination, if any. Its chain is freed only
        // after the directory edits are safely on disk (below), so a failed
        // flush leaves the old entry intact rather than pointing at freed
        // clusters.
        let mut replaced_chain = 0u32;
        if let Some(existing) = find_entry(&dst_img, new_name) {
            if same && existing.slot == src_entry.slot {
                // Same entry (case-only rename): nothing to do.
                let loc = self.slot_location(&dst_img, existing.slot).ok_or(EIO)?;
                return Ok(loc);
            }
            let ex_is_dir = existing.attr & ATTR_DIR != 0;
            if ex_is_dir && !src_is_dir {
                return Err(EISDIR);
            }
            if !ex_is_dir && src_is_dir {
                return Err(ENOTDIR);
            }
            if ex_is_dir && !self.dir_is_empty(existing.first_cluster)? {
                return Err(ENOTEMPTY);
            }
            if existing.first_cluster >= 2 {
                replaced_chain = existing.first_cluster;
            }
            self.mark_deleted(&mut dst_img, existing.first_slot, existing.slot_count);
        }

        // Build the new name.
        let short = build_short_name(new_name);
        let existing_short: Vec<[u8; 11]> = parse_entries(&dst_img)
            .into_iter()
            .map(|e| e.short_name)
            .collect();
        let short11 = if short.needs_lfn {
            self.alias_for(&short.raw, &existing_short)
        } else {
            short.raw
        };
        let mut entries: Vec<[u8; 32]> = if short.needs_lfn {
            build_lfn_entries(new_name, &short11)?
        } else {
            Vec::new()
        };
        let lfn_count = entries.len();
        // Carry the source entry's metadata (timestamps, ctime-tenths, attr)
        // across the move; only the name, case flags, start and size change.
        let mut short_entry = [0u8; 32];
        let src_off = src_entry.slot * DIR_ENTRY_SIZE;
        short_entry.copy_from_slice(&src_img.data[src_off..src_off + DIR_ENTRY_SIZE]);
        short_entry[0..11].copy_from_slice(&short11);
        short_entry[11] = src_entry.attr;
        short_entry[12] = if short.needs_lfn { 0 } else { short.nt };
        set_start(&mut short_entry, src_cluster);
        short_entry[28..32].copy_from_slice(&src_entry.size.to_le_bytes());
        entries.push(short_entry);

        let start = self.dir_insert(&mut dst_img, &entries)?;
        let new_slot = start + lfn_count;

        if same {
            self.mark_deleted(&mut dst_img, src_entry.first_slot, src_entry.slot_count);
            self.flush_dir_image(&dst_img)?;
        } else {
            // Install the destination entry first: on a partial failure a
            // duplicate entry (fsck-fixable) is safer than a lost file.
            self.flush_dir_image(&dst_img)?;
            self.mark_deleted(&mut src_img, src_entry.first_slot, src_entry.slot_count);
            self.flush_dir_image(&src_img)?;
            if src_is_dir {
                self.update_dotdot(src_cluster, dst_parent)?;
            }
        }
        if replaced_chain >= 2 {
            self.free_chain(replaced_chain);
        }
        self.update_fsinfo();
        // The VFS dentry cache is keyed by canonical path and has no rename
        // invalidation of its own (unlink removes its key, rename does not):
        // after this move the source path (now empty) and the destination
        // path (now this entry, possibly replacing another file's) still
        // resolve to their pre-rename VNodes, so a later stat/open on either
        // sees the old file -- stale existence, stale size and a stale
        // cluster chain that the replace above may already have freed. The
        // driver is only told the destination path, never the source path,
        // so it cannot remove the stale keys individually; clearing the
        // cache is always safe because the next lookup re-reads the
        // directory (same mechanism mount/pivot already rely on).
        crate::fs::dentry_clear();
        self.slot_location(&dst_img, new_slot).ok_or(EIO)
    }

    // ── Short alias generation ─────────────────────────────────────────

    /// A unique short alias for a long name: the plain truncated form when
    /// free, else `BASE~N` with N from 1 up (`vfat_create_shortname`'s tail).
    fn alias_for(&self, want: &[u8; 11], existing: &[[u8; 11]]) -> [u8; 11] {
        let mut cand = [b' '; 11];
        cand[0..8].copy_from_slice(&want[0..8]);
        cand[8..11].copy_from_slice(&want[8..11]);
        if !existing.iter().any(|e| e == &cand) {
            return cand;
        }
        for n in 1u32..=999_999 {
            let mut digits = [0u8; 6];
            let mut nd = 0usize;
            let mut v = n;
            while v > 0 {
                digits[nd] = b'0' + (v % 10) as u8;
                v /= 10;
                nd += 1;
            }
            let suffix_len = 1 + nd;
            if suffix_len > 8 {
                continue;
            }
            let keep = 8 - suffix_len;
            let mut c = [b' '; 11];
            for i in 0..keep {
                c[i] = want[i];
            }
            c[keep] = b'~';
            for i in 0..nd {
                c[keep + 1 + i] = digits[nd - 1 - i];
            }
            c[8..11].copy_from_slice(&want[8..11]);
            if !existing.iter().any(|e| e == &c) {
                return c;
            }
        }
        cand
    }
}

// ── Nodes ──────────────────────────────────────────────────────────────────

pub struct VfatDir {
    pub fs: Arc<VfatFs>,
    /// Generation of the mount this node was created under; operations fail
    /// with `ESTALE` once a newer mount of the same medium exists.
    pub mount_gen: u64,
    /// This directory's own cluster (0 for the FAT12/16 root).
    pub first_cluster: u32,
    pub is_root: bool,
    /// Directory holding this node's entry (== own cluster for the root).
    /// An atomic because rename moves the entry and later operations must
    /// address the new parent.
    pub parent_cluster: AtomicU32,
    /// Physical short-entry location; 0 sector = the root has no entry.
    pub entry_sector: AtomicU64,
    pub entry_offset: AtomicUsize,
    pub attr: u8,
}

pub struct VfatFile {
    pub fs: Arc<VfatFs>,
    /// Generation of the mount this node was created under; operations fail
    /// with `ESTALE` once a newer mount of the same medium exists.
    pub mount_gen: u64,
    pub first_cluster: AtomicU32,
    pub parent_cluster: AtomicU32,
    pub size: AtomicUsize,
    pub entry_sector: AtomicU64,
    pub entry_offset: AtomicUsize,
    /// Cached attributes: the RO bit gates writes.
    pub attr: u8,
}

impl VfatDir {
    fn root(fs: Arc<VfatFs>) -> Self {
        let first = if fs.fat_type() == 32 {
            fs.root_cluster
        } else {
            0
        };
        let mount_gen = fs.mount_gen;
        VfatDir {
            fs,
            mount_gen,
            first_cluster: first,
            is_root: true,
            parent_cluster: AtomicU32::new(first),
            entry_sector: AtomicU64::new(0),
            entry_offset: AtomicUsize::new(0),
            attr: ATTR_DIR,
        }
    }

    /// The node still names a live entry of the live mount instance.
    ///
    /// The mount check catches a node kept across a remount of the medium;
    /// the entry check catches a node whose entry was unlinked (FAT has no
    /// nlink to keep the chain alive) or whose slot was reused. The root has
    /// no directory entry, so only the mount check applies to it.
    fn check_live(&self) -> Result<(), u64> {
        if !self.fs.is_live(self.mount_gen) {
            return Err(ESTALE);
        }
        if self.is_root {
            return Ok(());
        }
        let sec = self.entry_sector.load(Ordering::SeqCst);
        let off = self.entry_offset.load(Ordering::SeqCst);
        match self.fs.live_entry_start(sec, off) {
            Some(start) if start == self.first_cluster => Ok(()),
            _ => Err(ESTALE),
        }
    }
}

impl VfatFile {
    /// The node still names a live entry of the live mount instance.
    ///
    /// The entry's first cluster is the file's identity: FAT has no nlink,
    /// so a deleted entry is only recognisable by its slot going dead or
    /// being reused. `first_cluster` is kept in sync with the entry by every
    /// write/truncate, so a mismatch means the entry now describes something
    /// else (or nothing).
    fn check_live(&self) -> Result<(), u64> {
        if !self.fs.is_live(self.mount_gen) {
            return Err(ESTALE);
        }
        let sec = self.entry_sector.load(Ordering::SeqCst);
        let off = self.entry_offset.load(Ordering::SeqCst);
        match self.fs.live_entry_start(sec, off) {
            Some(start) if start == self.first_cluster.load(Ordering::SeqCst) => Ok(()),
            _ => Err(ESTALE),
        }
    }
}

impl VfatFs {
    /// Construct the node for a parsed entry whose short slot is at `slot`.
    fn make_node(
        &self,
        fs: &Arc<VfatFs>,
        img: &DirImage,
        e: &DirEntry,
        parent_cluster: u32,
    ) -> Option<Arc<dyn FileNode>> {
        let (sec, off) = self.slot_location(img, e.slot)?;
        if e.attr & ATTR_DIR != 0 {
            Some(Arc::new(VfatDir {
                fs: fs.clone(),
                mount_gen: fs.mount_gen,
                first_cluster: e.first_cluster,
                is_root: false,
                parent_cluster: AtomicU32::new(parent_cluster),
                entry_sector: AtomicU64::new(sec),
                entry_offset: AtomicUsize::new(off),
                attr: e.attr,
            }))
        } else {
            Some(Arc::new(VfatFile {
                fs: fs.clone(),
                mount_gen: fs.mount_gen,
                first_cluster: AtomicU32::new(e.first_cluster),
                parent_cluster: AtomicU32::new(parent_cluster),
                size: AtomicUsize::new(e.size as usize),
                entry_sector: AtomicU64::new(sec),
                entry_offset: AtomicUsize::new(off),
                attr: e.attr,
            }))
        }
    }

    fn dir_mode(attr: u8) -> u32 {
        // Linux vfat default (dmask/fmask 0): 0777, minus write for a
        // read-only directory.
        S_IFDIR | if attr & ATTR_RO != 0 { 0o555 } else { 0o777 }
    }

    fn file_mode(attr: u8) -> u32 {
        S_IFREG | if attr & ATTR_RO != 0 { 0o555 } else { 0o777 }
    }
}

impl FileNode for VfatDir {
    fn read_at(&self, _: usize, _: &mut [u8]) -> Result<usize, u64> {
        Err(EISDIR)
    }
    fn write_at(&self, _: usize, _: &[u8]) -> Result<usize, u64> {
        Err(EISDIR)
    }
    fn lookup(&self, name: &str) -> Result<Arc<dyn FileNode>, u64> {
        self.check_live()?;
        let img = self.fs.read_dir_image(self.first_cluster)?;
        let e = find_entry(&img, name).ok_or(ENOENT)?;
        self.fs
            .make_node(&self.fs, &img, &e, self.first_cluster)
            .ok_or(ENOENT)
    }
    fn create(
        &self,
        name: &str,
        is_dir: bool,
        _mode: u32,
        _uid: u32,
        _gid: u32,
    ) -> Result<Arc<dyn FileNode>, u64> {
        self.check_live()?;
        self.fs.writable()?;
        validate_name(name)?;
        if self.attr & ATTR_RO != 0 {
            return Err(EACCES);
        }
        let mut img = self.fs.read_dir_image(self.first_cluster)?;
        if let Some(e) = find_entry(&img, name) {
            let same_type = (e.attr & ATTR_DIR != 0) == is_dir;
            if same_type {
                return self
                    .fs
                    .make_node(&self.fs, &img, &e, self.first_cluster)
                    .ok_or(EIO);
            }
            return Err(EEXIST);
        }
        let existing_short: Vec<[u8; 11]> = parse_entries(&img)
            .into_iter()
            .map(|e| e.short_name)
            .collect();
        let short = build_short_name(name);
        let short11 = if short.needs_lfn {
            self.fs.alias_for(&short.raw, &existing_short)
        } else {
            short.raw
        };
        let mut entries: Vec<[u8; 32]> = if short.needs_lfn {
            build_lfn_entries(name, &short11)?
        } else {
            Vec::new()
        };
        let lfn_count = entries.len();
        let (date, time) = fat_now();

        // A new directory owns one cluster, pre-filled with "." and "..".
        let mut dir_cluster = 0u32;
        if is_dir {
            let c = self.fs.allocate_cluster().ok_or(ENOSPC)?;
            let cs = self.fs.cluster_size();
            let mut buf = vec![0u8; cs];
            {
                let dot = &mut buf[0..32];
                dot[0..11].copy_from_slice(&DOT_NAME);
                dot[11] = ATTR_DIR;
                dot[22..24].copy_from_slice(&time.to_le_bytes());
                dot[24..26].copy_from_slice(&date.to_le_bytes());
                set_start(dot, c);
            }
            {
                // The parent's own cluster value: 0 for the FAT12/16 root,
                // root_cluster for the FAT32 root (Linux stores i_logstart).
                let parent = self.first_cluster;
                let dd = &mut buf[32..64];
                dd[0..11].copy_from_slice(&DOTDOT_NAME);
                dd[11] = ATTR_DIR;
                dd[22..24].copy_from_slice(&time.to_le_bytes());
                dd[24..26].copy_from_slice(&date.to_le_bytes());
                set_start(dd, parent);
            }
            if self.fs.write_cluster(c, &buf).is_err() {
                self.fs.free_chain(c);
                return Err(EIO);
            }
            dir_cluster = c;
        }

        let mut short_entry = [0u8; 32];
        short_entry[0..11].copy_from_slice(&short11);
        short_entry[11] = if is_dir { ATTR_DIR } else { ATTR_ARCHIVE };
        short_entry[12] = if short.needs_lfn { 0 } else { short.nt };
        short_entry[13] = 0;
        short_entry[14..16].copy_from_slice(&time.to_le_bytes());
        short_entry[16..18].copy_from_slice(&date.to_le_bytes());
        short_entry[18..20].copy_from_slice(&date.to_le_bytes());
        short_entry[22..24].copy_from_slice(&time.to_le_bytes());
        short_entry[24..26].copy_from_slice(&date.to_le_bytes());
        set_start(&mut short_entry, dir_cluster);
        entries.push(short_entry);

        let start = match self.fs.dir_insert(&mut img, &entries) {
            Ok(s) => s,
            Err(e) => {
                if dir_cluster >= 2 {
                    self.fs.free_chain(dir_cluster);
                }
                return Err(e);
            }
        };
        let short_slot = start + lfn_count;
        self.fs.mark_dirty();
        if let Err(e) = self.fs.flush_dir_image(&img) {
            self.fs.mark_deleted(&mut img, start, entries.len());
            let _ = self.fs.flush_dir_image(&img);
            if dir_cluster >= 2 {
                self.fs.free_chain(dir_cluster);
            }
            return Err(e);
        }
        self.fs.update_fsinfo();
        let (sec, off) = self.fs.slot_location(&img, short_slot).ok_or(EIO)?;
        if is_dir {
            Ok(Arc::new(VfatDir {
                fs: self.fs.clone(),
                mount_gen: self.fs.mount_gen,
                first_cluster: dir_cluster,
                is_root: false,
                parent_cluster: AtomicU32::new(self.first_cluster),
                entry_sector: AtomicU64::new(sec),
                entry_offset: AtomicUsize::new(off),
                attr: ATTR_DIR,
            }))
        } else {
            Ok(Arc::new(VfatFile {
                fs: self.fs.clone(),
                mount_gen: self.fs.mount_gen,
                first_cluster: AtomicU32::new(0),
                parent_cluster: AtomicU32::new(self.first_cluster),
                size: AtomicUsize::new(0),
                entry_sector: AtomicU64::new(sec),
                entry_offset: AtomicUsize::new(off),
                attr: ATTR_ARCHIVE,
            }))
        }
    }
    fn truncate(&self, _: usize) -> Result<(), u64> {
        Err(EISDIR)
    }
    fn stat(&self) -> Stat {
        // `stat` has no errno channel: a stale node reports an empty Stat
        // (mode 0, nlink 0) rather than metadata from a chain it no longer
        // owns. Callers that need the error use a fallible operation.
        if self.check_live().is_err() {
            return Stat::default();
        }
        let mut st = Stat::default();
        st.st_mode = VfatFs::dir_mode(self.attr);
        st.st_nlink = 2;
        st.st_blksize = self.fs.cluster_size() as i64;
        st.st_dev = self.fs.dev_id;
        if self.is_root {
            st.st_ino = 1;
            // The FAT root inode's timestamps are always 0 (Linux
            // fat_truncate_time skips MSDOS_ROOT_INO).
        } else {
            let sec = self.entry_sector.load(Ordering::SeqCst);
            let off = self.entry_offset.load(Ordering::SeqCst);
            if let Some(e) = self.fs.read_entry(sec, off) {
                st.st_mode = VfatFs::dir_mode(e[11]);
                st.st_atime = fat_to_unix(u16::from_le_bytes([e[18], e[19]]), 0) as u64;
                st.st_mtime = fat_to_unix(
                    u16::from_le_bytes([e[24], e[25]]),
                    u16::from_le_bytes([e[22], e[23]]),
                ) as u64;
                st.st_ctime = fat_to_unix(
                    u16::from_le_bytes([e[16], e[17]]),
                    u16::from_le_bytes([e[14], e[15]]),
                ) as u64;
            }
            // (sector, offset) names one directory slot exactly (offset is
            // < 512), so it is unique across the volume on its own. The old
            // parent<<32|offset packing collided for two entries at the same
            // within-sector offset in different sectors of one directory --
            // the (st_dev, st_ino) alias the per-mount dev_id above exists to
            // prevent (glibc's loader dedups loaded objects on the pair).
            st.st_ino = (sec << 9) | off as u64;
        }
        // nlink = 2 + subdirectories; blocks = the directory's own chain.
        if let Ok(img) = self.fs.read_dir_image(self.first_cluster) {
            let subdirs = parse_entries(&img)
                .into_iter()
                .filter(|e| e.attr & ATTR_DIR != 0 && e.name != "." && e.name != "..")
                .count() as u64;
            st.st_nlink = 2 + subdirs;
            st.st_blocks = (img.chain.len() * self.fs.cluster_size() / 512) as i64;
        }
        st
    }
    fn is_dir(&self) -> bool {
        true
    }
    fn size(&self) -> usize {
        0
    }
    fn list_dir(&self) -> Result<Vec<(String, bool)>, u64> {
        self.check_live()?;
        let img = self.fs.read_dir_image(self.first_cluster)?;
        Ok(parse_entries(&img)
            .into_iter()
            .map(|e| (e.name, e.attr & ATTR_DIR != 0))
            .collect())
    }
    /// The FAT attribute byte is the type: directories have ATTR_DIR, every
    /// other live entry is a regular file (FAT has no symlinks/devices; the
    /// volume label is already skipped by `parse_entries`). Overriding the
    /// trait's default matters twice: the default resolves each entry with
    /// `lookup`, and every VFAT lookup re-reads the whole directory cluster
    /// chain from disk (O(n^2) sectors for one getdents), and for an entry
    /// whose lookup fails it can only report DT_UNKNOWN.
    fn list_dir_types(&self) -> Result<Vec<(String, u8)>, u64> {
        self.check_live()?;
        let img = self.fs.read_dir_image(self.first_cluster)?;
        Ok(parse_entries(&img)
            .into_iter()
            .map(|e| {
                let dt = if e.attr & ATTR_DIR != 0 {
                    crate::fs::dirent::DT_DIR
                } else {
                    crate::fs::dirent::DT_REG
                };
                (e.name, dt)
            })
            .collect())
    }
    fn unlink(&self, name: &str) -> Result<(), u64> {
        self.check_live()?;
        self.fs.writable()?;
        if name.is_empty() || name == "." || name == ".." {
            return Err(EINVAL);
        }
        let mut img = self.fs.read_dir_image(self.first_cluster)?;
        let e = find_entry(&img, name).ok_or(ENOENT)?;
        if e.attr & ATTR_DIR != 0 && !self.fs.dir_is_empty(e.first_cluster)? {
            return Err(ENOTEMPTY);
        }
        // Remove the entry first, then release its chain: a failed flush must
        // not leave a live entry pointing at freed clusters.
        self.fs.mark_deleted(&mut img, e.first_slot, e.slot_count);
        self.fs.mark_dirty();
        self.fs.flush_dir_image(&img)?;
        if e.first_cluster >= 2 {
            self.fs.free_chain(e.first_cluster);
        }
        self.fs.update_fsinfo();
        Ok(())
    }
    fn rename(&self, new_name: &str) -> Result<(), u64> {
        self.rename_with_target_parent(new_name, None)
    }
    fn rename_with_target_parent(
        &self,
        new_name: &str,
        target_parent_cluster: Option<u32>,
    ) -> Result<(), u64> {
        self.check_live()?;
        if self.is_root {
            return Err(EBUSY);
        }
        let leaf = new_name
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or(new_name);
        let dst = target_parent_cluster.unwrap_or(self.parent_cluster.load(Ordering::SeqCst));
        let (sec, off) = self.fs.rename_entry(
            self.parent_cluster.load(Ordering::SeqCst),
            self_name_at(
                &self.fs,
                self.entry_sector.load(Ordering::SeqCst),
                self.entry_offset.load(Ordering::SeqCst),
            )
            .as_str(),
            dst,
            leaf,
        )?;
        self.entry_sector.store(sec, Ordering::SeqCst);
        self.entry_offset.store(off, Ordering::SeqCst);
        self.parent_cluster.store(dst, Ordering::SeqCst);
        Ok(())
    }
    fn link(&self, _n: &str, _t: Arc<dyn FileNode>) -> Result<(), u64> {
        Err(EPERM)
    }
    fn symlink(&self, _n: &str, _t: &str) -> Result<Arc<dyn FileNode>, u64> {
        // FAT has no symlinks; Linux's VFS returns EPERM with no ->symlink op.
        Err(EPERM)
    }
    fn chmod(&self, mode: u32) -> Result<(), u64> {
        // FAT has no permission bits; Linux's fat_setattr accepts a mode
        // within FAT_VALID_MODE as a silent no-op and returns EPERM otherwise.
        if mode & !0o777 != 0 {
            return Err(EPERM);
        }
        Ok(())
    }
    fn chown(&self, uid: u32, gid: u32) -> Result<(), u64> {
        // The mount owner is root; only "no change" (-1) or 0 is accepted.
        if (uid != u32::MAX && uid != 0) || (gid != u32::MAX && gid != 0) {
            return Err(EPERM);
        }
        Ok(())
    }
    fn set_times(&self, atime: Option<(i64, u32)>, mtime: Option<(i64, u32)>) -> Result<(), u64> {
        self.check_live()?;
        if self.is_root {
            return Ok(());
        }
        let sec = self.entry_sector.load(Ordering::SeqCst);
        let off = self.entry_offset.load(Ordering::SeqCst);
        self.fs.mark_dirty();
        self.fs.update_entry(sec, off, |e| {
            if let Some((s, _)) = mtime {
                let (d, t) = unix_to_fat(s);
                e[22..24].copy_from_slice(&t.to_le_bytes());
                e[24..26].copy_from_slice(&d.to_le_bytes());
            }
            if let Some((s, _)) = atime {
                let (d, _) = unix_to_fat(s);
                e[18..20].copy_from_slice(&d.to_le_bytes());
            }
        })
    }
    fn read_link(&self) -> Result<String, u64> {
        Err(EINVAL)
    }
    fn cache_id(&self) -> u64 {
        0
    }
    fn vfat_dir_cluster(&self) -> Option<u32> {
        Some(self.first_cluster)
    }
    fn vfat_fs_ptr(&self) -> u64 {
        Arc::as_ptr(&self.fs) as u64
    }
}

/// The name of the entry at a physical location (short name form).
fn self_name_at(fs: &VfatFs, sector: u64, offset: usize) -> String {
    match fs.read_entry(sector, offset) {
        Some(e) => short_entry_name(&e),
        None => String::new(),
    }
}

impl FileNode for VfatFile {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize, u64> {
        self.check_live()?;
        let size = self.size.load(Ordering::SeqCst);
        if offset >= size || buf.is_empty() {
            return Ok(0);
        }
        let want = (size - offset).min(buf.len());
        let cs = self.fs.cluster_size();
        let mut cluster = self.first_cluster.load(Ordering::SeqCst);
        // Skip the whole clusters that end before `offset`.
        let mut data_off = 0usize;
        while data_off + cs <= offset {
            let n = self.fs.fat_entry(cluster);
            if self.fs.is_end(n) || n < 2 || n == cluster {
                return Ok(0);
            }
            cluster = n;
            data_off += cs;
        }
        let mut done = 0usize;
        while done < want && cluster >= 2 {
            let mut data = vec![0u8; cs];
            if self.fs.read_cluster(cluster, &mut data).is_err() {
                break;
            }
            let start = offset.saturating_sub(data_off).min(cs);
            let end = (offset + want - data_off).min(cs).max(start);
            let chunk = end - start;
            if chunk > 0 {
                buf[done..done + chunk].copy_from_slice(&data[start..start + chunk]);
                done += chunk;
            }
            data_off += cs;
            let n = self.fs.fat_entry(cluster);
            if self.fs.is_end(n) || n < 2 || n == cluster {
                break;
            }
            cluster = n;
        }
        Ok(done)
    }
    fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize, u64> {
        self.check_live()?;
        self.fs.write_wrap(self, offset, buf)
    }
    fn lookup(&self, _: &str) -> Result<Arc<dyn FileNode>, u64> {
        Err(ENOTDIR)
    }
    fn create(
        &self,
        _n: &str,
        _i: bool,
        _m: u32,
        _u: u32,
        _g: u32,
    ) -> Result<Arc<dyn FileNode>, u64> {
        Err(ENOTDIR)
    }
    fn truncate(&self, size: usize) -> Result<(), u64> {
        self.check_live()?;
        self.fs.truncate_wrap(self, size)
    }
    fn stat(&self) -> Stat {
        // No errno channel here (see VfatDir::stat): a stale node reports an
        // empty Stat instead of metadata from a chain it no longer owns.
        if self.check_live().is_err() {
            return Stat::default();
        }
        let mut st = Stat::default();
        st.st_mode = VfatFs::file_mode(self.attr);
        st.st_nlink = 1;
        st.st_size = self.size.load(Ordering::SeqCst) as i64;
        st.st_blksize = self.fs.cluster_size() as i64;
        st.st_dev = self.fs.dev_id;
        let sec = self.entry_sector.load(Ordering::SeqCst);
        let off = self.entry_offset.load(Ordering::SeqCst);
        // Same slot identity as VfatDir::stat: (sector, offset) is unique
        // across the volume, so (st_dev, st_ino) is unique by construction.
        st.st_ino = (sec << 9) | off as u64;
        if let Some(e) = self.fs.read_entry(sec, off) {
            st.st_mode = VfatFs::file_mode(e[11]);
            st.st_atime = fat_to_unix(u16::from_le_bytes([e[18], e[19]]), 0) as u64;
            st.st_mtime = fat_to_unix(
                u16::from_le_bytes([e[24], e[25]]),
                u16::from_le_bytes([e[22], e[23]]),
            ) as u64;
            st.st_ctime = fat_to_unix(
                u16::from_le_bytes([e[16], e[17]]),
                u16::from_le_bytes([e[14], e[15]]),
            ) as u64;
        }
        let chain = self.fs.chain_of(self.first_cluster.load(Ordering::SeqCst));
        st.st_blocks = (chain.len() * self.fs.cluster_size() / 512) as i64;
        st
    }
    fn is_dir(&self) -> bool {
        false
    }
    fn size(&self) -> usize {
        self.size.load(Ordering::SeqCst)
    }
    fn list_dir(&self) -> Result<Vec<(String, bool)>, u64> {
        Err(ENOTDIR)
    }
    fn unlink(&self, _: &str) -> Result<(), u64> {
        Err(ENOTDIR)
    }
    fn rename(&self, new_name: &str) -> Result<(), u64> {
        self.rename_with_target_parent(new_name, None)
    }
    fn rename_with_target_parent(
        &self,
        new_name: &str,
        target_parent_cluster: Option<u32>,
    ) -> Result<(), u64> {
        self.check_live()?;
        let leaf = new_name
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or(new_name);
        let dst = target_parent_cluster.unwrap_or(self.parent_cluster.load(Ordering::SeqCst));
        let src = self_name_at(
            &self.fs,
            self.entry_sector.load(Ordering::SeqCst),
            self.entry_offset.load(Ordering::SeqCst),
        );
        if src.is_empty() {
            return Err(ENOENT);
        }
        let (sec, off) =
            self.fs
                .rename_entry(self.parent_cluster.load(Ordering::SeqCst), &src, dst, leaf)?;
        self.entry_sector.store(sec, Ordering::SeqCst);
        self.entry_offset.store(off, Ordering::SeqCst);
        self.parent_cluster.store(dst, Ordering::SeqCst);
        Ok(())
    }
    fn link(&self, _n: &str, _t: Arc<dyn FileNode>) -> Result<(), u64> {
        Err(EPERM)
    }
    fn symlink(&self, _n: &str, _t: &str) -> Result<Arc<dyn FileNode>, u64> {
        // FAT has no symlinks; Linux's VFS returns EPERM with no ->symlink op.
        Err(EPERM)
    }
    fn chmod(&self, mode: u32) -> Result<(), u64> {
        if mode & !0o777 != 0 {
            return Err(EPERM);
        }
        Ok(())
    }
    fn chown(&self, uid: u32, gid: u32) -> Result<(), u64> {
        if (uid != u32::MAX && uid != 0) || (gid != u32::MAX && gid != 0) {
            return Err(EPERM);
        }
        Ok(())
    }
    fn set_times(&self, atime: Option<(i64, u32)>, mtime: Option<(i64, u32)>) -> Result<(), u64> {
        self.check_live()?;
        let sec = self.entry_sector.load(Ordering::SeqCst);
        let off = self.entry_offset.load(Ordering::SeqCst);
        self.fs.mark_dirty();
        self.fs.update_entry(sec, off, |e| {
            if let Some((s, _)) = mtime {
                let (d, t) = unix_to_fat(s);
                e[22..24].copy_from_slice(&t.to_le_bytes());
                e[24..26].copy_from_slice(&d.to_le_bytes());
            }
            if let Some((s, _)) = atime {
                let (d, _) = unix_to_fat(s);
                e[18..20].copy_from_slice(&d.to_le_bytes());
            }
        })
    }
    fn read_link(&self) -> Result<String, u64> {
        Err(EINVAL)
    }
    fn cache_id(&self) -> u64 {
        0
    }
    fn vfat_dir_cluster(&self) -> Option<u32> {
        Some(self.parent_cluster.load(Ordering::SeqCst))
    }
    fn vfat_fs_ptr(&self) -> u64 {
        Arc::as_ptr(&self.fs) as u64
    }
}

// ── Filesystem registration ────────────────────────────────────────────────

pub struct VfatFilesystem;

impl Filesystem for VfatFilesystem {
    fn name(&self) -> &'static str {
        "vfat"
    }
    fn mount(&self, source: MountSource, flags: u64) -> Result<Arc<dyn FileNode>, u64> {
        let ro_flag = flags & crate::fs::mount::MS_RDONLY != 0;
        let (reader, read_only, backing): (Arc<dyn SectorReader>, bool, BackingId) = match source {
            MountSource::Block => (
                Arc::new(crate::fs::reader::GlobalReader),
                ro_flag,
                BackingId::BLOCK,
            ),
            MountSource::File(node) => {
                let size = node.size() as u64;
                let backing = BackingId::file(&node);
                // FileReader writes through to the backing file (see
                // fs/reader.rs), so a loopback-file mount honors the
                // caller's MS_RDONLY flag exactly like a block-device
                // mount instead of forcing read-only.
                (
                    Arc::new(crate::fs::reader::FileReader::new(node, size)),
                    ro_flag,
                    backing,
                )
            }
            _ => return Err(EINVAL),
        };
        // Only after the image proved mountable: a failed mount must not
        // invalidate the instance that is already mounted.
        let fs = VfatFs::open(reader).ok_or(EINVAL)?.with_read_only(read_only);
        let (mount_gen, live_gen) = register_mount(backing);
        let fs = Arc::new(fs.with_mount_identity(mount_gen, live_gen));
        *crate::fs::MOUNTED_VFAT.lock() = Some(fs.clone());
        Ok(Arc::new(VfatDir::root(fs)))
    }
}

pub fn register() {
    let mut fs = crate::fs::mount::FILESYSTEMS.lock();
    if !fs.iter().any(|f| f.name() == "vfat") {
        fs.push(Box::new(VfatFilesystem));
    }
}

// ── File data path ─────────────────────────────────────────────────────────

impl VfatFs {
    /// Write `buf` at `offset`, extending the chain and zero-filling any hole
    /// (Linux's buffered write over a FAT block allocation).
    pub fn write_wrap(&self, file: &VfatFile, offset: usize, buf: &[u8]) -> Result<usize, u64> {
        self.writable()?;
        if file.attr & ATTR_RO != 0 {
            return Err(EACCES);
        }
        if buf.is_empty() {
            return Ok(0);
        }
        let target_end = offset.checked_add(buf.len()).ok_or(EFBIG)?;
        if target_end > u32::MAX as usize {
            return Err(EFBIG);
        }
        let cs = self.cluster_size();
        let old_size = file.size.load(Ordering::SeqCst);
        let needed = (target_end.max(old_size) + cs - 1) / cs;
        let first = file.first_cluster.load(Ordering::SeqCst);
        let chain = self.ensure_chain(first, needed)?;
        let new_first = if first >= 2 { first } else { chain[0] };
        file.first_cluster.store(new_first, Ordering::SeqCst);

        // One read-modify-write per touched cluster: zero the hole from
        // old_size to offset, then lay the payload over it. The first
        // touched cluster is the one containing the earlier of `offset`
        // and the old EOF (a write fully inside the file touches only the
        // clusters the payload covers).
        let write_last = (target_end + cs - 1) / cs;
        let mut idx = old_size.min(offset) / cs;
        while idx < write_last && idx < chain.len() {
            let cstart = idx * cs;
            let cend = cstart + cs;
            let mut data = vec![0u8; cs];
            if self.read_cluster(chain[idx], &mut data).is_err() {
                return Err(EIO);
            }
            let zlo = old_size.max(cstart);
            let zhi = offset.min(cend);
            if zhi > zlo {
                data[zlo - cstart..zhi - cstart].fill(0);
            }
            let wlo = offset.max(cstart);
            let whi = target_end.min(cend);
            if whi > wlo {
                let src = wlo - offset;
                data[wlo - cstart..whi - cstart].copy_from_slice(&buf[src..src + (whi - wlo)]);
            }
            if self.write_cluster(chain[idx], &data).is_err() {
                return Err(EIO);
            }
            idx += 1;
        }

        let new_size = target_end.max(old_size);
        file.size.store(new_size, Ordering::SeqCst);
        self.mark_dirty();
        let sec = file.entry_sector.load(Ordering::SeqCst);
        let off = file.entry_offset.load(Ordering::SeqCst);
        let (date, time) = fat_now();
        let _ = self.update_entry(sec, off, |e| {
            set_start(e, new_first);
            e[28..32].copy_from_slice(&(new_size as u32).to_le_bytes());
            e[22..24].copy_from_slice(&time.to_le_bytes());
            e[24..26].copy_from_slice(&date.to_le_bytes());
            e[18..20].copy_from_slice(&date.to_le_bytes());
        });
        self.update_fsinfo();
        Ok(buf.len())
    }

    /// Shrink or grow a file (ftruncate). Growing allocates and zero-fills,
    /// exactly like `fat_cont_expand`; shrinking frees the tail chain and
    /// zeroes the tail of the last kept cluster.
    pub fn truncate_wrap(&self, file: &VfatFile, new_size: usize) -> Result<(), u64> {
        self.writable()?;
        if file.attr & ATTR_RO != 0 {
            return Err(EACCES);
        }
        if new_size > u32::MAX as usize {
            return Err(EFBIG);
        }
        let cs = self.cluster_size();
        let old_size = file.size.load(Ordering::SeqCst);
        if new_size == old_size {
            return Ok(());
        }
        let first = file.first_cluster.load(Ordering::SeqCst);
        let new_first;
        if new_size > old_size {
            let needed = (new_size + cs - 1) / cs;
            let chain = self.ensure_chain(first, needed)?;
            new_first = if first >= 2 { first } else { chain[0] };
            // Zero from the old EOF to the new one.
            let mut idx = old_size / cs;
            let last = (new_size + cs - 1) / cs;
            while idx < last && idx < chain.len() {
                let cstart = idx * cs;
                let cend = cstart + cs;
                let zlo = old_size.max(cstart);
                let zhi = new_size.min(cend);
                if zhi > zlo {
                    let mut data = vec![0u8; cs];
                    if self.read_cluster(chain[idx], &mut data).is_err() {
                        return Err(EIO);
                    }
                    data[zlo - cstart..zhi - cstart].fill(0);
                    if self.write_cluster(chain[idx], &data).is_err() {
                        return Err(EIO);
                    }
                }
                idx += 1;
            }
        } else {
            let needed = (new_size + cs - 1) / cs;
            let chain = self.chain_of(first);
            new_first = self.trim_chain(first, needed)?;
            // Zero the tail of the last kept cluster so a later extend reads
            // zeros, not stale bytes. Both the read and the write must surface
            // their failure: swallowing them would report a successful
            // truncate over a cluster whose tail still holds old data.
            if new_size % cs != 0 && needed > 0 {
                if let Some(&last) = chain.get(needed - 1) {
                    let mut data = vec![0u8; cs];
                    self.read_cluster(last, &mut data).map_err(|_| EIO)?;
                    data[new_size % cs..].fill(0);
                    self.write_cluster(last, &data).map_err(|_| EIO)?;
                }
            }
        }
        file.first_cluster.store(new_first, Ordering::SeqCst);
        file.size.store(new_size, Ordering::SeqCst);
        self.mark_dirty();
        let sec = file.entry_sector.load(Ordering::SeqCst);
        let off = file.entry_offset.load(Ordering::SeqCst);
        let (date, time) = fat_now();
        // The directory entry carries the size/start every later lookup
        // reads: a failed update must not be reported as a successful
        // truncate (update_entry is Ok when the entry was removed while the
        // node stayed open -- Linux keeps that inode alive, FAT has nothing
        // to update then).
        self.update_entry(sec, off, |e| {
            set_start(e, new_first);
            e[28..32].copy_from_slice(&(new_size as u32).to_le_bytes());
            e[22..24].copy_from_slice(&time.to_le_bytes());
            e[24..26].copy_from_slice(&date.to_le_bytes());
            e[18..20].copy_from_slice(&date.to_le_bytes());
        })?;
        self.update_fsinfo();
        Ok(())
    }
}
