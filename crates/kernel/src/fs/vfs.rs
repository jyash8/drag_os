use alloc::{collections::VecDeque, format, sync::Arc};

use crate::{
    syscalls,
    sync::spinlock::SpinLock,
    tasks::{PendingBlock, block_current_thread, wake_pipe_waiters},
};

// Inotify registry/event generation lives at `crate::fs::inotify`
// (`pub mod inotify;` in `fs/mod.rs`). This re-export keeps the old
// `vfs::inotify` path working for callers outside this change's
// globs (epoll.rs, fsio.rs); internal references below use
// `crate::fs::inotify::` directly. Bare `inotify::` in this file
// resolves through this re-export.
pub use crate::fs::inotify;

/// Linux `O_PATH` (x86-64 `0o10000000`): open a location handle, not a data
/// stream. In Linux terms an O_PATH fd has `f_mode == 0` -- it is usable for
/// `*at()` dirfd arguments, `fstat`, `fchdir`, `dup`, `fcntl`, `readlinkat(fd,
/// "")` and `/proc/self/fd/N` reopening, and nothing else. Every
/// read/write-family call must answer `EBADF`, never treat it as a normal
/// `O_RDONLY` descriptor.
pub const O_PATH: u64 = 0o10000000;

/// True when `flags` carries `O_PATH`.
///
/// This is the single marker test for the handle contract: every consumer
/// goes through it (or `OpenFile::is_path_handle`), never an open-coded bit
/// test, so there is exactly one definition of what an O_PATH descriptor is.
pub fn is_path_flags(flags: u64) -> bool {
    (flags & O_PATH) != 0
}

/// `d_type` for one directory entry, derived from its inode mode exactly as
/// Linux's `fs/stat.c` does (`S_IFMT` -> `DT_*`).
///
/// `DT_UNKNOWN` for a mode that reports no type. That is deliberate: a
/// fabricated `DT_REG` is worse than an honest unknown, because
/// `find -type l` / `ls -l` trust the reported type without stat'ing, while
/// `DT_UNKNOWN` makes every consumer stat the entry.
pub fn dirent_type(mode: u32) -> u8 {
    use crate::fs::dirent::{DT_BLK, DT_CHR, DT_DIR, DT_FIFO, DT_LNK, DT_REG, DT_SOCK, DT_UNKNOWN};
    match mode & 0o170000 {
        0o040000 => DT_DIR,
        0o100000 => DT_REG,
        0o120000 => DT_LNK,
        0o020000 => DT_CHR,
        0o060000 => DT_BLK,
        0o010000 => DT_FIFO,
        0o140000 => DT_SOCK,
        _ => DT_UNKNOWN,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipeEnd {
    Read,
    Write,
    /// Both ends held by one descriptor (a FIFO opened `O_RDWR`). Reads and
    /// writes use the same buffer, and because the fd itself keeps a token
    /// of each side alive it never sees EOF/EPIPE from its own existence --
    /// exactly Linux's reason for allowing `O_RDWR` on FIFOs (it lets a
    /// process open a FIFO without the rendezvous deadlock).
    ReadWrite,
}

/// Minimum pipe capacity: Linux `PIPE_BUF`, the write-atomicity quantum.
pub const PIPE_BUF: usize = 4096;
/// Maximum pipe capacity this kernel allows for `fcntl(F_SETPIPE_SZ)`.
/// Linux's default soft limit is 1 MiB; there is no CAP_SYS_RESOURCE
/// distinction here (documented simplification).
pub const PIPE_MAX_SIZE: usize = 1 << 20;

pub struct PipeBuffer {
    pub buffer: VecDeque<u8>,
    pub capacity: usize,
    pub read_token: Arc<()>,  // master; each live read-end VNode holds a clon
    pub write_token: Arc<()>, // master; each live write-end VNode holds a clon
    /// EPOLLET producer generations (plain u64s under this lock):
    /// in_gen bumps on every write enqueue (read-ready edge),
    /// out_gen on every read drain (write-ready edge). See
    /// `fd_edge_gens` in syscalls/epoll.rs.
    pub in_gen: u64,
    pub out_gen: u64,
}

impl PipeBuffer {
    pub fn new() -> Self {
        Self {
            buffer: VecDeque::new(),
            capacity: 65536, // 64KiB, like Linux
            read_token: Arc::new(()),
            write_token: Arc::new(()),
            in_gen: 0,
            out_gen: 0,
        }
    }

    /// `fcntl(F_SETPIPE_SZ)`: resize the accounting cap (the `VecDeque`
    /// itself grows on demand, so no realloc is needed here).
    ///
    /// Linux semantics: round up to a 4096 page multiple, clamp to
    /// `[PIPE_BUF, PIPE_MAX_SIZE]`, and never shrink below the bytes
    /// already queued (queued data is never truncated). Returns the
    /// actual (rounded) capacity.
    pub fn set_cap(&mut self, want: usize) -> Result<usize, u64> {
        // Round up to a page multiple without overflowing on a huge
        // userspace argument (release builds would wrap silently).
        let rounded = match want.div_ceil(4096).checked_mul(4096) {
            Some(v) => v,
            None => return Err(crate::errno::sys::EINVAL),
        };
        if rounded < PIPE_BUF || rounded > PIPE_MAX_SIZE || rounded < self.buffer.len() {
            return Err(crate::errno::sys::EINVAL);
        }
        self.capacity = rounded;
        Ok(rounded)
    }
}

/// `ENXIO` as a syscall return (`-6`). `syscalls/mod.rs` has no `ENXIO`
/// const and is owned by another unit this round, so derive it from the
/// kernel errno table instead of duplicating a literal.
pub const ENXIO: u64 = (-(crate::errno::ENXIO.0 as i64)) as u64;

// ── FIFO rendezvous registry ────────────────────────────────────────────────
//
// A named FIFO is two objects: the persistent inode (what lookup/stat see)
// and the open endpoint (a `VNode::Pipe`, so all read/write/poll/epoll/
// FIONREAD/fcntl machinery is inherited unchanged). The shared pipe state
// cannot live on the inode: ext4/ext2 build a fresh node per lookup, so two
// opens of one FIFO would get different buffers. Key by `cache_id()` instead
// -- already collision-free across filesystems (tmpfs: never-reused
// standalone id; ext: `(fs_id << 32) | inode`), see the identity notes above
// `NEXT_DSO_ID`.
static FIFO_PIPES: SpinLock<alloc::collections::BTreeMap<u64, Arc<SpinLock<PipeBuffer>>>> =
    SpinLock::new(alloc::collections::BTreeMap::new());

/// Shared pipe state for the FIFO inode identified by `key`, creating it on
/// first open. `None` for key 0 (a node with no stable identity cannot be a
/// FIFO -- every real FIFO inode has one).
///
/// The registry lock is taken alone and only to get/insert; the `PipeBuffer`
/// Arc is cloned out and the guard dropped before the caller can lock it
/// (AGENTS §1: never nest the registry lock with the buffer lock).
pub fn fifo_shared(key: u64) -> Option<Arc<SpinLock<PipeBuffer>>> {
    if key == 0 {
        return None;
    }
    let mut reg = FIFO_PIPES.lock();
    if let Some(p) = reg.get(&key) {
        return Some(p.clone());
    }
    let p = Arc::new(SpinLock::new(PipeBuffer::new()));
    reg.insert(key, p.clone());
    Some(p)
}

/// Forget a FIFO's shared state if no endpoint or pending opener references
/// it. Called from unlink sites.
///
/// The idle test is exactly the EOF/EPIPE test (both tokens master-only),
/// which also implies no parked opener holds a token clone -- a pending
/// opener's local token keeps its side's count > 1. Scrutinee-temporary rule
/// (AGENTS §16.12): the registry guard is dropped before the buffer lock is
/// taken, and re-taken only after it is dropped again.
pub fn fifo_forget(key: u64) {
    if key == 0 {
        return;
    }
    let victim = { FIFO_PIPES.lock().get(&key).cloned() };
    let Some(p) = victim else { return };
    let idle = {
        let b = p.lock();
        Arc::strong_count(&b.read_token) == 1 && Arc::strong_count(&b.write_token) == 1
    };
    if idle {
        FIFO_PIPES.lock().remove(&key);
    }
}

pub trait FileNode: Send + Sync {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize, u64>;
    fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize, u64>;
    /// Flush this file's dirty state to durable storage (the fsync /
    /// fdatasync path). The default is the coarse global flush — every
    /// mounted filesystem's dirty blocks — which is a superset of Linux's
    /// per-file semantics, never less. Filesystems with per-file dirty
    /// tracking (ext4) override this to flush only the file's blocks.
    fn sync_file(&self) -> Result<(), u64> {
        super::sync_all();
        Ok(())
    }
    fn lookup(&self, name: &str) -> Result<Arc<dyn FileNode>, u64>;
    /// Create a child entry. `mode` holds the permission bits (the caller's
    /// request, already umasked by the syscall layer); `uid`/`gid` are the
    /// owner the new entry should have (`perm::new_file_owner`). The
    /// implementor sets them on the new inode at creation time — there is no
    /// window in which the entry exists with the wrong owner or mode.
    fn create(&self, name: &str, is_dir: bool, mode: u32, uid: u32, gid: u32) -> Result<Arc<dyn FileNode>, u64>;
    fn truncate(&self, size: usize) -> Result<(), u64>;
    fn stat(&self) -> crate::syscalls::Stat;
    /// Filesystem statistics for `statfs(2)`/`fstatfs(2)` (FS-M5).
    ///
    /// The default describes this inode's filesystem from its `stat`:
    /// real block size and device identity, but no block accounting. A
    /// filesystem whose superblock counts blocks/inodes overrides this on
    /// its mount root (ext4 does in `fs/mount.rs::root_statfs`); a
    /// pseudo filesystem keeps the honest zero-block default. Returning
    /// zero counts is deliberate: the previous ABI answer was a
    /// fabricated geometry (1M blocks, half free) for every mount.
    fn statfs(&self) -> FsStats {
        FsStats::for_stat(&self.stat())
    }
    fn is_dir(&self) -> bool;
    fn size(&self) -> usize;
    /// Returns `(name, is_dir)` for each directory entry.
    fn list_dir(&self) -> Result<alloc::vec::Vec<(alloc::string::String, bool)>, u64>;
    /// Returns `(name, d_type)` for each directory entry.
    ///
    /// The default resolves each entry and maps its inode mode
    /// (`dirent_type`), which is what Linux filesystems do from their
    /// on-disk type byte. Filesystems that already carry the type should
    /// override this: the default costs one inode lookup per entry.
    ///
    /// A filesystem whose `stat()` is a stub (ext2 returns zeros) yields
    /// `DT_UNKNOWN`, not `DT_REG`: unknown is honest and makes callers
    /// stat, a wrong `DT_REG` for a symlink or device is trusted and
    /// breaks `find -type l`.
    fn list_dir_types(&self) -> Result<alloc::vec::Vec<(alloc::string::String, u8)>, u64> {
        let list = self.list_dir()?;
        Ok(list
            .into_iter()
            .map(|(n, is_dir)| {
                let dt = match self.lookup(&n) {
                    Ok(child) => match dirent_type(child.stat().st_mode) {
                        // Keep the one bit list_dir did report when stat
                        // carries no type at all.
                        crate::fs::dirent::DT_UNKNOWN if is_dir => crate::fs::dirent::DT_DIR,
                        t => t,
                    },
                    Err(_) => {
                        if is_dir {
                            crate::fs::dirent::DT_DIR
                        } else {
                            crate::fs::dirent::DT_UNKNOWN
                        }
                    }
                };
                (n, dt)
            })
            .collect())
    }
    /// Remove a child entry (directories must be empty). Default unsupported.
    fn unlink(&self, _name: &str) -> Result<(), u64> { Err(crate::errno::sys::ENOSYS) }
    fn rename(&self, _new_name: &str) -> Result<(), u64> { Err(crate::errno::sys::ENOSYS) }
    fn rename_child(&self, _old_name: &str, _new_name: &str) -> Result<(), u64> { Err(crate::errno::sys::ENOSYS) }
    fn link(&self, _name: &str, _target: alloc::sync::Arc<dyn FileNode>) -> Result<(), u64> { Err(crate::errno::sys::ENOSYS) }
    /// Downcast hook for filesystems that need their concrete node type
    /// (tmpfs hardlink recovery). Default: opaque unit.
    fn as_any(&self) -> &dyn core::any::Any {
        static UNIT: () = ();
        &UNIT
    }
    fn symlink(&self, _name: &str, _target_path: &str) -> Result<alloc::sync::Arc<dyn FileNode>, u64> { Err(crate::errno::sys::ENOSYS) }
    /// Create a FIFO (named pipe) child. `mode` is the umasked permission
    /// bits only; the implementation supplies the `S_IFIFO` type bits.
    /// `uid`/`gid` are the owner, as with `create`.
    fn create_fifo(&self, _name: &str, _mode: u32, _uid: u32, _gid: u32) -> Result<alloc::sync::Arc<dyn FileNode>, u64> {
        Err(crate::errno::sys::ENOSYS)
    }
    /// True if this inode is a FIFO (named pipe).
    ///
    /// A trait predicate rather than `stat().st_mode & S_IFMT`: ext2's
    /// `stat()` is a stub returning zeros, so a mode-based test would miss
    /// its FIFOs entirely.
    fn is_fifo(&self) -> bool { false }
    /// Shared pipe state backing this FIFO inode, or `None` for non-FIFOs.
    fn fifo_shared_pipe(&self) -> Option<Arc<SpinLock<PipeBuffer>>> {
        if self.is_fifo() {
            fifo_shared(self.cache_id())
        } else {
            None
        }
    }
    fn chmod(&self, _mode: u32) -> Result<(), u64> { Err(crate::errno::sys::ENOSYS) }
    fn chown(&self, _uid: u32, _gid: u32) -> Result<(), u64> { Err(crate::errno::sys::ENOSYS) }
    /// Set atime/mtime (`utimensat`). `None` = leave unchanged (UTIME_OMIT);
    /// the syscall layer resolves UTIME_NOW to a concrete time first.
    /// Default: EPERM (procfs/sysfs/dev nodes have no settable times).
    fn set_times(&self, _atime: Option<(i64, u32)>, _mtime: Option<(i64, u32)>) -> Result<(), u64> {
        Err(crate::errno::sys::EPERM)
    }
    fn read_link(&self) -> Result<alloc::string::String, u64> { Err(crate::errno::sys::EINVAL) }
    /// Stable identity for the DSO cache. Default 0 = not cacheable.
    fn cache_id(&self) -> u64 { 0 }

    /// Parent-directory handle exposed by VFAT for cross-directory moves.
    fn vfat_dir_cluster(&self) -> Option<u32> { None }
    fn vfat_fs_ptr(&self) -> u64 { 0 }
    fn rename_with_target_parent(&self, _new_name: &str, _target_parent_cluster: Option<u32>) -> Result<(), u64> { Err(crate::errno::sys::ENOSYS) }
}

/// Filesystem statistics: the kernel-side shape of `statfs(2)`/`fstatfs(2)`.
///
/// The field names are Linux's `struct kstatfs`, so a filesystem's
/// accounting reads the same as the on-disk superblock fields it comes
/// from. `f_fsid` carries the filesystem instance's raw `dev_t` (the same
/// value its inodes report as `st_dev` -- see the device-id notes below);
/// `to_statfs` is the single place it is split into the userspace ABI's
/// opaque `[i32; 2]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FsStats {
    pub f_type: u64,
    pub f_bsize: u64,
    pub f_blocks: u64,
    pub f_bfree: u64,
    pub f_bavail: u64,
    pub f_files: u64,
    pub f_ffree: u64,
    pub f_fsid: u64,
    pub f_namelen: u64,
    pub f_frsize: u64,
    pub f_flags: u64,
}

impl FsStats {
    /// A filesystem with no block accounting (pseudo filesystems): page-size
    /// block granularity, the given type and device identity, every count
    /// zero.
    pub const fn pseudo(f_type: u64, f_fsid: u64) -> Self {
        Self {
            f_type,
            f_bsize: 4096,
            f_blocks: 0,
            f_bfree: 0,
            f_bavail: 0,
            f_files: 0,
            f_ffree: 0,
            f_fsid,
            f_namelen: 255,
            f_frsize: 4096,
            f_flags: 0,
        }
    }

    /// Statistics derivable from one inode's `stat`: block size and device
    /// identity are real, block/inode counts are unknown (zero).
    ///
    /// This is the `FileNode::statfs` default; a filesystem that can count
    /// its blocks overrides that method instead of extending this guess.
    pub fn for_stat(st: &crate::syscalls::Stat) -> Self {
        let bsize = if st.st_blksize > 0 { st.st_blksize as u64 } else { 4096 };
        Self {
            f_type: 0,
            f_bsize: bsize,
            f_blocks: 0,
            f_bfree: 0,
            f_bavail: 0,
            f_files: 0,
            f_ffree: 0,
            f_fsid: st.st_dev,
            f_namelen: 255,
            f_frsize: bsize,
            f_flags: 0,
        }
    }

    /// Write out the userspace ABI struct (`struct statfs`, x86-64).
    pub fn to_statfs(&self) -> crate::syscalls::fsio::Statfs {
        let (major, minor) = decode_dev(self.f_fsid);
        crate::syscalls::fsio::Statfs {
            f_type: self.f_type,
            f_bsize: self.f_bsize,
            f_blocks: self.f_blocks,
            f_bfree: self.f_bfree,
            f_bavail: self.f_bavail,
            f_files: self.f_files,
            f_ffree: self.f_ffree,
            f_fsid: [major as i32, minor as i32],
            f_namelen: self.f_namelen,
            f_frsize: self.f_frsize,
            f_flags: self.f_flags,
            f_spare: [0; 4],
        }
    }
}

#[repr(C, packed)]
#[derive(Copy, Clone, Default)]
pub struct EpollEvent {
    pub events: u32,
    pub data: u64,
}

pub struct EpollInstance {
    pub interest: alloc::collections::BTreeMap<i32, EpollEvent>,
    /// OpenFile Arc identity for each watched fd. Forked children share the
    /// epoll instance and may close an inherited fd number after the parent
    /// reused it for a different file; only remove the matching file.
    pub interest_target: alloc::collections::BTreeMap<i32, usize>,
    pub last_reported_events: alloc::collections::BTreeMap<i32, EpollEvent>,
    /// Per-fd producer generations last reported, as (in_gen, out_gen)
    /// for EPOLLET (see `fd_edge_gens` in syscalls/epoll.rs). Cleared
    /// together with `last_reported_events` on ADD/MOD/DEL and by
    /// `note_accept_drained`.
    pub last_reported_gen: alloc::collections::BTreeMap<i32, (u64, u64)>,
}

pub struct EventFdState {
    pub counter: u64,
    pub semaphore: bool,
    pub nonblock: bool,
    /// EPOLLET producer generation: bumps on every write (under this
    /// lock), so a write after a drain re-fires ET. See epoll.rs.
    pub edge_gen: u64,
}

pub struct TimerFdState {
    pub deadline_ns: u64,
    pub interval_ns: u64,
    pub expirations: u64,
    pub nonblock: bool,
    /// EPOLLET producer generation: bumps in `update_expirations` on
    /// the expirations 0 -> >0 transition only. See epoll.rs.
    pub edge_gen: u64,
}

/// One queued `struct signalfd_siginfo` record (128 bytes, Linux uapi):
/// signal number / errno / code, sender pid/uid, rest zero padding (the
/// `_sigfault`/`_sigchld` union tail is not populated by this kernel's
/// `SigInfo`, which carries signo/code/pid/value only).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SignalFdSiginfo {
    pub ssi_signo: u32,
    pub ssi_errno: i32,
    pub ssi_code: i32,
    // Linux uapi (<linux/signalfd.h>): ssi_pid immediately follows
    // ssi_code at offset 12 (no pad), then ssi_uid at 16; the rest
    // is the zero-filled union tail + padding to 128 bytes.
    pub ssi_pid: u32,
    pub ssi_uid: u32,
    pub __pad2: [u8; 108],
}

const _: () = assert!(core::mem::size_of::<SignalFdSiginfo>() == 128);

impl Default for SignalFdSiginfo {
    fn default() -> Self {
        SignalFdSiginfo {
            ssi_signo: 0,
            ssi_errno: 0,
            ssi_code: 0,
            ssi_pid: 0,
            ssi_uid: 0,
            __pad2: [0; 108],
        }
    }
}

/// Real `signalfd(2)` state: the signal mask captured at creation (or
/// last `signalfd(fd, ...)` update) plus the FIFO of records deposited
/// by the signal-queue hook (`tasks::signalfd_deposit`) for every
/// queued signal whose signo is in `mask`. Shared via Arc across
/// fork/dup like every other VNode state (Linux OFD semantics).
pub struct SignalFdState {
    pub mask: u64,
    pub queue: alloc::collections::VecDeque<SignalFdSiginfo>,
    pub nonblock: bool,
    /// EPOLLET producer generation: bumps on every deposit (under this
    /// lock), mirroring EventFdState::edge_gen. See epoll.rs.
    pub edge_gen: u64,
}

/// State for an inotify instance. Event generation, the global watch
/// registry, and last-close cleanup (`Drop`) live in `inotify.rs`.
pub struct InotifyState {
    /// Watches: wd -> ((dev, ino) identity key, mask)
    pub watches: alloc::collections::BTreeMap<i32, (inotify::WatchKey, u32)>,
    /// Reverse map identity key -> wd (dedup on add_watch).
    pub key_to_wd: alloc::collections::BTreeMap<inotify::WatchKey, i32>,
    /// Next watch descriptor to assign.
    pub next_wd: i32,
    /// Pending events, oldest at the front.
    pub queue: alloc::collections::VecDeque<inotify::InotifyEvent>,
    /// Sum of `wire_len()` over `queue` (for `ioctl(FIONREAD)`).
    pub queued_bytes: usize,
    /// EPOLLET producer generation: bumps on every event enqueue
    /// (under this lock). See `fd_edge_gens` in syscalls/epoll.rs.
    pub in_gen: u64,
    /// Whether the fd is non-blocking.
    pub nonblock: bool,
}

impl TimerFdState {
    pub fn update_expirations(&mut self, now_ns: u64) {
        let was_empty = self.expirations == 0;
        if self.deadline_ns != 0 && now_ns >= self.deadline_ns {
            if self.interval_ns == 0 {
                if self.expirations == 0 {
                    self.expirations = 1;
                }
            } else {
                let diff = now_ns - self.deadline_ns;
                let count = (diff / self.interval_ns) + 1;
                self.expirations += count;
                self.deadline_ns += count * self.interval_ns;
            }
        }
        // Producer edge generation: bump only on the 0 -> >0
        // transition, so a still-expired timerfd does not re-fire
        // EPOLLET on every probe, while an expiry after a drain
        // (expirations reset to 0 by the reader) does.
        if was_empty && self.expirations > 0 {
            self.edge_gen += 1;
        }
    }
}

/// A namespace object referenced by a `/proc/[pid]/ns/*` file descriptor.
/// `setns(2)` switches the calling process into the namespace carried here.
// NamespaceKind is defined in ns.rs alongside the namespace types.

#[derive(Clone)]
pub enum VNode {
    InitrdFile {
        data: &'static [u8],
        cursor: usize,
        /// Metadata carried from the archive header (cpio newc fields; tar
        /// header fields for the legacy fallback). `mode` includes the
        /// file-type bits, so stat reports the real S_IF* kind and the
        /// staged 0600 ssh host keys are no longer world-readable.
        mode: u32,
        uid: u32,
        gid: u32,
        mtime_sec: u64,
    },
    BlockFile {
        start_sector: u64,
        size: usize,
        cursor: usize,
    },
    /// Registered block device or partition (`/dev/vda`, `/dev/sda1`, ...);
    /// `disk_id` selects the entry in `drivers::block::REGISTRY`.
    BlockDevice { disk_id: u64, cursor: usize },
    Namespace(crate::fs::ns::NamespaceKind),
    /// fs_context fd (`fsopen`/`fspick`): a filesystem being configured.
    FsContext(Arc<SpinLock<crate::fs::mount_api::FsContext>>),
    /// Detached mount fd (`fsmount`/`open_tree(CLONE)`): a mount object not
    /// attached to any namespace (yet). The mount stays alive through this
    /// Arc, exactly like Linux's struct file over struct mount.
    MountFd(Arc<SpinLock<crate::fs::mount_api::MountFd>>),
    PtyMaster(Arc<SpinLock<crate::fs::pty::PtyPair>>),
    PtySlave(Arc<SpinLock<crate::fs::pty::PtyPair>>),
    FsNode {
        node: Arc<dyn FileNode>,
        cursor: usize,
    },
    Directory {
        name: alloc::string::String,
        /// Position of the next entry to return from `getdents64` (index into the
        /// TAR entries that are immediate children of this directory).
        cursor: usize,
    },
    /// An io_uring ring descriptor.
    ///
    /// `slot` indexes the kernel's ring registry (`io_uring::RING_CTX`). The
    /// ring is not a DMA-BUF: it is a shared-memory ring the user maps with
    /// `mmap(2)` at the three standard io_uring file offsets.
    IoUring { slot: u32 },
    /// A PRIME DMA-BUF file descriptor created via DRM_IOCTL_PRIME_HANDLE_TO_FD.
    ///
    /// Backed by a DmaBufFile carrying the virtio-gpu resource / GEM handle info.
    /// Used for cross-process buffer sharing (e.g. Vulkan client -> mywima
    /// compositor via Wayland zwp_linux_dmabuf_v1 + SCM_RIGHTS).
    DmaBuf(Arc<SpinLock<crate::drivers::drm::types::DmaBufFile>>),
    /// sync_file fd: a pollable DmaFence (SYNCOBJ EXPORT_SYNC_FILE /
    /// SYNC_IOC_MERGE output). Poll-ready iff the fence is signaled.
    SyncFile { fence: Arc<crate::drivers::linuxkpi::fence::DmaFence> },
    /// syncobj file (HANDLE_TO_FD without EXPORT_SYNC_FILE): carries the
    /// syncobj so FD_TO_HANDLE can re-import it as a handle.
    SyncObjFile { obj: Arc<SpinLock<crate::drivers::drm::syncobj::SyncObj>> },
    Pipe {
        shared: Arc<SpinLock<PipeBuffer>>,
        end: PipeEnd,
        nonblock: bool,
        token: Arc<()>, // clones the token matching `end`
        /// Second token for `PipeEnd::ReadWrite` (the write master);
        /// `None` for single-ended endpoints. Both tokens must stay alive
        /// for the fd's lifetime so peers' EOF/EPIPE strong-count tests see
        /// this open. For Read/Write, `token` is the matching side.
        token2: Option<Arc<()>>,
    },
    PcSpeakerDevice,
    DspAudioDevice,
    /// A text console. `vt` is 0 for `/dev/tty` and `/dev/tty0` -- meaning
    /// *whichever VT is current*, resolved at each access the way Linux's
    /// `/dev/tty0` works -- and 1..=MAX_VTS for `/dev/ttyN`, naming one VT.
    TtyDevice { vt: u16 },
    // ponytail: per-physical-device evdev node — minor resolved once at
    // lookup against the live INPUT_DEV table, carried here so read/ioctl/
    // poll/stat never re-parse paths (no TOCTOU on hotplug free).
    InputEventDevice { minor: usize },
    InputMiceDevice { minor: usize },
    FbDevice { cursor: usize },
    /// `/dev/dri/card0` (minor 0), `/dev/dri/renderD128` (minor 128):
    /// DRM/KMS control node (major 226). Minor matters: libdrm matches
    /// stat rdev against sysfs, so render-vs-primary must differ.
    DrmDevice { minor: u32, file_id: u64 },
    /// `/dev/null`: reads return EOF, writes discard everything.
    NullDevice,
    /// `/dev/urandom` and `/dev/random`: infinite stream of random bytes.
    RandomDevice,
    /// `/dev/zero`: infinite stream of zero bytes.
    ZeroDevice,
    /// `/dev/ttyS0`: the COM1 serial port itself.
    ///
    /// Distinct from `TtyDevice` on purpose. A `TtyDevice` write goes to the
    /// VT cell buffer plus debugcon, and *not* to the serial port -- see the
    /// note at the `TtyDevice` write arm, where feeding every console byte to a
    /// second sink was deliberately undone. But the automated test harness
    /// drives the guest over serial (`-serial mon:stdio`) and reads QEMU's
    /// stdout, so it can only observe what reaches COM1. Without this node no
    /// userspace stdout was reachable from the harness at all: `[SHELL_READY]`
    /// and every test's result line went to `uefi_debug.log` instead, and the
    /// harness timed out at the prompt.
    ///
    /// This is the serial console in its own right, so nothing else has to
    /// change behaviour to accommodate it.
    SerialDevice,
    /// `/dev/snd/controlC<n>D0`: ALSA control device for card `card`
    /// (resolved at lookup against the sound-core registry).
    SndControlDevice { card: u32 },
    /// `/dev/snd/pcmC<c>D<d>{p,c}`: ALSA PCM substream, resolved at
    /// lookup and carried here so read/write/ioctl/poll never re-parse
    /// paths (the evdev pattern). Direction rides in `sub.meta.stream`.
    SndPcmDevice { sub: Arc<crate::drivers::sound::pcm::Substream> },
    Epoll(Arc<SpinLock<EpollInstance>>),
    UnixSocket(Arc<SpinLock<crate::syscalls::net::SockInner>>),
    InetSocket(Arc<SpinLock<crate::syscalls::net::InetInner>>),
    UdpSocket(Arc<SpinLock<crate::syscalls::net::UdpInner>>),
    EventFd(Arc<SpinLock<EventFdState>>),
    TimerFd(Arc<SpinLock<TimerFdState>>),
    SignalFd(Arc<SpinLock<SignalFdState>>),
    /// seccomp USER_NOTIF listener fd (SECCOMP_FILTER_FLAG_NEW_LISTENER).
    SeccompListener(Arc<crate::syscalls::seccomp::SeccompListener>),
    Inotify(Arc<SpinLock<InotifyState>>),
    /// `/dev/fuse`: the FUSE (Filesystem in Userspace) communication channel.
    /// Userspace FUSE daemons open this device, then mount and serve a
    /// filesystem by reading FUSE requests and writing FUSE responses over
    /// this fd.
    FuseDevice,
}

/// Identity allocation for the DSO cache.
///
/// The cache is keyed by (identity, page offset), so the identity has to be
/// unique for the file -- across *every* mounted filesystem, not just within
/// one. An inode number is unique within a filesystem only: the guest has the
/// root image, a second ext4 image (disk2.img) and the initrd mounted at once,
/// and they all number their inodes from one. The same (inode, offset) would
/// then name several different files, and the cache would serve one of them
/// for the others -- a page of the wrong file is how the dynamic loader comes
/// to read a library's dynamic section as garbage and dereference a null
/// pointer.
///
/// Filesystems therefore combine an id from here with their own inode number.
static NEXT_DSO_ID: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);

/// A fresh identity, unique for the rest of the kernel's life.
pub fn next_dso_id() -> u64 {
    NEXT_DSO_ID.fetch_add(1, core::sync::atomic::Ordering::Relaxed)
}

/// The DSO cache identity of a file that has no filesystem of its own
/// (a tmpfs file, for instance): a plain counter.
pub fn standalone_dso_id() -> u64 {
    // Far above the (filesystem id << 32 | inode) space, so the two can
    // never meet.
    (1u64 << 48) | next_dso_id()
}

// ── Filesystem device ids (st_dev) ──────────────────────────────────────────
//
// glibc's dynamic loader dedups loaded objects on `(st_dev, st_ino)`
// (`_dl_map_object_from_fd`): a second library whose fstat matches an already
// loaded one is never mapped. Inode numbers are unique only *within* one
// filesystem, so two filesystems that both number from one alias -- the guest
// has the root image, disk2.img and the initrd mounted at once -- and the
// second library silently loses. Every filesystem instance therefore takes a
// device id from this counter, unique for the kernel's life, and reports it as
// `st_dev`; the `(dev, ino)` pair is then unique by construction.
//
// The counter is shared across filesystem types on purpose: per-type majors
// (proc=0:5, ext4=8:x) would only look like Linux -- no block object backs a
// file-backed mount -- and would need a second minor allocator per major to
// drift. Pair uniqueness is all the dedup needs. Two mounts of the same image
// get different ids: each mount builds an independent instance with its own
// cache, so a shared id could let the loader dedup a stale copy. The cost of a
// too-unique id is a possible double map, never a wrong one.
//
// Reserved values below the counter start name the synthetic VNode kinds that
// have no filesystem instance (fsio/stat.rs fills them). Raw ids are valid
// Linux `dev_t` encodings, so `decode_dev`/statx decode them as usual.
pub const DEV_ANON: u64 = 0;
pub const DEV_INITRD: u64 = 1;
pub const DEV_BLOCK: u64 = 2;
pub const DEV_USB_BLOCK: u64 = 3;
pub const DEV_TTY: u64 = 4;
pub const DEV_SOCK: u64 = 5;
pub const DEV_PROC: u64 = 0x10;
pub const DEV_SYSFS: u64 = 0x11;
pub const DEV_DEVTMPFS: u64 = 0x12;
pub const DEV_CGROUP: u64 = 0x13;
pub const DEV_TMPFS: u64 = 0x20;

static NEXT_FS_DEV: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0x100);

/// A fresh filesystem device id, unique for the rest of the kernel's life.
pub fn next_fs_dev() -> u64 {
    NEXT_FS_DEV.fetch_add(1, core::sync::atomic::Ordering::Relaxed) as u64
}

/// Decode a Linux `dev_t` (see `encode_dev`/`makedev` in `linux/kdev_t.h`:
/// major in bits 8..20 and 32.., minor in bits 0..8 and 12..) into
/// `(major, minor)`.
///
/// The kernel stores st_dev/st_rdev in this same encoding (the
/// `(maj << 8) | minor` sites in `fill_stat_from_vnode`, and the raw ids from
/// `next_fs_dev`), so decoding here is the exact inverse for every value this
/// kernel produces.
pub fn decode_dev(dev: u64) -> (u32, u32) {
    let major = (((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff)) as u32;
    let minor = ((dev & 0xff) | ((dev >> 12) & !0xff)) as u32;
    (major, minor)
}

/// Stable DSO-cache identity for a vnode, or None for non-cacheable kinds.
pub fn vnode_cache_id(v: &VNode) -> Option<u64> {
    match v {
        VNode::FsNode { node, .. } => {
            let id = node.cache_id();
            if id == 0 { None } else { Some(id) }
        }
        VNode::InitrdFile { data, .. } => Some(data.as_ptr() as u64),
        VNode::BlockFile { start_sector, .. } => Some(*start_sector),
        VNode::SndControlDevice { .. } | VNode::SndPcmDevice { .. } => None,
        _ => None,
    }
}

impl VNode {
    /// fsync/fdatasync for this descriptor: dispatch to the file's
    /// per-file flush when the filesystem supports one (ext4), otherwise
    /// the coarse global flush. Non-file kinds (sockets, devices, tty)
    /// keep the global flush too — the same conservative answer the
    /// syscall gave before per-file tracking existed.
    pub fn sync_file(&self) -> Result<(), u64> {
        match self {
            VNode::FsNode { node, .. } => node.sync_file(),
            _ => {
                super::sync_all();
                Ok(())
            }
        }
    }
    pub fn rename(&self, new_name: &str) -> Result<(), u64> {
        match self {
            VNode::FsNode { node, .. } => node.rename(new_name),
            _ => Err(crate::errno::sys::ENOSYS),
        }
    }
    /// Read the symlink target. For `VNode::Namespace`, returns `ns:[<id>]`.
    pub fn read_link(&self) -> Result<alloc::string::String, u64> {
        match self {
            VNode::FsNode { node, .. } => node.read_link(),
            VNode::Namespace(crate::fs::ns::NamespaceKind::Mount(mntns)) => {
                Ok(format!("mnt:[{}]", mntns.id))
            }
            VNode::Namespace(crate::fs::ns::NamespaceKind::User(userns)) => {
                Ok(format!("user:[{}]", userns.id))
            }
            VNode::Namespace(crate::fs::ns::NamespaceKind::Pid(pidns)) => {
                Ok(format!("pid:[{}]", pidns.id))
            }
            VNode::Namespace(crate::fs::ns::NamespaceKind::Net(netns)) => {
                Ok(format!("net:[{}]", netns.id))
            }
            _ => Err(crate::errno::sys::EINVAL),
        }
    }
    pub fn link(&self, name: &str, target: alloc::sync::Arc<dyn FileNode>) -> Result<(), u64> {
        match self {
            VNode::FsNode { node, .. } => node.link(name, target),
            _ => Err(crate::errno::sys::ENOSYS),
        }
    }
    pub fn symlink(&self, name: &str, target_path: &str) -> Result<alloc::sync::Arc<dyn FileNode>, u64> {
        match self {
            VNode::FsNode { node, .. } => node.symlink(name, target_path),
            _ => Err(crate::errno::sys::ENOSYS),
        }
    }
    pub fn chmod(&self, mode: u32) -> Result<(), u64> {
        match self {
            VNode::UnixSocket(_) => Ok(()),
            VNode::FsNode { node, .. } => node.chmod(mode),
            // ponytail: Linux applies chown/chmod to devpts nodes (sshd's
            // pty_setowner fatals otherwise); store on the pair for stat.
            VNode::PtyMaster(pty) | VNode::PtySlave(pty) => {
                pty.lock().mode = mode & 0o7777;
                Ok(())
            }
            _ => Err(crate::errno::sys::ENOSYS),
        }
    }
    pub fn chown(&self, uid: u32, gid: u32) -> Result<(), u64> {
        match self {
            VNode::UnixSocket(_) => return Ok(()), // handled above
            VNode::FsNode { node, .. } => node.chown(uid, gid),
            VNode::PtyMaster(pty) | VNode::PtySlave(pty) => {
                let mut p = pty.lock();
                if uid != u32::MAX {
                    p.uid = uid;
                }
                if gid != u32::MAX {
                    p.gid = gid;
                }
                Ok(())
            }
            _ => Err(crate::errno::sys::ENOSYS),
        }
    }
    /// Size of the file this node refers to, in bytes.
    pub fn size(&self) -> usize {
        match self {
            VNode::FsNode { node, .. } => node.size(),
            VNode::InitrdFile { data, .. } => data.len(),
            VNode::BlockFile { size, .. } => *size,
            VNode::BlockDevice { disk_id, .. } => {
                crate::drivers::block::disk_capacity_bytes(*disk_id).unwrap_or(0)
            }
            VNode::DmaBuf(db) => db.lock().size as usize,
            _ => 0,
        }
    }

    pub fn truncate(&self, size: usize) -> Result<(), u64> {
        match self {
            VNode::FsNode { node, .. } => node.truncate(size),
            // A pipe/FIFO endpoint has no file contents (Linux ftruncate on a
            // pipe returns EINVAL, not ENOSYS).
            VNode::Pipe { .. } => Err(crate::errno::sys::EINVAL),
            _ => Err(crate::errno::sys::ENOSYS),
        }
    }

    /// Filesystem statistics for this vnode (see `FileNode::statfs`).
    ///
    /// Only filesystem-backed nodes carry a filesystem. Synthetic device,
    /// socket and pipe kinds answer with the anonymous-device pseudo shape;
    /// the mount table, not the vnode, is the authority for their `statfs`,
    /// so path-based callers resolve a mount first (`mount::statfs_for_path`).
    pub fn statfs(&self) -> FsStats {
        match self {
            VNode::FsNode { node, .. } => node.statfs(),
            // The initrd is a TAR served as VNode::Directory/InitrdFile; it
            // has no block device of its own.
            VNode::Directory { .. } => FsStats::pseudo(0, DEV_INITRD),
            _ => FsStats::pseudo(0, DEV_ANON),
        }
    }

    pub fn read(&mut self, buf: &mut [u8]) -> Result<usize, u64> {
        if let VNode::UnixSocket(sock) = self {
            return crate::syscalls::net::sock_read(
                sock,
                buf,
                false,
                false,
            );
        }
        if let VNode::InetSocket(inet) = self {
            return crate::syscalls::net::inet_read(
                inet,
                buf,
                false,
                false,
            );
        }
        if let VNode::UdpSocket(udp) = self {
            return crate::syscalls::net::udp_read(
                udp,
                buf,
                false,
            );
        }
        match self {
            VNode::UnixSocket(_) => return Ok(0usize), // handled above
            VNode::InetSocket(_) => return Ok(0usize), // handled above
            VNode::UdpSocket(_) => return Ok(0usize), // handled above
            // Write-only by design: serial *input* arrives via the COM1 IRQ
            // into the VT line discipline, not by a read(2) on this node. So a
            // read here is EOF rather than blocking -- a program that opens it
            // for output only must not hang on a stray read.
            VNode::SerialDevice => return Ok(0),
            VNode::InitrdFile { data, cursor, .. } => {
                if *cursor >= data.len() {
                    return Ok(0); // EOF
                }
                let remaining = data.len() - *cursor;
                let to_copy = remaining.min(buf.len());

                buf[..to_copy].copy_from_slice(&data[*cursor..*cursor + to_copy]);
                *cursor += to_copy;
                Ok(to_copy)
            }
            VNode::BlockFile {
                start_sector,
                size,
                cursor,
            } => {
                if *cursor >= *size {
                    return Ok(0);
                }
                let remaining = *size - *cursor;
                let to_read = core::cmp::min(remaining, buf.len());

                let mut blk_guard = crate::drivers::virtio::blk::BLK_DEV.lock();
                if let Some(blk) = blk_guard.as_mut() {
                    let mut bytes_read = 0;
                    let mut bounce = [0u8; 512];

                    while bytes_read < to_read {
                        let current_offset = *cursor + bytes_read;
                        let sector_offset = (current_offset / 512) as u64;
                        let offset_in_sector = current_offset % 512;
                        let chunk = core::cmp::min(512 - offset_in_sector, to_read - bytes_read);

                        if blk
                            .read_sector(*start_sector + sector_offset, &mut bounce)
                            .is_err()
                        {
                            return Err(crate::errno::sys::EIO);
                        }

                        buf[bytes_read..bytes_read + chunk]
                            .copy_from_slice(&bounce[offset_in_sector..offset_in_sector + chunk]);
                        bytes_read += chunk;
                    }
                    *cursor += bytes_read;
                    Ok(bytes_read)
                } else {
                    Err(crate::errno::sys::EIO)
                }
            }
            VNode::BlockDevice { disk_id, cursor } => {
                match crate::drivers::block::read_disk_bytes(*disk_id, *cursor as u64, buf) {
                    Ok(n) => {
                        *cursor += n;
                        Ok(n)
                    }
                    Err(_) => Err(crate::errno::sys::EIO),
                }
            }
            VNode::FsNode { node, cursor } => match node.read_at(*cursor, buf) {
                Ok(bytes_read) => {
                    *cursor += bytes_read;
                    Ok(bytes_read)
                }
                Err(e) => Err(e),
            },
            VNode::SeccompListener(_) => Err(crate::errno::sys::EINVAL),
            // signalfd reads are intercepted by epoll::try_read in the
            // sys_read path (record queue + blocking park live there,
            // like eventfd/timerfd); reaching this backstop is a bug in
            // the caller, never a zero-length EOF.
            VNode::SignalFd(_) => Err(crate::errno::sys::EINVAL),
            // sync_file / syncobj files are poll+ioctl only (Linux fops
            // have no read/write); reads are EINVAL.
            VNode::SyncFile { .. } | VNode::SyncObjFile { .. } => Err(crate::errno::sys::EINVAL),
            VNode::Directory { .. } => Err(crate::errno::sys::EISDIR),
            VNode::DspAudioDevice => crate::drivers::audio::vfs_node::dsp_read(buf),
            VNode::Pipe { .. } | VNode::PcSpeakerDevice | VNode::NullDevice | VNode::Epoll(..) | VNode::EventFd(..) | VNode::TimerFd(..) | VNode::IoUring { .. } | VNode::DmaBuf(..) | VNode::FuseDevice => Ok(0),
            VNode::ZeroDevice => {
                buf.fill(0);
                Ok(buf.len())
            }
            VNode::RandomDevice => {
                crate::arch::x86_64::random::fill_random(buf);
                Ok(buf.len())
            }
            VNode::Inotify(state) => {
                let st = state.clone();
                let nb = st.lock().nonblock;
                crate::fs::inotify::read_events(&st, buf, nb)
            }
            VNode::SndPcmDevice { sub } => {
                // ALSA capture. The flags-aware path is OpenFile::read_file;
                // this backstop (buffered reads) blocks.
                if sub.is_playback() {
                    return Err((-(crate::errno::EBADFD.0 as i64)) as u64);
                }
                crate::drivers::sound::sys_result(sub.transfer(buf.as_ptr() as u64, buf.len() as u64, false))
                    .map(|n| n as usize)
            }
            VNode::SndControlDevice { .. } => {
                crate::drivers::sound::sys_result(crate::drivers::sound::ctl::read_event(buf.len(), false))
            }
            VNode::PtyMaster(pty) => crate::fs::pty::pty_master_read(pty, buf, false),
            VNode::PtySlave(pty) => crate::fs::pty::pty_slave_read(pty, buf, false),
            VNode::TtyDevice { .. } => crate::syscalls::read_stdin_internal(buf),
            VNode::InputEventDevice { .. } | VNode::InputMiceDevice { .. } => {
                // Unreachable: eventN opens are always wrapped in OpenFile and
                // read via read_file (per-open stream). EAGAIN, never block.
                return Err(crate::errno::sys::EAGAIN);
            }
            VNode::FbDevice { cursor } => {
                let info = unsafe { crate::graphics::FRAMEBUFFER_INFO };
                if let Some(fb) = info {
                    let total = (fb.height * fb.stride * 4) as usize;
                    if *cursor >= total {
                        return Ok(0);
                    }
                    let to_copy = (total - *cursor).min(buf.len());
                    let fb_ptr = (shared::boot::boot_info::HHDM_BASE.0 + fb.address.0 + *cursor as u64) as *const u8;
                    unsafe {
                        core::ptr::copy_nonoverlapping(fb_ptr, buf.as_mut_ptr(), to_copy);
                    }
                    *cursor += to_copy;
                    Ok(to_copy)
                } else {
                    Err(crate::errno::sys::ENOSYS)
                }
            }
            VNode::DrmDevice { .. } => {
                // Compositor event channel: page-flip/vblank completion
                // events (drm_event_vblank), drained via read().
                let n = crate::drivers::drm::drain_events(buf);
                if n == 0 {
                    // Non-blocking semantics; callers poll() first.
                    return Err(crate::errno::sys::EAGAIN);
                }
                Ok(n)
            }
            VNode::Namespace(_) => Err(crate::errno::sys::EINVAL),
            // fs_context fds carry no data stream; Linux's fs_context file
            // operations answer ENODATA for read().
            VNode::FsContext(_) => Err(crate::errno::sys::ENODATA),
            // A mount fd is control-only (statmount/mount_setattr); no read.
            VNode::MountFd(_) => Err(crate::errno::sys::EINVAL),
        }
    }

    pub fn write(&mut self, buf: &[u8]) -> Result<usize, u64> {
        if let VNode::InetSocket(inet) = self {
            return crate::syscalls::net::inet_write(inet, buf, false);
        }
        if let VNode::UdpSocket(udp) = self {
            return crate::syscalls::net::udp_write(udp, buf, false);
        }
        match self {
            VNode::UnixSocket(_) => return Ok(0usize), // handled above
            VNode::InetSocket(_) => return Ok(0usize), // handled above
            VNode::UdpSocket(_) => return Ok(0usize), // handled above
            VNode::FsNode { node, cursor } => match node.write_at(*cursor, buf) {
                Ok(bytes_written) => {
                    *cursor += bytes_written;
                    Ok(bytes_written)
                }
                Err(e) => Err(e),
            },
            VNode::BlockDevice { disk_id, cursor } => {
                match crate::drivers::block::write_disk_bytes(*disk_id, *cursor as u64, buf) {
                    Ok(n) => {
                        *cursor += n;
                        Ok(n)
                    }
                    Err(_) => Err(crate::errno::sys::EIO),
                }
            }
            VNode::PcSpeakerDevice => crate::drivers::audio::vfs_node::pcspeaker_write(buf),
            VNode::DspAudioDevice => crate::drivers::audio::vfs_node::dsp_write(buf),
            VNode::SndPcmDevice { sub } => {
                // ALSA playback. Flags-aware path is OpenFile::write_file;
                // this backstop (buffered writes) blocks.
                if !sub.is_playback() {
                    return Err((-(crate::errno::EBADFD.0 as i64)) as u64);
                }
                crate::drivers::sound::sys_result(sub.transfer(buf.as_ptr() as u64, buf.len() as u64, false))
                    .map(|n| n as usize)
            }
            // ALSA control has no write side (snd_ctl_write does not exist).
            VNode::SndControlDevice { .. } => Err(crate::errno::sys::EINVAL),
            VNode::TtyDevice { vt } => {
                // Job control: a background process group writing the
                // controlling terminal gets SIGTTOU and the write is dropped,
                // rather than being allowed to paint over the foreground job.
                // Checked here (not in sys_write) so it applies to every write
                // route into a VT, including pty-backed sessions.
                if !crate::syscalls::tty_write_permitted(*vt) {
                    return Ok(0);
                }
                // Output belongs to the VT this descriptor names, not to
                // whichever happens to be on screen: a process holding
                // /dev/tty3 must not paint the console the user is looking at.
                let target = if *vt == 0 { crate::graphics::vt::active_vt_number() } else { *vt };
                // ponytail: NO KD_GRAPHICS guard here, deliberately removed.
                //
                // This used to discard every write when the console was in
                // graphics mode -- on the reasoning that a compositor owns the
                // framebuffer then. That reasoning is wrong for a VT: the VT's
                // cell buffer is *not* the framebuffer. In graphics mode the VT
                // simply is not being painted to the screen, but it still exists,
                // still accumulates content, and a client writing to it still
                // expects its bytes to be retained.
                //
                // Dropping them silently was actively harmful: `write` returned
                // `buf.len()`, so the client believed it had drawn, and zellij
                // started, initialised a session, spawned tabs, and rendered
                // every frame into a buffer nobody could read. Diagnosing that
                // took a VT-dump facility, because nothing else in the system
                // could see what a full-screen program had drawn.
                //
                // The VT-to-framebuffer decision belongs to `render`, which
                // already only runs in text mode. Buffering here and deciding
                // there keeps the two concerns separate.
                let cooked = crate::tty::output_postprocess(target, buf);
                let text = core::str::from_utf8(&cooked).unwrap_or("");
                // Write to the VT's cell buffer ONLY.
                //
                // This used to call both `tprint!` (the VT) and `print!` (the
                // serial/debugcon stream) for the active VT. The duplication is
                // what made a VT dump unreadable: every byte a full-screen
                // program drew also landed in the debug log, interleaved with
                // the kernel's own `[kms]`/`[input]` lines, so a dump of VT2
                // appeared to contain kernel stats. It was not the dump that
                // was wrong — the two sinks were being fed the same stream.
                //
                // A tty write is console output, not a log line. Anything that
                // genuinely wants both should say so explicitly.
                crate::graphics::vt::with_vt(target, |v| v.write_str(text));
                // Repaint the VT the bytes went to: write(2) only mutated the
                // cell buffer, so a program's output (login's prompt) sat
                // invisible until some unrelated kernel print flushed. Same
                // sequence as the line-discipline echo path (tty/mod.rs:411):
                // VT lock released, then WRITER -> VT.
                crate::graphics::terminal::WRITER.lock().flush_vt(target);
                crate::print!("{}", text);
                Ok(buf.len())
            }
            // ponytail: the serial port, and the only path from userspace stdout
            // to the host. `SerialPort::write_str` already expands \n to \r\n,
            // which is what a terminal expects, so the bytes go out verbatim
            // otherwise.
            VNode::SerialDevice => {
                let mut port = crate::serial_macro::COM1_PORT.lock();
                for &b in buf {
                    port.write_byte(b);
                }
                Ok(buf.len())
            }
            VNode::PtyMaster(pty) => crate::fs::pty::pty_master_write(pty, buf, false),
            VNode::PtySlave(pty) => crate::fs::pty::pty_slave_write(pty, buf, false),
            VNode::FbDevice { cursor } => {
                let info = unsafe { crate::graphics::FRAMEBUFFER_INFO };
                if let Some(fb) = info {
                    let total = (fb.height * fb.stride * 4) as usize;
                    if *cursor >= total {
                        return Ok(0);
                    }
                    let to_copy = (total - *cursor).min(buf.len());
                    let fb_ptr = (shared::boot::boot_info::HHDM_BASE.0 + fb.address.0 + *cursor as u64) as *mut u8;
                    unsafe {
                        core::ptr::copy_nonoverlapping(buf.as_ptr(), fb_ptr, to_copy);
                    }
                    *cursor += to_copy;
                    Ok(to_copy)
                } else {
                    Err(crate::errno::sys::ENOSYS)
                }
            }
            VNode::NullDevice | VNode::ZeroDevice | VNode::RandomDevice => Ok(buf.len()), // writes to /dev/null, /dev/zero, /dev/urandom are discarded
            _ => Err(crate::errno::sys::EBADF), // Read-only or unsupported
        }
    }

    pub fn lseek(&mut self, offset: isize, whence: usize) -> isize {
        if matches!(self, VNode::UnixSocket(_)) {
            return 0; // Unix sockets are not seekable but historically return 0
        }
        if matches!(self, VNode::InetSocket(_) | VNode::UdpSocket(_) | VNode::PtyMaster(_) | VNode::PtySlave(_)) {
            return -29; // ESPIPE
        }
        match self {
            VNode::UnixSocket(_) => return 0, // not seekable
            VNode::InetSocket(_) | VNode::UdpSocket(_) | VNode::PtyMaster(_) | VNode::PtySlave(_) => return -29, // ESPIPE
            VNode::SerialDevice => return -29, // ESPIPE: a character device, not a file
            // ESPIPE: a pipe is a byte stream with no file position. Returning
            // success here broke bash's `read` builtin: it probes
            // lseek(fd, 0, SEEK_CUR) to decide between unbuffered 1-byte reads
            // and block reads + a compensating lseek(fd, -surplus, SEEK_CUR)
            // push-back. A pipe answers 0 (seekable), so bash read a whole
            // block and the push-back silently no-opped -- every line after
            // the first was discarded, and the next read saw an empty pipe.
            VNode::Pipe { .. } => return -29, // ESPIPE
            VNode::IoUring { .. } => return -29, // ESPIPE: a ring is not seekable
            VNode::SyncFile { .. } | VNode::SyncObjFile { .. } => return -29, // ESPIPE: poll/ioctl only
            VNode::DmaBuf(dma_buf) => {
                let dmabuf = dma_buf.lock();
                let s = dmabuf.size as isize;
                match whence {
                    0 => { // SEEK_SET
                        if offset == 0 { 0 } else { -1 }
                    }
                    1 => { // SEEK_CUR
                        if offset == 0 { 0 } else { -1 }
                    }
                    2 => { // SEEK_END
                        s + offset
                    }
                    _ => return -1,
                }
            }
            VNode::InitrdFile { data, cursor, .. } => {
                let new_cursor = match whence {
                    0 => offset,                       // SEEK_SET
                    1 => *cursor as isize + offset,    // SEEK_CUR
                    2 => data.len() as isize + offset, // SEEK_END
                    _ => return -1,                    // Invalid whence
                };

                if new_cursor < 0 {
                    *cursor = 0;
                    0
                } else {
                    *cursor = data.len().min(new_cursor as usize);
                    *cursor as isize
                }
            }
            VNode::BlockFile { size, cursor, .. } => {
                let s = *size as isize;
                let new_cursor = match whence {
                    0 => offset,                    // SEEK_SET
                    1 => *cursor as isize + offset, // SEEK_CUR
                    2 => s + offset,                // SEEK_END
                    _ => return -1,
                };
                if new_cursor < 0 || new_cursor > s {
                    return -1;
                }
                *cursor = new_cursor as usize;
                new_cursor
            }
            VNode::BlockDevice { disk_id, cursor } => {
                let s = crate::drivers::block::disk_capacity_bytes(*disk_id).unwrap_or(0) as isize;
                let new_cursor = match whence {
                    0 => offset,                    // SEEK_SET
                    1 => *cursor as isize + offset, // SEEK_CUR
                    2 => s + offset,                // SEEK_END
                    _ => return -1,
                };
                if new_cursor < 0 || new_cursor > s {
                    return -1;
                }
                *cursor = new_cursor as usize;
                new_cursor
            }
            VNode::FsNode { node, cursor } => {
                let s = node.size() as isize;
                let new_cursor = match whence {
                    0 => offset,                    // SEEK_SET
                    1 => *cursor as isize + offset, // SEEK_CUR
                    2 => s + offset,                // SEEK_END
                    _ => return -1,
                };
                if new_cursor < 0 || new_cursor > s {
                    return -1;
                }
                *cursor = new_cursor as usize;
                new_cursor
            }
            VNode::FbDevice { cursor } => {
                let info = unsafe { crate::graphics::FRAMEBUFFER_INFO };
                if let Some(fb) = info {
                    let s = (fb.height * fb.stride * 4) as isize;
                    let new_pos = match whence {
                        0 => offset,
                        1 => *cursor as isize + offset,
                        2 => s + offset,
                        _ => return -1,
                    };
                    if new_pos < 0 || new_pos > s {
                        return -1;
                    }
                    *cursor = new_pos as usize;
                    *cursor as isize
                } else {
                    -1
                }
            }
            VNode::Directory { .. } | VNode::PcSpeakerDevice | VNode::DspAudioDevice | VNode::TtyDevice { .. } | VNode::InputEventDevice { .. } | VNode::InputMiceDevice { .. } | VNode::NullDevice | VNode::RandomDevice | VNode::ZeroDevice | VNode::DrmDevice { .. } | VNode::SndControlDevice { .. } | VNode::SndPcmDevice { .. } | VNode::Epoll(..) | VNode::EventFd(..) | VNode::TimerFd(..) | VNode::SignalFd(..) | VNode::Inotify(..) | VNode::FuseDevice | VNode::Namespace(_) | VNode::SeccompListener(_) | VNode::FsContext(_) | VNode::MountFd(_) => 0,
        }
    }

    pub fn read_vnode(vnode: &Arc<SpinLock<VNode>>, buf: &mut [u8]) -> Result<usize, u64> {
        let pipe_info = {
            let mut v = vnode.lock();
            match &mut *v {
                VNode::Pipe {
                    shared,
                    end,
                    nonblock,
                    ..
                } => Some((shared.clone(), *end, *nonblock)),
                _ => None,
            }
        };
        match pipe_info {
            Some((shared, end, nonblock)) => Self::read_pipe_impl(shared, end, nonblock, buf),
            None => {
                let mut v = vnode.lock();
                v.read(buf)
            }
        }
    }

    pub fn write_vnode(vnode: &Arc<SpinLock<VNode>>, buf: &[u8]) -> Result<usize, u64> {
        let pipe_info = {
            let mut v = vnode.lock();
            match &mut *v {
                VNode::Pipe {
                    shared,
                    end,
                    nonblock,
                    ..
                } => Some((shared.clone(), *end, *nonblock)),
                _ => None,
            }
        };
        match pipe_info {
            Some((shared, end, nonblock)) => Self::write_pipe_impl(shared, end, nonblock, buf),
            None => {
                let mut v = vnode.lock();
                v.write(buf)
            }
        }
    }

    /// Open one endpoint of a named FIFO: the rendezvous half of `open(2)`
    /// on a FIFO path. `accmode` is `flags & O_ACCMODE` (0 = O_RDONLY,
    /// 1 = O_WRONLY, 2 = O_RDWR; 3 is rejected by the caller).
    ///
    /// The handshake state is the existing token strong-count discipline --
    /// no new counters: a pending opener clones its side's token under the
    /// buffer lock *before* parking, so the peer's
    /// `strong_count(peer_token) > 1` check sees it (the same shape as
    /// Linux incrementing `pipe->readers`/`writers` before the wait).
    ///
    /// Linux semantics (`fifo(7)`, `open(2)`):
    /// - `O_RDONLY` blocking parks until a writer opens;
    /// - `O_RDONLY|O_NONBLOCK` succeeds immediately;
    /// - `O_WRONLY` blocking parks until a reader opens;
    /// - `O_WRONLY|O_NONBLOCK` is `ENXIO` without a reader;
    /// - `O_RDWR` succeeds immediately holding both tokens.
    pub fn fifo_open_endpoint(
        shared: Arc<SpinLock<PipeBuffer>>,
        accmode: u64,
        nonblock: bool,
    ) -> Result<VNode, u64> {
        let mut my_read: Option<Arc<()>> = None;
        let mut my_write: Option<Arc<()>> = None;
        loop {
            let proceed = {
                let pb = shared.lock();
                if my_read.is_none() && accmode != 1 {
                    my_read = Some(pb.read_token.clone());
                }
                if my_write.is_none() && accmode != 0 {
                    my_write = Some(pb.write_token.clone());
                }
                let has_r = Arc::strong_count(&pb.read_token) > 1;
                let has_w = Arc::strong_count(&pb.write_token) > 1;
                match accmode {
                    0 => has_w || nonblock,
                    1 => {
                        if has_r {
                            true
                        } else if nonblock {
                            // No reader and we may not block: Linux ENXIO.
                            // Our cloned write token drops as the frame unwinds.
                            return Err(ENXIO);
                        } else {
                            false
                        }
                    }
                    _ => true, // O_RDWR takes both ends (Linux)
                }
                // pb guard dropped here, before any park/wake (AGENTS §1).
            };
            if proceed {
                break;
            }
            block_current_thread(PendingBlock::PipeWait);
        }
        let end = match accmode {
            0 => PipeEnd::Read,
            1 => PipeEnd::Write,
            _ => PipeEnd::ReadWrite,
        };
        let (token, token2) = match accmode {
            0 => (my_read.expect("fifo open: read token"), None),
            1 => (my_write.expect("fifo open: write token"), None),
            _ => (
                my_read.expect("fifo open: read token"),
                Some(my_write.expect("fifo open: write token")),
            ),
        };
        // A peer may be parked in open waiting for exactly this side: wake it
        // (pipe readers/writers also wake spuriously and re-park; accepted,
        // same as every other broad pipe wake).
        wake_pipe_waiters();
        Ok(VNode::Pipe { shared, end, nonblock, token, token2 })
    }

    pub fn read_pipe_impl(
        shared: Arc<SpinLock<PipeBuffer>>,
        end: PipeEnd,
        nonblock: bool,
        buf: &mut [u8],
    ) -> Result<usize, u64> {
        if matches!(end, PipeEnd::Write) {
            return Err(syscalls::EBADF);
        }
        loop {
            let mut pipe_buf = shared.lock();
            if pipe_buf.buffer.is_empty() {
                if Arc::strong_count(&pipe_buf.write_token) == 1 {
                    return Ok(0); // EOF - all write ends closed
                }
                if nonblock {
                    return Err(syscalls::EAGAIN);
                }
                drop(pipe_buf);
                block_current_thread(PendingBlock::PipeWait);
                continue;
            }
            let mut n = 0;
            while n < buf.len() {
                match pipe_buf.buffer.pop_front() {
                    Some(b) => {
                        buf[n] = b;
                        n += 1;
                    }
                    None => break,
                }
            }
            if n > 0 {
                pipe_buf.out_gen += 1;
            }
            drop(pipe_buf);
            wake_pipe_waiters();
            return Ok(n);
        }
    }

    pub fn write_pipe_impl(
        shared: Arc<SpinLock<PipeBuffer>>,
        end: PipeEnd,
        nonblock: bool,
        buf: &[u8],
    ) -> Result<usize, u64> {
        if matches!(end, PipeEnd::Read) {
            return Err(syscalls::EBADF);
        }
        loop {
            let mut pipe_buf = shared.lock();
            if Arc::strong_count(&pipe_buf.read_token) == 1 {
                return Err(syscalls::EPIPE);
            }
            if pipe_buf.buffer.len() == pipe_buf.capacity {
                if nonblock {
                    return Err(syscalls::EAGAIN);
                }
                drop(pipe_buf);
                block_current_thread(PendingBlock::PipeWait);
                continue;
            }
            let mut n = 0;
            for &b in buf {
                if pipe_buf.buffer.len() == pipe_buf.capacity {
                    break;
                }
                pipe_buf.buffer.push_back(b);
                n += 1;
            }
            if n > 0 {
                pipe_buf.in_gen += 1;
            }
            drop(pipe_buf);
            wake_pipe_waiters();
            return Ok(n);
        }
    }
}

pub struct OpenFile {
    pub vnode: VNode,
    pub flags: u64,
    pub path: alloc::string::String,
}

impl OpenFile {
    pub fn clone_vnode(&self) -> VNode {
        self.vnode.clone()
    }

    /// True for an `O_PATH` descriptor: a location handle, not a data
    /// stream (Linux `f_mode == 0`). It stays usable for exactly what Linux
    /// allows on such a handle -- `*at()` dirfd arguments, `fstat`,
    /// `fchdir`, `dup`, `fcntl`, `readlinkat(fd, "")` and
    /// `/proc/self/fd/N` reopening -- and nothing else.
    pub fn is_path_handle(&self) -> bool {
        is_path_flags(self.flags)
    }

    /// Gate for every data or mutating fd entry point.
    ///
    /// An `O_PATH` handle has no data access on Linux (`f_mode == 0`), so
    /// reading, writing or changing file state through one is `EBADF` --
    /// never the underlying vnode's answer and never success. Centralized
    /// here so every entry point applies the same rule.
    pub fn require_data_access(&self) -> Result<(), u64> {
        if self.is_path_handle() {
            Err(crate::errno::sys::EBADF)
        } else {
            Ok(())
        }
    }

    /// Filesystem statistics for this open file (`fstatfs(2)`).
    ///
    /// Resolves through the vnode only. Re-resolving the remembered
    /// `path` here would take the mount namespace -- and with it the
    /// process lock -- while the caller already holds this file's lock;
    /// `mount::statfs_for_path` is the path-based entry point, so a
    /// caller that wants full mount flags can run it on `self.path`
    /// before locking the fd.
    pub fn statfs(&self) -> FsStats {
        self.vnode.statfs()
    }
}

impl OpenFile {
    pub fn read(&mut self, buf: &mut [u8], key: usize) -> Result<usize, u64> {
        // O_PATH is a handle, not a data stream (Linux f_mode == 0):
        // read/write-family operations are EBADF whatever the vnode is.
        self.require_data_access()?;
        // O_NONBLOCK must be honored from the OpenFile (the VNode carries no
        // flags); libevdev reads until EAGAIN and deadlocks otherwise.
        // key is the OpenFile Arc pointer: selects this open's private evdev
        // stream, Linux-like (dup/fork share it). Device from our own path.
        if let VNode::InputEventDevice { minor } | VNode::InputMiceDevice { minor } = self.vnode {
            return Self::drain_input_events(key, minor, buf, self.flags & 0o4000 != 0);
        }
        if let VNode::UnixSocket(sock) = &self.vnode {
            return crate::syscalls::net::sock_read(
                sock,
                buf,
                self.flags & 0o4000 != 0,
                false,
            );
        }
        if let VNode::InetSocket(inet) = &self.vnode {
            return crate::syscalls::net::inet_read(
                inet,
                buf,
                self.flags & 0o4000 != 0,
                false,
            );
        }
        if let VNode::PtyMaster(pty) = &self.vnode {
            return crate::fs::pty::pty_master_read(pty, buf, self.flags & 0o4000 != 0);
        }
        if let VNode::PtySlave(pty) = &self.vnode {
            return crate::fs::pty::pty_slave_read(pty, buf, self.flags & 0o4000 != 0);
        }
        if let VNode::Inotify(state) = &self.vnode {
            let st = state.clone();
            return crate::fs::inotify::read_events(&st, buf, self.flags & 0o4000 != 0);
        }
        self.vnode.read(buf)
    }

    fn drain_input_events(key: usize, dev: usize, buf: &mut [u8], nonblock: bool) -> Result<usize, u64> {
        let event_size = core::mem::size_of::<crate::drivers::keyboard::InputEvent>();
        loop {
            let mut read_bytes = 0;
            {
                while read_bytes + event_size <= buf.len() {
                    if let Some(ev) = crate::drivers::keyboard::input_pop(key, dev) {
                        unsafe {
                            let src =
                                &ev as *const crate::drivers::keyboard::InputEvent as *const u8;
                            core::ptr::copy_nonoverlapping(
                                src,
                                buf[read_bytes..].as_mut_ptr(),
                                event_size,
                            );
                        }
                        read_bytes += event_size;
                    } else {
                        break;
                    }
                }
            }
            if read_bytes > 0 {
                return Ok(read_bytes);
            }
            if nonblock {
                return Err(crate::errno::sys::EAGAIN);
            }
            crate::tasks::block_current_thread(crate::tasks::PendingBlock::Input { reader: key, dev });
        }
    }

    pub fn write(&mut self, buf: &[u8]) -> Result<usize, u64> {
        // O_PATH handles have no data access (see `read` above).
        self.require_data_access()?;
        if let VNode::UnixSocket(sock) = &self.vnode {
            return crate::syscalls::net::sock_write(
                sock,
                buf,
                self.flags & 0o4000 != 0,
            );
        }
        if let VNode::InetSocket(inet) = &self.vnode {
            return crate::syscalls::net::inet_write(
                inet,
                buf,
                self.flags & 0o4000 != 0,
            );
        }
        if let VNode::PtyMaster(pty) = &self.vnode {
            return crate::fs::pty::pty_master_write(pty, buf, self.flags & 0o4000 != 0);
        }
        if let VNode::PtySlave(pty) = &self.vnode {
            return crate::fs::pty::pty_slave_write(pty, buf, self.flags & 0o4000 != 0);
        }
        // Handle O_APPEND (0o2000 = 1024)
        const O_APPEND: u64 = 0o2000;
        if (self.flags & O_APPEND) != 0 {
            if let VNode::FsNode { node, cursor } = &mut self.vnode {
                *cursor = node.size();
            }
        }
        let r = self.vnode.write(buf);
        // inotify: a successful write to a regular file is IN_MODIFY on
        // the file itself. Centralized here so sys_write, writev and
        // sendfile (all via write_file -> this method) emit exactly one
        // event per write call. No locks are held at this point beyond
        // `&mut self` (callers use the cloned-vnode dispatch), and
        // notify() itself is a fast no-op when no watches exist.
        if let Ok(n) = r {
            if n > 0 {
                if let VNode::FsNode { node, .. } = &self.vnode {
                    let node = node.clone();
                    let path = self.path.clone();
                    crate::fs::inotify::notify_node_fallback(
                        &node,
                        Some(&path),
                        crate::fs::inotify::IN_MODIFY,
                        0,
                        &[],
                    );
                }
            }
        }
        r
    }

    // Cursor accessors for the unlocked fallback dispatch in
    // read_file/write_file below.
    fn vnode_cursor(v: &VNode) -> Option<usize> {
        match v {
            VNode::FsNode { cursor, .. }
            | VNode::BlockFile { cursor, .. }
            | VNode::InitrdFile { cursor, .. }
            | VNode::BlockDevice { cursor, .. }
            | VNode::Directory { cursor, .. }
            | VNode::FbDevice { cursor } => Some(*cursor),
            _ => None,
        }
    }

    fn set_vnode_cursor(v: &mut VNode, c: usize) {
        match v {
            VNode::FsNode { cursor, .. }
            | VNode::BlockFile { cursor, .. }
            | VNode::InitrdFile { cursor, .. }
            | VNode::BlockDevice { cursor, .. }
            | VNode::Directory { cursor, .. }
            | VNode::FbDevice { cursor } => *cursor = c,
            _ => {}
        }
    }

    pub fn read_file(file: &Arc<SpinLock<OpenFile>>, buf: &mut [u8]) -> Result<usize, u64> {
        let (vnode_clone, flags) = {
            let f = file.lock();
            // O_PATH: no data access at all (Linux f_mode == 0). Checked
            // before the per-type arms so an O_PATH handle on a pipe, socket
            // or tty is EBADF too, not just regular files.
            f.require_data_access()?;
            (f.vnode.clone(), f.flags)
        };
        let nonblock = flags & 0o4000 != 0;
        let key = Arc::as_ptr(file) as usize;

        match vnode_clone {
            VNode::Pipe { shared, end, nonblock, .. } => {
                VNode::read_pipe_impl(shared, end, nonblock, buf)
            }
            VNode::InputEventDevice { minor } | VNode::InputMiceDevice { minor } => {
                Self::drain_input_events(key, minor, buf, nonblock)
            }
            VNode::UnixSocket(sock) => {
                crate::syscalls::net::sock_read(&sock, buf, nonblock, false)
            }
            VNode::InetSocket(inet) => {
                crate::syscalls::net::inet_read(&inet, buf, nonblock, false)
            }
            VNode::UdpSocket(udp) => {
                crate::syscalls::net::udp_read(&udp, buf, nonblock)
            }
            VNode::SndPcmDevice { sub } => {
                if sub.is_playback() {
                    return Err((-(crate::errno::EBADFD.0 as i64)) as u64);
                }
                crate::drivers::sound::sys_result(sub.transfer(buf.as_ptr() as u64, buf.len() as u64, nonblock))
                    .map(|n| n as usize)
            }
            VNode::SndControlDevice { .. } => {
                crate::drivers::sound::sys_result(crate::drivers::sound::ctl::read_event(buf.len(), nonblock))
            }
            // Reading a directory is EISDIR, not EOF. Falling through to
            // `VNode::read` already does this, but the fallback must never be
            // reached with a *fabricated* vnode: a program that probes for a
            // file and gets a directory handle back will loop forever on a
            // read that keeps returning 0.
            VNode::Directory { .. } => Err(crate::errno::sys::EISDIR),
            VNode::PtyMaster(pty) => {
                crate::fs::pty::pty_master_read(&pty, buf, nonblock)
            }
            VNode::PtySlave(pty) => {
                crate::fs::pty::pty_slave_read(&pty, buf, nonblock)
            }
            VNode::TtyDevice { vt } => {
                // Resolve vt 0 (the /dev/tty, /dev/tty0, /dev/console aliases)
                // per read, so a process that opened /dev/tty0 follows the user
                // across a VT switch. Reading drains only this VT's queue, which
                // is what makes per-VT input independent.
                crate::syscalls::read_tty_vt(vt, buf)
            }
            VNode::Inotify(state) => {
                crate::fs::inotify::read_events(&state, buf, nonblock)
            }
            _ => {
                // Enforce the fd's open access mode (O_RDONLY/O_WRONLY/O_RDWR)
                // for regular-file vnodes, matching Linux's `vfs_read`
                // FMODE_READ check (fs/read_write.c). A read from an fd opened
                // O_WRONLY returns -EBADF. (Sockets/pipes/ptys are handled by
                // their own arms above; their directionality is fixed at
                // creation, not by these open flags.)
                const O_ACCMODE: u64 = 0o3;
                if flags & O_ACCMODE == 1 /* O_WRONLY */ {
                    return Err(crate::errno::sys::EBADF);
                }
                // Sleeping-lock audit: never hold the OpenFile guard across
                // vnode.read() -- FsNode read_at parks (ext4 SleepMutex/blk,
                // ext2 blk) and BlockFile parks in BLK_DEV io(); an irqsave
                // waiter on this guard then hits the same-CPU reentry panic /
                // 300-round budget (BLK_DEV precedent). Run the read on the
                // already-cloned vnode unlocked, write the cursor back under
                // a brief guard. Tradeoff: concurrent fallback reads on the
                // same fd may interleave the cursor (previously serialized);
                // single-threaded position semantics are unchanged.
                let mut vc = vnode_clone;
                let r = vc.read(buf);
                if r.is_ok() {
                    if let Some(c) = Self::vnode_cursor(&vc) {
                        let mut f = file.lock();
                        Self::set_vnode_cursor(&mut f.vnode, c);
                    }
                }
                r
            }
        }
    }

    pub fn write_file(file: &Arc<SpinLock<OpenFile>>, buf: &[u8]) -> Result<usize, u64> {
        let (vnode_clone, flags) = {
            let f = file.lock();
            // O_PATH: no data access (see read_file).
            f.require_data_access()?;
            (f.vnode.clone(), f.flags)
        };
        let nonblock = flags & 0o4000 != 0;

        match vnode_clone {
            VNode::Pipe { shared, end, nonblock, .. } => {
                VNode::write_pipe_impl(shared, end, nonblock, buf)
            }
            VNode::UnixSocket(sock) => {
                crate::syscalls::net::sock_write(&sock, buf, nonblock)
            }
            VNode::InetSocket(inet) => {
                crate::syscalls::net::inet_write(&inet, buf, nonblock)
            }
            VNode::UdpSocket(udp) => {
                crate::syscalls::net::udp_write(&udp, buf, nonblock)
            }
            VNode::PtyMaster(pty) => {
                crate::fs::pty::pty_master_write(&pty, buf, nonblock)
            }
            VNode::PtySlave(pty) => {
                crate::fs::pty::pty_slave_write(&pty, buf, nonblock)
            }
            VNode::SndPcmDevice { sub } => {
                if !sub.is_playback() {
                    return Err((-(crate::errno::EBADFD.0 as i64)) as u64);
                }
                crate::drivers::sound::sys_result(sub.transfer(buf.as_ptr() as u64, buf.len() as u64, nonblock))
                    .map(|n| n as usize)
            }
            _ => {
                // Enforce the fd's open access mode for regular-file vnodes,
                // matching Linux's `vfs_write` FMODE_WRITE check. A write to an
                // fd opened O_RDONLY returns -EBADF — a genuine permission
                // bypass otherwise (the caller failed the write check at open
                // time but could still modify the file here).
                const O_ACCMODE: u64 = 0o3;
                if flags & O_ACCMODE == 0 /* O_RDONLY */ {
                    return Err(crate::errno::sys::EBADF);
                }
                // Sleeping-lock audit: same unlocked-clone dispatch as
                // read_file (write_at parks likewise). O_APPEND applies
                // inside OpenFile::write on the clone; cursor written back.
                let mut oc = {
                    let f = file.lock();
                    OpenFile { vnode: f.vnode.clone(), flags: f.flags, path: f.path.clone() }
                };
                let r = oc.write(buf);
                if r.is_ok() {
                    if let Some(c) = Self::vnode_cursor(&oc.vnode) {
                        let mut f = file.lock();
                        Self::set_vnode_cursor(&mut f.vnode, c);
                    }
                }
                r
            }
        }
    }
}

// ── Extended attributes (xattr) ─────────────────────────────────────────────
//
// In-memory only: nothing is written to disk. The VFS "inode" is the
// `FileNode` trait object, and most filesystems build a fresh node per
// lookup (ext2/ext4), so the attributes cannot live on the concrete node:
// they are kept in this table keyed by a stable per-inode identity
// (`FileNode::cache_id`, falling back to stat's `(st_dev, st_ino)` pair).
// An attribute set through one lookup is therefore visible through the
// next, for as long as the kernel runs. A set is dropped when the inode's
// last directory entry is removed (`xattr_forget`, called from unlink) so a
// reused inode number cannot inherit stale attributes.
//
// Namespace policy mirrors Linux's `xattr_permission`/`xattr_resolve_name`
// (`fs/xattr.c`): only `user.*` attributes are stored here. `trusted.*` and
// `security.*` are privileged namespaces with no consumer in this kernel
// (no LSM, no capability storage), `system.*` needs POSIX ACL support this
// VFS does not have, and a name without a known prefix has no handler.

/// Linux `XATTR_NAME_MAX`: longest accepted attribute name, in bytes.
pub const XATTR_NAME_MAX: usize = 255;
/// Linux `XATTR_SIZE_MAX`: largest single attribute value.
pub const XATTR_SIZE_MAX: usize = 65536;
/// Per-inode budget for the sum of every name and value. Linux's limit is
/// filesystem-specific (one block on ext4); 128 KiB lets any single
/// `XATTR_SIZE_MAX` value plus its name fit while bounding the table.
pub const XATTR_TOTAL_MAX: usize = 128 * 1024;
/// `setxattr(2)` flags (Linux uapi `<linux/xattr.h>`).
pub const XATTR_CREATE: u32 = 0x1;
pub const XATTR_REPLACE: u32 = 0x2;

const XATTR_USER_PREFIX: &str = "user.";
const XATTR_TRUSTED_PREFIX: &str = "trusted.";
const XATTR_SECURITY_PREFIX: &str = "security.";
const XATTR_SYSTEM_PREFIX: &str = "system.";

/// Stable identity of one inode for xattr storage.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum XattrKey {
    /// `FileNode::cache_id`: unique across mounted filesystems and never
    /// reused within one (tmpfs counter, ext `(fs_id << 32) | ino`).
    CacheId(u64),
    /// `(st_dev, st_ino)` for inodes without a cache id (vfat's directory
    /// slot). Only used when `st_ino` is non-zero -- a stat stub reporting
    /// zeros everywhere would otherwise alias every node of that
    /// filesystem into one bucket.
    DevIno(u64, u64),
}

struct XattrSet {
    map: alloc::collections::BTreeMap<alloc::string::String, alloc::vec::Vec<u8>>,
    /// Sum of every stored name length and value length.
    total: usize,
}

static XATTR_TABLE: SpinLock<alloc::collections::BTreeMap<XattrKey, Arc<SpinLock<XattrSet>>>> =
    SpinLock::new(alloc::collections::BTreeMap::new());

/// Identity of `node`'s inode for xattr storage, or `None` when it has no
/// stable identity (pseudo-filesystem singletons): those answer
/// EOPNOTSUPP, like Linux's pseudo filesystems do for user attributes.
fn xattr_key(node: &dyn FileNode) -> Option<XattrKey> {
    let id = node.cache_id();
    if id != 0 {
        return Some(XattrKey::CacheId(id));
    }
    let st = node.stat();
    if st.st_ino != 0 {
        Some(XattrKey::DevIno(st.st_dev, st.st_ino))
    } else {
        None
    }
}

/// The store of `key`, looked up without creating it.
fn xattr_lookup(key: XattrKey) -> Option<Arc<SpinLock<XattrSet>>> {
    XATTR_TABLE.lock().get(&key).cloned()
}

/// The store of `key`, created on first write. Lock order is
/// XATTR_TABLE -> XattrSet, never the reverse (the table guard is
/// released before the set guard is taken).
fn xattr_store(key: XattrKey) -> Arc<SpinLock<XattrSet>> {
    let mut table = XATTR_TABLE.lock();
    if let Some(s) = table.get(&key) {
        return s.clone();
    }
    let s = Arc::new(SpinLock::new(XattrSet { map: alloc::collections::BTreeMap::new(), total: 0 }));
    table.insert(key, s.clone());
    s
}

/// Drop `node`'s xattr set. Called when the last directory entry goes away
/// so a reused inode number starts clean.
pub fn xattr_forget(node: &dyn FileNode) {
    if let Some(key) = xattr_key(node) {
        XATTR_TABLE.lock().remove(&key);
    }
}

/// Whether any inode currently carries attributes. Lets the unlink path
/// skip its cleanup lookup on the (usual) system where xattrs are unused.
pub fn xattr_any() -> bool {
    !XATTR_TABLE.lock().is_empty()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum XattrNs {
    User,
    Trusted,
    Security,
    System,
    Unknown,
}

fn xattr_ns(name: &str) -> XattrNs {
    if name.starts_with(XATTR_USER_PREFIX) {
        XattrNs::User
    } else if name.starts_with(XATTR_TRUSTED_PREFIX) {
        XattrNs::Trusted
    } else if name.starts_with(XATTR_SECURITY_PREFIX) {
        XattrNs::Security
    } else if name.starts_with(XATTR_SYSTEM_PREFIX) {
        XattrNs::System
    } else {
        XattrNs::Unknown
    }
}

/// Name validation shared by every op: Linux's `import_xattr_name`
/// (ERANGE when empty or longer than `XATTR_NAME_MAX`) followed by
/// `xattr_resolve_name`'s EINVAL for a bare prefix ("user.").
fn xattr_check_name(name: &str) -> Result<(), u64> {
    if name.is_empty() || name.len() > XATTR_NAME_MAX {
        return Err(crate::errno::sys::ERANGE);
    }
    if matches!(name, "user." | "trusted." | "security." | "system.") {
        return Err(crate::errno::sys::EINVAL);
    }
    Ok(())
}

fn privileged() -> bool {
    crate::fs::perm::current_creds()
        .map(|c| c.cap_effective & crate::fs::perm::CAP_SYS_ADMIN != 0)
        .unwrap_or(false)
}

/// Permission for a write (set/remove): Linux's `xattr_permission(...,
/// MAY_WRITE)` plus the handler the VFS actually has.
fn xattr_write_check(node: &dyn FileNode, name: &str) -> Result<(), u64> {
    let st = node.stat();
    let kind = st.st_mode & 0o170000;
    match xattr_ns(name) {
        XattrNs::User => {
            // user.* only exists on regular files and directories; a
            // symlink/device/socket is EPERM on write (Linux, verified).
            if kind != 0o100000 && kind != 0o040000 {
                return Err(crate::errno::sys::EPERM);
            }
            let Some(creds) = crate::fs::perm::current_creds() else {
                return Err(crate::errno::sys::EPERM);
            };
            // Sticky directory: only the owner (or CAP_FOWNER) may write.
            if kind == 0o040000
                && st.st_mode & 0o1000 != 0
                && creds.uid != st.st_uid
                && creds.cap_effective & crate::fs::perm::CAP_FOWNER == 0
            {
                return Err(crate::errno::sys::EPERM);
            }
            let perms = crate::fs::perm::perms_of(node);
            match crate::fs::perm::check(&perms, &creds, crate::fs::perm::Access::Write) {
                crate::fs::perm::Decision::Allow => Ok(()),
                _ => Err(crate::errno::sys::EACCES),
            }
        }
        // Security attributes can be stored by a privileged caller
        // (CAP_SYS_ADMIN per Linux xattr_permission).
        XattrNs::Security => {
            if privileged() {
                Ok(())
            } else {
                Err(crate::errno::sys::EPERM)
            }
        }
        // Trusted attributes can be stored by a privileged caller
        // (CAP_SYS_ADMIN per Linux xattr_permission).
        XattrNs::Trusted => {
            if privileged() {
                Ok(())
            } else {
                Err(crate::errno::sys::EPERM)
            }
        }
        // Security attributes: privileged callers can read them.
        XattrNs::Security => {
            let Some(creds) = crate::fs::perm::current_creds() else {
                return Err(crate::errno::sys::EPERM);
            };
            let perms = crate::fs::perm::perms_of(node);
            match crate::fs::perm::check(&perms, &creds, crate::fs::perm::Access::Read) {
                crate::fs::perm::Decision::Allow => Ok(()),
                _ => Err(crate::errno::sys::EACCES),
            }
        }
        // Trusted attributes can be read by a privileged caller.
        XattrNs::Trusted => {
            let Some(creds) = crate::fs::perm::current_creds() else {
                return Err(crate::errno::sys::EPERM);
            };
            let perms = crate::fs::perm::perms_of(node);
            match crate::fs::perm::check(&perms, &creds, crate::fs::perm::Access::Read) {
                crate::fs::perm::Decision::Allow => Ok(()),
                _ => Err(crate::errno::sys::EACCES),
            }
        }
        // system.* needs a filesystem handler (POSIX ACLs) that this VFS
        // does not have; Linux answers EOPNOTSUPP there too.
        XattrNs::System | XattrNs::Unknown => Err(crate::errno::sys::EOPNOTSUPP),
    }
}

/// Permission for a read (get/list): Linux's `xattr_permission(...,
/// MAY_READ)`.
fn xattr_read_check(node: &dyn FileNode, name: &str) -> Result<(), u64> {
    let st = node.stat();
    let kind = st.st_mode & 0o170000;
    match xattr_ns(name) {
        XattrNs::User => {
            if kind != 0o100000 && kind != 0o040000 {
                // Nothing can be stored there (the write path refuses);
                // Linux answers ENODATA for a read on such an inode.
                return Err(crate::errno::sys::ENODATA);
            }
            let Some(creds) = crate::fs::perm::current_creds() else {
                return Ok(());
            };
            let perms = crate::fs::perm::perms_of(node);
            match crate::fs::perm::check(&perms, &creds, crate::fs::perm::Access::Read) {
                crate::fs::perm::Decision::Allow => Ok(()),
                _ => Err(crate::errno::sys::EACCES),
            }
        }
        // Nothing privileged is stored here: a read is simply "no data"
        // (Linux also answers ENODATA to an unprivileged trusted.* read).
        XattrNs::Trusted | XattrNs::Security => Err(crate::errno::sys::ENODATA),
        XattrNs::System | XattrNs::Unknown => Err(crate::errno::sys::EOPNOTSUPP),
    }
}

/// `setxattr`/`fsetxattr` on `node`: store one attribute.
pub fn xattr_set(node: &dyn FileNode, name: &str, value: &[u8], flags: u32) -> Result<(), u64> {
    xattr_check_name(name)?;
    if value.len() > XATTR_SIZE_MAX {
        return Err(crate::errno::sys::E2BIG);
    }
    if flags & !(XATTR_CREATE | XATTR_REPLACE) != 0 {
        return Err(crate::errno::sys::EINVAL);
    }
    xattr_write_check(node, name)?;
    let key = xattr_key(node).ok_or(crate::errno::sys::EOPNOTSUPP)?;
    let store = xattr_store(key);
    let mut set = store.lock();
    let old = set.map.get(name).map(|v| v.len());
    if flags & XATTR_CREATE != 0 && old.is_some() {
        return Err(crate::errno::sys::EEXIST);
    }
    if flags & XATTR_REPLACE != 0 && old.is_none() {
        return Err(crate::errno::sys::ENODATA);
    }
    let base = set.total.saturating_sub(name.len() + old.unwrap_or(0));
    let total = base + name.len() + value.len();
    if total > XATTR_TOTAL_MAX {
        return Err(crate::errno::sys::ENOSPC);
    }
    set.map.insert(alloc::string::String::from(name), alloc::vec::Vec::from(value));
    set.total = total;
    Ok(())
}

/// `getxattr`/`fgetxattr` on `node`; `ENODATA` when the attribute is absent.
pub fn xattr_get(node: &dyn FileNode, name: &str) -> Result<alloc::vec::Vec<u8>, u64> {
    xattr_check_name(name)?;
    xattr_read_check(node, name)?;
    let key = xattr_key(node).ok_or(crate::errno::sys::EOPNOTSUPP)?;
    let Some(store) = xattr_lookup(key) else {
        return Err(crate::errno::sys::ENODATA);
    };
    let set = store.lock();
    match set.map.get(name) {
        Some(v) => Ok(v.clone()),
        None => Err(crate::errno::sys::ENODATA),
    }
}

/// `listxattr`/`flistxattr` on `node`: stored names in deterministic order.
pub fn xattr_list(node: &dyn FileNode) -> alloc::vec::Vec<alloc::string::String> {
    let Some(key) = xattr_key(node) else {
        return alloc::vec::Vec::new();
    };
    match xattr_lookup(key) {
        Some(store) => store.lock().map.keys().cloned().collect(),
        None => alloc::vec::Vec::new(),
    }
}

/// `removexattr`/`fremovexattr` on `node`.
pub fn xattr_remove(node: &dyn FileNode, name: &str) -> Result<(), u64> {
    xattr_check_name(name)?;
    xattr_write_check(node, name)?;
    let key = xattr_key(node).ok_or(crate::errno::sys::EOPNOTSUPP)?;
    let Some(store) = xattr_lookup(key) else {
        return Err(crate::errno::sys::ENODATA);
    };
    let mut set = store.lock();
    match set.map.remove(name) {
        Some(v) => {
            set.total = set.total.saturating_sub(name.len() + v.len());
            Ok(())
        }
        None => Err(crate::errno::sys::ENODATA),
    }
}


