//! In-memory filesystem mounted at /tmp. Backs XDG_RUNTIME_DIR and the
//! Wayland socket for userspace compositors.
//!
//! Supports regular files, directories, symlinks, and device nodes.

use crate::sync::spinlock::{RawSpinLock, SpinLock};
use crate::syscalls::Stat;
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use crate::fs::vfs::{next_fs_dev, FileNode};
use crate::memory::dsocache;
use shared::boot::boot_info::HHDM_BASE;

pub struct TmpFsNode {
    /// Preemptible lock (`RawSpinLock`, not `SpinLock`): `read_at`, `write_at`,
    /// and `zero_cached_range` acquire `DSO_CACHE` (a preemptible `RawSpinLock`)
    /// while holding this lock. Holding a `cli()`-masking `SpinLock` across a
    /// `RawSpinLock` acquire deadlocks the CPU when another thread on the same
    /// CPU was preempted while holding `DSO_CACHE` (seen live in Fedora
    /// Chromium `fprobe_mp1`: `tmpfs::write_at` spun with `IF=0` on
    /// `dsocache.rs:106` while `tid=30` sat runnable in `RQ3` holding
    /// `dsocache.rs:85`).
    inner: Arc<RawSpinLock<TmpInner>>,
    /// A stable identity for the DSO cache.
    ///
    /// It used to be the address of `inner`, which is a heap pointer: when a
    /// file is closed that address is freed and the *next* allocation of the
    /// same size lands there, so two different files shared one cache id. The
    /// cache is keyed by (id, page offset), so the second file was served the
    /// first file's pages -- zeros whenever the original page was a hole,
    /// which is the common case for a file that was only partly written.
    ///
    /// Anything mapped from a tmpfs (a library under /tmp, a shm object) is
    /// then parsed from another file's bytes. An identity from a counter is
    /// never reused, so the cache cannot confuse two files.
    cache_id: u64,
    /// Device id of the tmpfs instance this node belongs to (`st_dev`).
    ///
    /// A mount root (or any standalone tmpfs node: memfd, shm object) takes
    /// a fresh id from `vfs::next_fs_dev()`; children inherit their parent's
    /// id at creation (`create`/`resolve`/`symlink`/`create_fifo`). `link`
    /// keeps the target's id: a hardlink is another name for the same inode,
    /// so `(st_dev, st_ino)` must not depend on which name reached it.
    ///
    /// Together with the never-reused `cache_id` this makes `(dev, ino)`
    /// unique across mounts. glibc's loader dedups loaded objects on that
    /// pair, so two tmpfs mounts -- or a tmpfs file and an ext4 file that
    /// happens to share an inode number -- must not alias.
    dev_id: u64,
    /// Weak self-reference, registered once wrapped in Arc; lets
    /// link() recover the concrete node from a trait object.
    me: SpinLock<Option<Weak<TmpFsNode>>>,
}

fn next_cache_id() -> u64 {
    crate::fs::vfs::standalone_dso_id()
}

/// Current wall-clock time as `(sec, nsec)` since the epoch.
///
/// This is the kernel's single realtime source (`time.rs`: the CMOS RTC base
/// advanced by the tick clock), the same one ext4 stamps inodes with
/// (`ext4::current_time_sec`) and `utimensat` resolves `UTIME_NOW` against
/// (`fsio::resolve_utime`). Lock-free (atomics only), so it is safe to call
/// while a tmpfs node lock is held.
fn now() -> (i64, u32) {
    let ns = crate::time::realtime_nanos();
    (ns.div_euclid(1_000_000_000), ns.rem_euclid(1_000_000_000) as u32)
}

/// Sparse page-granular backing: `ftruncate` only records the logical size
/// (real tmpfs semantics). Pages are allocated on first write, so a 3.75 MiB
/// wl_shm pool with a few KB touched costs a few KB of kernel heap, not the
/// full size. Previously this was a dense `Vec<u8>` and every pool truncate
/// ate ~3.75 MiB of the fixed 256 MiB heap → OOM after ~68 pools.
const TMPFS_PAGE: usize = 4096;

/// Device node types supported by tmpfs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DevKind {
    Null,
    Zero,
    Full,
    Random,
    Urandom,
    Tty,
}

/// The type of a tmpfs node.
#[derive(Clone, Debug)]
enum TmpNodeType {
    Dir,
    File,
    Symlink(String),
    Device(DevKind),
    /// Named pipe: a persistent FIFO inode. Opening it hands out a
    /// `VNode::Pipe` endpoint keyed by this inode's cache_id (fs/vfs.rs
    /// FIFO_PIPES); the inode itself keeps only mode/owner/time.
    Fifo,
}

struct TmpInner {
    node_type: TmpNodeType,
    size: usize,
    pages: BTreeMap<u64, Box<[u8; TMPFS_PAGE]>>,
    children: BTreeMap<String, Arc<TmpFsNode>>,
    /// The directory containing this node (its own `children` map holds this
    /// node under `name`). `None` for the tmpfs root.
    parent: Option<Weak<TmpFsNode>>,
    /// This node's entry name within its parent's `children` map.
    name: String,
    /// Permission bits, as `chmod` sets them.
    mode: u32,
    /// memfd seals (F_SEAL_*), enforced in truncate/write_at.
    seals: u32,
    /// Whether F_ADD_SEALS may add seals (memfd without
    /// MFD_ALLOW_SEALING starts sealed with F_SEAL_SEAL).
    sealable: bool,
    /// Owner, as `chown` sets them.
    uid: u32,
    gid: u32,
    /// Access/modification/change times (sec, nsec). `utimensat` writes
    /// atime/mtime; the kernel stamps them on every data or metadata
    /// mutation below (`now()` is the same realtime source as ext4's).
    atime_sec: i64,
    atime_nsec: u32,
    mtime_sec: i64,
    mtime_nsec: u32,
    ctime_sec: i64,
    ctime_nsec: u32,
}

impl TmpFsNode {
    pub fn new_dir(dev_id: u64, uid: u32, gid: u32, mode: u32) -> Self {
        // Fresh inode: all three timestamps start at creation time (Linux
        // stamps atime/mtime/ctime when the inode is instantiated).
        let (t_sec, t_nsec) = now();
        Self {
            cache_id: next_cache_id(),
            dev_id,
            me: SpinLock::new(None),
            inner: Arc::new(RawSpinLock::new(TmpInner {
                node_type: TmpNodeType::Dir,
                size: 0,
                pages: BTreeMap::new(),
                children: BTreeMap::new(),
                parent: None,
                name: String::new(),
                mode: mode & 0o7777,
                seals: 0,
                sealable: true,
                atime_sec: t_sec,
                atime_nsec: t_nsec,
                mtime_sec: t_sec,
                mtime_nsec: t_nsec,
                ctime_sec: t_sec,
                ctime_nsec: t_nsec,
                uid,
                gid,
            })),
        }
    }

    fn new_file(dev_id: u64, uid: u32, gid: u32, mode: u32) -> Self {
        let (t_sec, t_nsec) = now();
        Self {
            cache_id: next_cache_id(),
            dev_id,
            me: SpinLock::new(None),
            inner: Arc::new(RawSpinLock::new(TmpInner {
                node_type: TmpNodeType::File,
                size: 0,
                pages: BTreeMap::new(),
                children: BTreeMap::new(),
                parent: None,
                name: String::new(),
                mode: mode & 0o7777,
                seals: 0,
                sealable: true,
                atime_sec: t_sec,
                atime_nsec: t_nsec,
                mtime_sec: t_sec,
                mtime_nsec: t_nsec,
                ctime_sec: t_sec,
                ctime_nsec: t_nsec,
                uid,
                gid,
            })),
        }
    }

    pub fn new_symlink(dev_id: u64, uid: u32, gid: u32, mode: u32, target: String) -> Self {
        let target_len = target.len();
        let (t_sec, t_nsec) = now();
        Self {
            cache_id: next_cache_id(),
            dev_id,
            me: SpinLock::new(None),
            inner: Arc::new(RawSpinLock::new(TmpInner {
                node_type: TmpNodeType::Symlink(target),
                size: target_len,
                pages: BTreeMap::new(),
                children: BTreeMap::new(),
                parent: None,
                name: String::new(),
                mode: mode & 0o7777,
                seals: 0,
                sealable: true,
                atime_sec: t_sec,
                atime_nsec: t_nsec,
                mtime_sec: t_sec,
                mtime_nsec: t_nsec,
                ctime_sec: t_sec,
                ctime_nsec: t_nsec,
                uid,
                gid,
            })),
        }
    }

    pub fn new_device(dev_id: u64, uid: u32, gid: u32, mode: u32, kind: DevKind) -> Self {
        let (t_sec, t_nsec) = now();
        Self {
            cache_id: next_cache_id(),
            dev_id,
            me: SpinLock::new(None),
            inner: Arc::new(RawSpinLock::new(TmpInner {
                node_type: TmpNodeType::Device(kind),
                size: 0,
                pages: BTreeMap::new(),
                children: BTreeMap::new(),
                parent: None,
                name: String::new(),
                mode: mode & 0o7777,
                seals: 0,
                sealable: true,
                atime_sec: t_sec,
                atime_nsec: t_nsec,
                mtime_sec: t_sec,
                mtime_nsec: t_nsec,
                ctime_sec: t_sec,
                ctime_nsec: t_nsec,
                uid,
                gid,
            })),
        }
    }

    /// Persistent FIFO inode (mkfifo). Its open endpoints are pipes; see
    /// `TmpNodeType::Fifo`.
    fn new_fifo(dev_id: u64, uid: u32, gid: u32, mode: u32) -> Self {
        let (t_sec, t_nsec) = now();
        Self {
            cache_id: next_cache_id(),
            dev_id,
            me: SpinLock::new(None),
            inner: Arc::new(RawSpinLock::new(TmpInner {
                node_type: TmpNodeType::Fifo,
                size: 0,
                pages: BTreeMap::new(),
                children: BTreeMap::new(),
                parent: None,
                name: String::new(),
                mode: mode & 0o7777,
                seals: 0,
                sealable: true,
                atime_sec: t_sec,
                atime_nsec: t_nsec,
                mtime_sec: t_sec,
                mtime_nsec: t_nsec,
                ctime_sec: t_sec,
                ctime_nsec: t_nsec,
                uid,
                gid,
            })),
        }
    }

    pub fn new_file_node() -> Arc<dyn FileNode> {
        let n = Arc::new(Self::new_file(next_fs_dev(), 0, 0, 0o644));
        register_me(&n);
        n
    }
    pub fn new_dir_node() -> Arc<dyn FileNode> {
        let n = Arc::new(Self::new_dir(next_fs_dev(), 0, 0, 0o755));
        register_me(&n);
        n
    }
}

impl TmpFsNode {
    /// F_ADD_SEALS backing: OR seals into the node (memfd semantics).
    pub fn add_seals(&self, bits: u32) -> Result<(), u64> {
        let mut inner = self.inner.lock();
        if matches!(inner.node_type, TmpNodeType::Dir | TmpNodeType::Device(_) | TmpNodeType::Fifo) {
            return Err(crate::errno::sys::EINVAL);
        }
        if !inner.sealable {
            return Err(crate::errno::sys::EPERM);
        }
        inner.seals |= bits;
        Ok(())
    }

    pub fn seals(&self) -> u32 {
        self.inner.lock().seals
    }

    /// memfd_create without MFD_ALLOW_SEALING: preset F_SEAL_SEAL and
    /// refuse further sealing (Linux semantics).
    pub fn seal_unsealable(&self) {
        let mut inner = self.inner.lock();
        inner.sealable = false;
        inner.seals = 0x1; // F_SEAL_SEAL (0x8 would be F_SEAL_WRITE)
    }
}

fn register_me(node: &Arc<TmpFsNode>) {
    *node.me.lock() = Some(Arc::downgrade(node));
}

static TMPFS_ROOT: SpinLock<Option<Arc<TmpFsNode>>> = SpinLock::new(None);

fn root() -> Arc<TmpFsNode> {
    let mut g = TMPFS_ROOT.lock();
    if let Some(r) = g.as_ref() {
        return r.clone();
    }
    let r = Arc::new(TmpFsNode::new_dir(next_fs_dev(), 0, 0, 0o755));
    register_me(&r);
    *g = Some(r.clone());
    r
}

/// Resolve a cleaned path (no leading slash) under /tmp.
/// Returns the node; `create` controls whether missing files/dirs are made.
/// Symlinks are followed (up to a bounded depth).
pub fn resolve(clean: &str, create_dirs: bool, create_file: bool) -> Option<Arc<dyn FileNode>> {
    resolve_with_depth(clean, create_dirs, create_file, 0)
}

#[allow(unused_assignments)]
fn resolve_with_depth(
    clean: &str,
    create_dirs: bool,
    create_file: bool,
    depth: usize,
) -> Option<Arc<dyn FileNode>> {
    if depth > 40 {
        return None; // symlink loop
    }

    let parts: Vec<&str> = clean.split('/').filter(|c| !c.is_empty()).collect();
    if parts.is_empty() {
        return Some(root());
    }

    let mut current = root();
    for (i, part) in parts.iter().enumerate() {
        let last = i + 1 == parts.len();
        let next = current.inner.lock().children.get(*part).cloned();
        match next {
            Some(n) => {
                // Follow symlinks (bounded depth)
                let symlink_target = {
                    let inner = n.inner.lock();
                    if let TmpNodeType::Symlink(t) = &inner.node_type {
                        Some(t.clone())
                    } else {
                        None
                    }
                };
                if let Some(target) = symlink_target {
                    let rest: String = if last {
                        String::new()
                    } else {
                        let remaining: Vec<&str> = parts[i + 1..].to_vec();
                        remaining.join("/")
                    };
                    let symlink_path = if target.starts_with('/') {
                        format!("{}/{}", target, rest)
                    } else {
                        format!("{}/{}", target, rest)
                    };
                    return resolve_with_depth(&symlink_path, create_dirs, create_file, depth + 1)
                        .map(|n| n as Arc<dyn FileNode>);
                }
                current = n;
            }
            None => {
                if !create_dirs && !create_file {
                    return None;
                }
                // Only auto-create the final component as a file when asked,
                // intermediate components always as dirs.
                if !last || create_dirs {
                    let d = Arc::new(TmpFsNode::new_dir(current.dev_id, 0, 0, 0o755));
                    register_me(&d);
                    {
                        let mut din = d.inner.lock();
                        din.parent = Some(Arc::downgrade(&current));
                        din.name = String::from(*part);
                    }
                    current.inner.lock().children.insert(String::from(*part), d.clone());
                    current = d;
                } else if last && create_file {
                    let f = Arc::new(TmpFsNode::new_file(current.dev_id, 0, 0, 0o644));
                    register_me(&f);
                    {
                        let mut fin = f.inner.lock();
                        fin.parent = Some(Arc::downgrade(&current));
                        fin.name = String::from(*part);
                    }
                    current.inner.lock().children.insert(String::from(*part), f.clone());
                    return Some(f as Arc<dyn FileNode>);
                }
                return None;
            }
        }
    }
    Some(current as Arc<dyn FileNode>)
}

/// Zero the DSO-cached bytes in `[start, end)`.
///
/// `read_at` prefers a cached DSO frame over `inner.pages` and the mmap fault
/// path consults only the cache, so a truncate that rewrote `inner.pages`
/// alone would leave the cache serving bytes the file no longer has. Same
/// lock context as `read_at`/`write_at`: the caller holds the node's `inner`
/// lock and DSO_CACHE is taken inside it (node lock -> DSO_CACHE,
/// AGENTS.md §1). A free function (not a method) so the caller can invoke it
/// while its `inner` guard borrows `self`.
fn zero_cached_range(cache_id: u64, start: usize, end: usize) {
    if end <= start {
        return;
    }
    // Nothing cached in range: skip the page walk (see the ext4 twin,
    // `zero_dso_cache`).
    if dsocache::stats_for_range(cache_id, start as u64, end as u64).nr_cache == 0 {
        return;
    }
    let mut page_byte_off = start & !(TMPFS_PAGE - 1);
    while page_byte_off < end {
        let from = start.max(page_byte_off) - page_byte_off;
        let to = end.min(page_byte_off + TMPFS_PAGE) - page_byte_off;
        if let Some(frame) = dsocache::lookup_and_retain(cache_id, page_byte_off as u64) {
            // SAFETY: `lookup_and_retain` holds one reference on the frame,
            // it is a whole TMPFS_PAGE block reachable through the HHDM
            // direct map, and `[from, to)` lies inside that one page.
            let dst = (frame.0 + HHDM_BASE.0) as *mut u8;
            unsafe {
                core::ptr::write_bytes(dst.add(from), 0, to - from);
            }
            dsocache::release(cache_id, page_byte_off as u64);
        }
        page_byte_off += TMPFS_PAGE;
    }
}

impl FileNode for TmpFsNode {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize, u64> {
        let mut inner = self.inner.lock();
        // Plain atime update on regular-file reads, before the match so the
        // node-type borrow below stays immutable. No relatime/noatime policy
        // is applied (out of scope; documented in
        // artifacts/abi/TMPFS-TIMESTAMPS.md). A zero-length request skips it,
        // like Linux's `skip atime` fast path.
        if !buf.is_empty() && matches!(&inner.node_type, TmpNodeType::File) {
            let (sec, nsec) = now();
            inner.atime_sec = sec;
            inner.atime_nsec = nsec;
        }
        match &inner.node_type {
            TmpNodeType::Dir => Err(0),
            TmpNodeType::Device(DevKind::Null) => Ok(0),
            TmpNodeType::Device(DevKind::Zero) => {
                buf.fill(0);
                Ok(buf.len())
            }
            TmpNodeType::Device(DevKind::Full) => {
                buf.fill(0xff);
                Ok(buf.len())
            }
            TmpNodeType::Device(DevKind::Random) | TmpNodeType::Device(DevKind::Urandom) => {
                // Kernel CSPRNG stream (offset ignored, like Linux urandom).
                let _ = offset;
                crate::arch::x86_64::random::fill_random(buf);
                Ok(buf.len())
            }
            TmpNodeType::Device(DevKind::Tty) => Ok(0),
            TmpNodeType::Symlink(_) => Err(0), // symlinks resolved at lookup
            // A FIFO inode has no data stream of its own: open(2) translates
            // it into a pipe endpoint. Reaching read_at means an O_PATH fd
            // (never translated) -- EINVAL, never a silent EOF.
            TmpNodeType::Fifo => Err(crate::errno::sys::EINVAL),
            TmpNodeType::File => {
                if offset >= inner.size {
                    return Ok(0);
                }
                let n = (inner.size - offset).min(buf.len());
                let mut done = 0;
                while done < n {
                    let pos = offset + done;
                    let page_no = (pos / TMPFS_PAGE) as u64;
                    let page_byte_off = page_no * TMPFS_PAGE as u64;
                    let page_off = pos % TMPFS_PAGE;
                    let chunk = (TMPFS_PAGE - page_off).min(n - done);
                    if let Some(frame) = dsocache::lookup_and_retain(self.cache_id, page_byte_off) {
                        let frame_va = (frame.0 + HHDM_BASE.0) as *const u8;
                        let page_data = unsafe { core::slice::from_raw_parts(frame_va, TMPFS_PAGE) };
                        buf[done..done + chunk].copy_from_slice(&page_data[page_off..page_off + chunk]);
                        dsocache::release(self.cache_id, page_byte_off);
                    } else if let Some(page) = inner.pages.get(&page_no) {
                        buf[done..done + chunk].copy_from_slice(&page[page_off..page_off + chunk]);
                    } else {
                        buf[done..done + chunk].fill(0);
                    }
                    done += chunk;
                }
                Ok(n)
            }
        }
    }

    fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize, u64> {
        let mut inner = self.inner.lock();
        match &mut inner.node_type {
            TmpNodeType::Dir => Err(0),
            TmpNodeType::Device(DevKind::Null) | TmpNodeType::Device(DevKind::Full) => {
                Ok(buf.len()) // /dev/null: swallow writes
            }
            TmpNodeType::Device(DevKind::Zero)
            | TmpNodeType::Device(DevKind::Random)
            | TmpNodeType::Device(DevKind::Urandom)
            | TmpNodeType::Device(DevKind::Tty) => Ok(buf.len()),
            TmpNodeType::Symlink(_) => Err(0),
            // FIFO writes go through the pipe endpoint installed by open(2);
            // an O_PATH fd never has one. EINVAL, not a swallowed success.
            TmpNodeType::Fifo => Err(crate::errno::sys::EINVAL),
            TmpNodeType::File => {
                let end = offset.saturating_add(buf.len());
                if inner.seals & 0x4 != 0 && end > inner.size {
                    // F_SEAL_GROW: extending writes are refused.
                    return Err(crate::errno::sys::EINVAL);
                }
                if end > inner.size {
                    inner.size = end;
                }
                let mut done = 0;
                while done < buf.len() {
                    let pos = offset + done;
                    let page_no = (pos / TMPFS_PAGE) as u64;
                    let page_off = pos % TMPFS_PAGE;
                    let chunk = (TMPFS_PAGE - page_off).min(buf.len() - done);
                    let page = inner.pages.entry(page_no).or_insert_with(|| {
                        alloc::vec![0u8; TMPFS_PAGE]
                            .into_boxed_slice()
                            .try_into()
                            .map_err(|_| ())
                            .unwrap()
                    });
                    page[page_off..page_off + chunk].copy_from_slice(&buf[done..done + chunk]);
                    // read_at prefers a DSO-cached frame over inner.pages; a
                    // plain write that only touched inner.pages would be
                    // invisible to a later read/mmap of the same range
                    // (coherence audit F5). Keep both copies in sync.
                    let page_byte_off = page_no * TMPFS_PAGE as u64;
                    if let Some(frame) = dsocache::lookup_and_retain(self.cache_id, page_byte_off) {
                        // SAFETY: the DSO cache holds one ref on the frame
                        // (just retained), the frame is a whole TMPFS_PAGE
                        // block mapped through the HHDM, and access is
                        // single-threaded under the tmpfs node lock.
                        let frame_va = (frame.0 + HHDM_BASE.0) as *mut u8;
                        let page_data = unsafe {
                            core::slice::from_raw_parts_mut(frame_va, TMPFS_PAGE)
                        };
                        page_data[page_off..page_off + chunk]
                            .copy_from_slice(&buf[done..done + chunk]);
                        dsocache::release(self.cache_id, page_byte_off);
                    }
                    done += chunk;
                }
                if !buf.is_empty() {
                    // A write changes file data (mtime) and inode metadata
                    // (ctime); atime is untouched. POSIX: a zero-length write
                    // has no effect, and refused writes returned above.
                    let (sec, nsec) = now();
                    inner.mtime_sec = sec;
                    inner.mtime_nsec = nsec;
                    inner.ctime_sec = sec;
                    inner.ctime_nsec = nsec;
                }
                Ok(buf.len())
            }
        }
    }

    fn lookup(&self, name: &str) -> Result<Arc<dyn FileNode>, u64> {
        let inner = self.inner.lock();
        inner.children.get(name).map(|n| n.clone() as Arc<dyn FileNode>).ok_or(0)
    }

    fn create(&self, name: &str, is_dir: bool, mode: u32, uid: u32, gid: u32) -> Result<Arc<dyn FileNode>, u64> {
        let mut inner = self.inner.lock();
        if let Some(existing) = inner.children.get(name) {
            if existing.is_dir() == is_dir {
                return Ok(existing.clone());
            }
            return Err(0);
        }
        let node = Arc::new(if is_dir {
            TmpFsNode::new_dir(self.dev_id, uid, gid, mode)
        } else {
            TmpFsNode::new_file(self.dev_id, uid, gid, mode)
        });
        register_me(&node);
        {
            let mut ni = node.inner.lock();
            ni.name = String::from(name);
            ni.parent = self.me.lock().clone();
        }
        inner.children.insert(String::from(name), node.clone());
        // The directory changed: an entry was added (mtime) and its
        // metadata changed (ctime). The new inode got all three at
        // construction.
        let (sec, nsec) = now();
        inner.mtime_sec = sec;
        inner.mtime_nsec = nsec;
        inner.ctime_sec = sec;
        inner.ctime_nsec = nsec;
        Ok(node)
    }

    fn as_any(&self) -> &dyn core::any::Any {
        self
    }

    fn link(&self, name: &str, target: Arc<dyn FileNode>) -> Result<(), u64> {
        // Recover the concrete target node via its parent's children
        // map (the parent Weak upgrade gives us the owning directory).
        let concrete: Arc<TmpFsNode> = {
            let tref = target.as_any().downcast_ref::<TmpFsNode>()
                .ok_or(crate::errno::sys::EINVAL)?;
            if tref.is_dir() {
                return Err(crate::errno::sys::EPERM);
            }
            // Fast path: the node's registered weak self.
            let via_me = tref.me.lock().as_ref().and_then(|w| w.upgrade());
            match via_me {
                Some(c) => c,
                None => {
                    // Fallback: recover via the parent's children map.
                    let (parent_weak, tname) = {
                        let ti = tref.inner.lock();
                        (ti.parent.clone(), ti.name.clone())
                    };
                    let parent = parent_weak
                        .and_then(|w| w.upgrade())
                        .ok_or(crate::errno::sys::EINVAL)?;
                    parent.inner.lock().children.get(&tname).cloned()
                        .ok_or(crate::errno::sys::ENOENT)?
                }
            }
        };
        let mut inner = self.inner.lock();
        if inner.children.contains_key(name) {
            return Err(crate::errno::sys::EEXIST);
        }
        {
            // A new name for the target inode changes its ctime (Linux
            // vfs_link -> inode->i_ctime = current_time). Parent -> child
            // lock order, as in create().
            let mut ti = concrete.inner.lock();
            let (sec, nsec) = now();
            ti.ctime_sec = sec;
            ti.ctime_nsec = nsec;
        }
        inner.children.insert(String::from(name), concrete);
        // The directory gained an entry: mtime + ctime.
        let (sec, nsec) = now();
        inner.mtime_sec = sec;
        inner.mtime_nsec = nsec;
        inner.ctime_sec = sec;
        inner.ctime_nsec = nsec;
        Ok(())
    }

    fn truncate(&self, size: usize) -> Result<(), u64> {
        let mut inner = self.inner.lock();
        if matches!(inner.node_type, TmpNodeType::Dir) {
            return Err(0);
        }
        // A FIFO has no file contents to truncate (Linux ignores O_TRUNC at
        // open, which never reaches here because open translates to a pipe
        // first; ftruncate on a FIFO fd is EINVAL).
        if matches!(inner.node_type, TmpNodeType::Fifo) {
            return Err(crate::errno::sys::EINVAL);
        }
        // memfd seals: SHRINK forbids shrinking, GROW forbids extending.
        if inner.seals & 0x2 != 0 && size < inner.size {
            return Err(crate::errno::sys::EINVAL);
        }
        if inner.seals & 0x4 != 0 && size > inner.size {
            return Err(crate::errno::sys::EINVAL);
        }
        if size < inner.size {
            // Drop fully-truncated pages; zero the tail of a straddled page
            // so bytes past EOF read back as zero after a later extend.
            let old_size = inner.size;
            let keep_pages = size.div_ceil(TMPFS_PAGE) as u64;
            inner.pages.retain(|&k, _| k < keep_pages);
            if size % TMPFS_PAGE != 0 {
                if let Some(page) = inner.pages.get_mut(&(keep_pages - 1)) {
                    page[size % TMPFS_PAGE..].fill(0);
                }
            }
            // The read path prefers a cached DSO frame over inner.pages and
            // the mmap path consults only the cache: zero the truncated tail
            // there too, or it keeps serving bytes past the new EOF.
            zero_cached_range(self.cache_id, size, old_size);
        }
        inner.size = size;
        // Like Linux's do_truncate: a successful truncate -- even to the
        // current size -- updates mtime and ctime; atime is untouched.
        let (sec, nsec) = now();
        inner.mtime_sec = sec;
        inner.mtime_nsec = nsec;
        inner.ctime_sec = sec;
        inner.ctime_nsec = nsec;
        Ok(())
    }

    fn stat(&self) -> Stat {
        let mut st = Stat::default();
        // Phase 1 (self.inner held): scalar fields + parent Weak clone.
        // Subdirectory counting locks children while holding the parent —
        // the only nested order used here (parent -> child).
        let (is_dir, children, parent_weak) = {
            let inner = self.inner.lock();
            st.st_mode = match &inner.node_type {
                TmpNodeType::Dir => 0o40000 | (inner.mode & 0o7777),
                TmpNodeType::File => 0o100000 | (inner.mode & 0o7777),
                TmpNodeType::Symlink(_) => 0o120000 | (inner.mode & 0o7777),
                TmpNodeType::Device(_) => 0o100000 | (inner.mode & 0o7777),
                TmpNodeType::Fifo => 0o010000 | (inner.mode & 0o7777),
            };
            st.st_uid = inner.uid;
            st.st_gid = inner.gid;
            st.st_size = inner.size as i64;
            st.st_blksize = TMPFS_PAGE as i64;
            st.st_atime = inner.atime_sec.max(0) as u64;
            st.st_atime_nsec = inner.atime_nsec as u64;
            st.st_mtime = inner.mtime_sec.max(0) as u64;
            st.st_mtime_nsec = inner.mtime_nsec as u64;
            st.st_ctime = inner.ctime_sec.max(0) as u64;
            st.st_ctime_nsec = inner.ctime_nsec as u64;
            let is_dir = matches!(inner.node_type, TmpNodeType::Dir);
            let children: Vec<Arc<TmpFsNode>> = if is_dir {
                inner.children.values().cloned().collect()
            } else {
                Vec::new()
            };
            (is_dir, children, inner.parent.clone())
        };
        let subdirs = if is_dir {
            children
                .iter()
                .filter(|c| matches!(c.inner.lock().node_type, TmpNodeType::Dir))
                .count() as u64
        } else {
            0
        };
        // Identity: the DSO cache_id is a never-reused counter (see the
        // field doc), which is exactly st_ino semantics for tmpfs. It was
        // previously left 0, which also broke hardlink identity checks.
        st.st_ino = self.cache_id;
        // Per-instance device id: each mount (and each standalone memfd/shm
        // node) took its own id from vfs::next_fs_dev at creation, and every
        // child inherited it (see the field doc). Paired with the globally
        // unique st_ino above, (dev, ino) cannot alias another file -- which
        // is exactly the pair glibc's loader dedups on.
        st.st_dev = self.dev_id;
        st.st_nlink = if is_dir {
            // Linux directory nlink = 2 + number of subdirectories.
            2 + subdirs
        } else {
            // Non-directories: one per name in the parent pointing at this
            // node (hardlinks share the Arc, hence the cache_id). Computed
            // AFTER dropping self.inner so the parent lock is never taken
            // while holding the child's (lock-order inversion vs. the
            // parent -> child order above). A node with no parent
            // (standalone memfd) has exactly one name.
            match parent_weak.and_then(|w| w.upgrade()) {
                Some(parent) => parent
                    .inner
                    .lock()
                    .children
                    .values()
                    .filter(|c| c.cache_id == self.cache_id)
                    .count()
                    .max(1) as u64,
                None => 1,
            }
        };
        st
    }

    fn chmod(&self, mode: u32) -> Result<(), u64> {
        let mut inner = self.inner.lock();
        inner.mode = mode & 0o7777;
        // Mode change is an inode change (Linux notify_change sets ATTR_CTIME).
        let (sec, nsec) = now();
        inner.ctime_sec = sec;
        inner.ctime_nsec = nsec;
        Ok(())
    }

    fn chown(&self, uid: u32, gid: u32) -> Result<(), u64> {
        let mut inner = self.inner.lock();
        if uid != u32::MAX {
            inner.uid = uid;
        }
        if gid != u32::MAX {
            inner.gid = gid;
        }
        let (sec, nsec) = now();
        inner.ctime_sec = sec;
        inner.ctime_nsec = nsec;
        Ok(())
    }

    fn set_times(&self, atime: Option<(i64, u32)>, mtime: Option<(i64, u32)>) -> Result<(), u64> {
        let mut inner = self.inner.lock();
        if let Some((sec, nsec)) = atime {
            inner.atime_sec = sec;
            inner.atime_nsec = nsec;
        }
        if let Some((sec, nsec)) = mtime {
            inner.mtime_sec = sec;
            inner.mtime_nsec = nsec;
        }
        // Setting times is itself an inode change (Linux utimes_common ->
        // notify_change sets ATTR_CTIME).
        let (sec, nsec) = now();
        inner.ctime_sec = sec;
        inner.ctime_nsec = nsec;
        Ok(())
    }

    fn is_dir(&self) -> bool {
        matches!(self.inner.lock().node_type, TmpNodeType::Dir)
    }

    fn size(&self) -> usize {
        self.inner.lock().size
    }

    fn list_dir(&self) -> Result<Vec<(String, bool)>, u64> {
        let inner = self.inner.lock();
        Ok(inner
            .children
            .iter()
            .map(|(n, f)| (n.clone(), f.is_dir()))
            .collect())
    }

    fn list_dir_types(&self) -> Result<Vec<(String, u8)>, u64> {
        use crate::fs::dirent::{DT_DIR, DT_FIFO, DT_LNK, DT_REG};
        let inner = self.inner.lock();
        Ok(inner
            .children
            .iter()
            .map(|(n, f)| {
                let dt = {
                    let ni = f.inner.lock();
                    match &ni.node_type {
                        TmpNodeType::Dir => DT_DIR,
                        TmpNodeType::Symlink(_) => DT_LNK,
                        TmpNodeType::Fifo => DT_FIFO,
                        _ => DT_REG,
                    }
                };
                (n.clone(), dt)
            })
            .collect())
    }

    fn create_fifo(&self, name: &str, mode: u32, uid: u32, gid: u32) -> Result<Arc<dyn FileNode>, u64> {
        let mut inner = self.inner.lock();
        if !matches!(inner.node_type, TmpNodeType::Dir) {
            return Err(crate::errno::sys::ENOTDIR);
        }
        if inner.children.contains_key(name) {
            return Err(crate::errno::sys::EEXIST);
        }
        let node = Arc::new(TmpFsNode::new_fifo(self.dev_id, uid, gid, mode));
        register_me(&node);
        {
            let mut ni = node.inner.lock();
            ni.name = String::from(name);
            ni.parent = self.me.lock().clone();
        }
        inner.children.insert(String::from(name), node.clone());
        let (sec, nsec) = now();
        inner.mtime_sec = sec;
        inner.mtime_nsec = nsec;
        inner.ctime_sec = sec;
        inner.ctime_nsec = nsec;
        Ok(node)
    }

    fn is_fifo(&self) -> bool {
        matches!(self.inner.lock().node_type, TmpNodeType::Fifo)
    }

    fn unlink(&self, name: &str) -> Result<(), u64> {
        // Remove under the parent lock, then release it before touching the
        // FIFO registry: fifo_forget takes the registry lock, then the pipe
        // buffer lock, then the registry again -- nesting that under a tmpfs
        // node lock would invert against open paths.
        let removed = {
            let mut inner = self.inner.lock();
            if let Some(child) = inner.children.get(name) {
                if child.is_dir() && !child.inner.lock().children.is_empty() {
                    return Err(0); // ENOTEMPTY
                }
            }
            let removed = inner
                .children
                .remove(name)
                .ok_or(crate::errno::sys::ENOENT)?;
            // The directory lost an entry: mtime + ctime.
            let (sec, nsec) = now();
            inner.mtime_sec = sec;
            inner.mtime_nsec = nsec;
            inner.ctime_sec = sec;
            inner.ctime_nsec = nsec;
            removed
        };
        // The removed inode's link count changed: ctime. (It may still be
        // alive through open fds, so stamp the inode itself, not the name.)
        let is_fifo = {
            let mut ri = removed.inner.lock();
            let (sec, nsec) = now();
            ri.ctime_sec = sec;
            ri.ctime_nsec = nsec;
            matches!(ri.node_type, TmpNodeType::Fifo)
        };
        if is_fifo {
            crate::fs::vfs::fifo_forget(removed.cache_id);
        }
        Ok(())
    }

    fn read_link(&self) -> Result<String, u64> {
        let inner = self.inner.lock();
        match &inner.node_type {
            TmpNodeType::Symlink(target) => Ok(target.clone()),
            _ => Err(crate::errno::sys::EINVAL),
        }
    }

    fn symlink(&self, name: &str, target: &str) -> Result<Arc<dyn FileNode>, u64> {
        let mut inner = self.inner.lock();
        if inner.children.contains_key(name) {
            return Err(crate::errno::sys::EEXIST);
        }
        let node = Arc::new(TmpFsNode::new_symlink(self.dev_id, 0, 0, 0o777, String::from(target)));
        register_me(&node);
        {
            let mut ni = node.inner.lock();
            ni.name = String::from(name);
            ni.parent = self.me.lock().clone();
        }
        inner.children.insert(String::from(name), node.clone());
        let (sec, nsec) = now();
        inner.mtime_sec = sec;
        inner.mtime_nsec = nsec;
        inner.ctime_sec = sec;
        inner.ctime_nsec = nsec;
        Ok(node)
    }

    fn rename_child(&self, old_name: &str, new_name: &str) -> Result<(), u64> {
        if old_name.is_empty() || new_name.is_empty() {
            return Err(crate::errno::sys::EINVAL);
        }
        let mut pinner = self.inner.lock();
        let arc = pinner
            .children
            .remove(old_name)
            .ok_or(crate::errno::sys::ENOENT)?;
        {
            let mut ci = arc.inner.lock();
            ci.name = String::from(new_name);
            // Renaming a name of this inode changes its ctime.
            let (sec, nsec) = now();
            ci.ctime_sec = sec;
            ci.ctime_nsec = nsec;
        }
        pinner.children.insert(String::from(new_name), arc);
        // The directory's entries changed: mtime + ctime.
        let (sec, nsec) = now();
        pinner.mtime_sec = sec;
        pinner.mtime_nsec = nsec;
        pinner.ctime_sec = sec;
        pinner.ctime_nsec = nsec;
        Ok(())
    }

    fn rename(&self, new_name: &str) -> Result<(), u64> {
        // `new_name` is the full target path; only the basename matters since
        // the node stays within its own parent directory (same-directory
        // rename, which is the common case).
        let new_base = new_name.rsplit('/').next().unwrap_or(new_name);
        if new_base.is_empty() {
            return Err(crate::errno::sys::EINVAL);
        }
        // Snapshot our current name and parent, then drop our lock before
        // taking the parent's (opposite of the resolve() lock order, so no
        // deadlock).
        let (old_name, parent_opt) = {
            let inner = self.inner.lock();
            (inner.name.clone(), inner.parent.clone())
        };
        let Some(parent) = parent_opt.and_then(|w| w.upgrade()) else {
            return Err(crate::errno::sys::ENOSYS);
        };
        let mut pinner = parent.inner.lock();
        let arc = pinner
            .children
            .remove(&old_name)
            .ok_or(crate::errno::sys::ENOENT)?;
        pinner.children.insert(String::from(new_base), arc);
        {
            let mut si = self.inner.lock();
            si.name = String::from(new_base);
            // Renaming a name of this inode changes its ctime.
            let (sec, nsec) = now();
            si.ctime_sec = sec;
            si.ctime_nsec = nsec;
        }
        // The parent directory's entries changed: mtime + ctime.
        let (sec, nsec) = now();
        pinner.mtime_sec = sec;
        pinner.mtime_nsec = nsec;
        pinner.ctime_sec = sec;
        pinner.ctime_nsec = nsec;
        Ok(())
    }

    fn cache_id(&self) -> u64 {
        self.cache_id
    }
}

// Expose constructors for external use (e.g. mount --dev /dev)
pub fn new_symlink_node(uid: u32, gid: u32, mode: u32, target: &str) -> Arc<dyn FileNode> {
    let n = Arc::new(TmpFsNode::new_symlink(next_fs_dev(), uid, gid, mode, target.to_string()));
    register_me(&n);
    n
}

pub fn new_device_node(uid: u32, gid: u32, mode: u32, kind: DevKind) -> Arc<dyn FileNode> {
    let n = Arc::new(TmpFsNode::new_device(next_fs_dev(), uid, gid, mode, kind));
    register_me(&n);
    n
}
