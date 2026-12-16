//! New mount API (Linux 6.8): kernel objects, UAPI constants and helpers.
//!
//! The API is split across three fd-backed objects:
//!
//! | fd | VNode | kernel object |
//! |---|---|---|
//! | `fsopen`/`fspick` | [`VNode::FsContext`] | [`FsContext`] |
//! | `fsmount`/`open_tree(CLONE)` | [`VNode::MountFd`] | [`MountFd`] |
//!
//! Nothing here is a new mount table: the table stays
//! `MountNamespace.mounts: SpinLock<Vec<Arc<Mount>>>` (`fs/ns.rs`) and
//! `move_mount` attaches to it through `mount_add`. The objects only carry the
//! bits a client configures before that attach.
//!
//! ## Locks (AGENTS.md §1)
//!
//! `process.lock()` (fd table) → *drop* → `MountNamespace.mounts` /
//! `FILESYSTEMS` → leaf `SpinLock<FsContext>` / `SpinLock<MountFd>`.
//!
//! Never hold `process.lock()` across `current_ns()`, `mounts.lock()`,
//! `mount_fs` or a path lookup; never hold `mounts.lock()` across
//! `set_mount_flags` or a lookup. The helpers below clone what
//! they need out of the fd table and drop the guard before returning.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use crate::arch::sync::spinlock::SpinLock;
use crate::fs::mount::Mount;
use crate::fs::vfs::{OpenFile, VNode};

// ────────────────────────────────────────────────────────────────────────────
// UAPI constants (Linux 6.8; names verbatim from <linux/mount.h>)
// ────────────────────────────────────────────────────────────────────────────

// open_tree(2)
pub const OPEN_TREE_CLONE: u32 = 1;
pub const OPEN_TREE_CLOEXEC: u32 = 0o2000000; // O_CLOEXEC
pub const AT_SYMLINK_NOFOLLOW: u32 = 0x100;
pub const AT_NO_AUTOMOUNT: u32 = 0x800;
pub const AT_EMPTY_PATH: u32 = 0x1000;
pub const AT_RECURSIVE: u32 = 0x8000;

// move_mount(2)
pub const MOVE_MOUNT_F_SYMLINKS: u32 = 0x00000001;
pub const MOVE_MOUNT_F_AUTOMOUNTS: u32 = 0x00000002;
pub const MOVE_MOUNT_F_EMPTY_PATH: u32 = 0x00000004;
pub const MOVE_MOUNT_T_SYMLINKS: u32 = 0x00000010;
pub const MOVE_MOUNT_T_AUTOMOUNTS: u32 = 0x00000020;
pub const MOVE_MOUNT_T_EMPTY_PATH: u32 = 0x00000040;
pub const MOVE_MOUNT_SET_GROUP: u32 = 0x00000100;
pub const MOVE_MOUNT_BENEATH: u32 = 0x00000200;
pub const MOVE_MOUNT__MASK: u32 = 0x00000177;

// fsopen(2) / fsmount(2) / fspick(2)
pub const FSOPEN_CLOEXEC: u32 = 0x00000001;
pub const FSMOUNT_CLOEXEC: u32 = 0x00000001;
pub const FSPICK_CLOEXEC: u32 = 0x00000001;
pub const FSPICK_SYMLINK_NOFOLLOW: u32 = 0x00000002;
pub const FSPICK_NO_AUTOMOUNT: u32 = 0x00000004;
pub const FSPICK_EMPTY_PATH: u32 = 0x00000008;

// fsconfig(2) commands
pub const FSCONFIG_SET_FLAG: u32 = 0;
pub const FSCONFIG_SET_STRING: u32 = 1;
pub const FSCONFIG_SET_BINARY: u32 = 2;
pub const FSCONFIG_SET_PATH: u32 = 3;
pub const FSCONFIG_SET_PATH_EMPTY: u32 = 4;
pub const FSCONFIG_SET_FD: u32 = 5;
pub const FSCONFIG_CMD_CREATE: u32 = 6;
pub const FSCONFIG_CMD_RECONFIGURE: u32 = 7;
pub const FSCONFIG_CMD_CREATE_EXCL: u32 = 8;

// mount_setattr(2) / fsmount(2) attributes
pub const MOUNT_ATTR_RDONLY: u64 = 0x00000001;
pub const MOUNT_ATTR_NOSUID: u64 = 0x00000002;
pub const MOUNT_ATTR_NODEV: u64 = 0x00000004;
pub const MOUNT_ATTR_NOEXEC: u64 = 0x00000008;
pub const MOUNT_ATTR__ATIME: u64 = 0x00000070;
pub const MOUNT_ATTR_RELATIME: u64 = 0x00000000;
pub const MOUNT_ATTR_NOATIME: u64 = 0x00000010;
pub const MOUNT_ATTR_STRICTATIME: u64 = 0x00000020;
pub const MOUNT_ATTR_NODIRATIME: u64 = 0x00000080;
pub const MOUNT_ATTR_IDMAP: u64 = 0x00100000;
pub const MOUNT_ATTR_NOSYMFOLLOW: u64 = 0x00200000;
pub const MOUNT_ATTR_ALL: u64 = MOUNT_ATTR_RDONLY
    | MOUNT_ATTR_NOSUID
    | MOUNT_ATTR_NODEV
    | MOUNT_ATTR_NOEXEC
    | MOUNT_ATTR__ATIME
    | MOUNT_ATTR_NODIRATIME
    | MOUNT_ATTR_IDMAP
    | MOUNT_ATTR_NOSYMFOLLOW;

// statmount(2) mask bits
pub const STATMOUNT_SB_BASIC: u64 = 0x00000001;
pub const STATMOUNT_MNT_BASIC: u64 = 0x00000002;
pub const STATMOUNT_PROPAGATE_FROM: u64 = 0x00000004;
pub const STATMOUNT_MNT_ROOT: u64 = 0x00000008;
pub const STATMOUNT_MNT_POINT: u64 = 0x00000010;
pub const STATMOUNT_FS_TYPE: u64 = 0x00000020;
pub const STATMOUNT_MNT_ALL: u64 = STATMOUNT_SB_BASIC
    | STATMOUNT_MNT_BASIC
    | STATMOUNT_PROPAGATE_FROM
    | STATMOUNT_MNT_ROOT
    | STATMOUNT_MNT_POINT
    | STATMOUNT_FS_TYPE;

// listmount(2)
pub const LSMT_ROOT: u64 = u64::MAX; // (u64)-1
pub const MNT_ID_REQ_SIZE_VER0: usize = 24;

/// `AT_FDCWD` (fs/open.c).
pub const AT_FDCWD: i32 = -100;

/// The largest request/response header a statmount/listmount caller may name:
/// one page (`MNT_ID_REQ_SIZE` / statmount's buffer are page-bounded).
pub const MOUNT_API_PAGE_SIZE: usize = 4096;

// ────────────────────────────────────────────────────────────────────────────
// Kernel objects
// ────────────────────────────────────────────────────────────────────────────

/// An fs_context: the configuration state behind an `fsopen`/`fspick` fd.
///
/// One per fd. `root` is set by `FSCONFIG_CMD_CREATE`; `reconfigure` is set by
/// `fspick` (a mount to reconfigure) or by `fsmount` (the mount it just built,
/// which a later `FSCONFIG_CMD_RECONFIGURE` on the same context targets).
pub struct FsContext {
    /// Registered filesystem name. Static because it comes from
    /// `FILESYSTEMS` (`filesystem_by_name`), never from the caller's buffer.
    pub fs_name: &'static str,
    /// Parameters recorded by `FSCONFIG_SET_*`, in order.
    pub params: Vec<(String, FsParam)>,
    /// The `source=` parameter, if any (also kept in `params`).
    pub source: Option<String>,
    /// Filesystem root set by `FSCONFIG_CMD_CREATE` (None before it).
    pub root: Option<Arc<dyn crate::fs::vfs::FileNode>>,
    /// Mount picked by `fspick`, or the mount `fsmount` last built.
    pub reconfigure: Option<Arc<Mount>>,
}

/// One recorded fsconfig parameter value.
#[derive(Clone)]
pub enum FsParam {
    /// `FSCONFIG_SET_FLAG`: key only.
    Flag,
    /// `FSCONFIG_SET_STRING`.
    Str(String),
    /// `FSCONFIG_SET_BINARY`: arbitrary bytes, length from `aux`.
    Binary(Vec<u8>),
    /// `FSCONFIG_SET_PATH` / `SET_PATH_EMPTY`: (path, dirfd).
    Path(String, i32),
    /// `FSCONFIG_SET_FD`: the verified fd number.
    Fd(i32),
}

/// A detached mount fd: a `Mount` not attached to any namespace, plus the
/// attributes accumulated on it by `mount_setattr` before it is attached.
pub struct MountFd {
    pub mount: Arc<Mount>,
    /// `MOUNT_ATTR_*` bits to set when this mount is attached (`move_mount`).
    pub attr_set: u64,
    /// `MOUNT_ATTR_*` bits to clear when this mount is attached.
    pub attr_clr: u64,
}

/// `struct mnt_id_req` (MNT_ID_REQ_SIZE_VER0 = 24 bytes).
///
/// `param` is the statmount request mask, and for listmount the last id the
/// caller saw (0 = start at the beginning).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct MntIdReq {
    pub size: u32,
    pub spare: u32,
    pub mnt_id: u64,
    pub param: u64,
}

/// `struct statmount` (Linux 6.8, 512-byte stable prefix).
///
/// Variable-length strings follow the header in `fs_type`, `mnt_root`,
/// `mnt_point` order and are referenced by byte offset from the start of
/// this struct.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Statmount {
    pub size: u32,
    pub mnt_opts: u32,
    pub mask: u64,
    pub sb_dev_major: u32,
    pub sb_dev_minor: u32,
    pub sb_magic: u64,
    pub sb_flags: u32,
    pub fs_type: u32,
    pub mnt_id: u64,
    pub mnt_parent_id: u64,
    pub mnt_id_old: u32,
    pub mnt_parent_id_old: u32,
    pub mnt_attr: u64,
    pub mnt_propagation: u64,
    pub mnt_peer_group: u64,
    pub mnt_master: u64,
    pub propagate_from: u64,
    pub mnt_root: u32,
    pub mnt_point: u32,
    pub spare2: [u64; 50],
}

impl Default for Statmount {
    fn default() -> Self {
        Self {
            size: 0,
            mnt_opts: 0,
            mask: 0,
            sb_dev_major: 0,
            sb_dev_minor: 0,
            sb_magic: 0,
            sb_flags: 0,
            fs_type: 0,
            mnt_id: 0,
            mnt_parent_id: 0,
            mnt_id_old: 0,
            mnt_parent_id_old: 0,
            mnt_attr: 0,
            mnt_propagation: 0,
            mnt_peer_group: 0,
            mnt_master: 0,
            propagate_from: 0,
            mnt_root: 0,
            mnt_point: 0,
            spare2: [0; 50],
        }
    }
}

// The header layout is ABI: sizeof(struct statmount) is 512 on 6.8 and the
// string offsets are fixed. A field order/type mistake here silently shifts
// every string offset, so assert the two load-bearing facts at compile time.
const _: () = assert!(core::mem::size_of::<Statmount>() == 512);
const _: () = assert!(core::mem::size_of::<MntIdReq>() == MNT_ID_REQ_SIZE_VER0);
const _: () = assert!(core::mem::offset_of!(Statmount, mnt_id) == 40);
const _: () = assert!(core::mem::offset_of!(Statmount, mnt_point) == 108);
const _: () = assert!(core::mem::offset_of!(Statmount, mnt_root) == 104);

// ────────────────────────────────────────────────────────────────────────────
// Helpers
// ────────────────────────────────────────────────────────────────────────────

/// CAP_SYS_ADMIN gate shared by the mount-API syscalls.
///
/// `None` means allowed; `Some(errno)` is the syscall result to return.
pub fn require_cap_sys_admin() -> Option<u64> {
    match crate::fs::perm::current_creds() {
        Some(c) if c.cap_effective & crate::fs::perm::CAP_SYS_ADMIN != 0 => None,
        _ => Some(crate::arch::x86_64::syscalls::EPERM),
    }
}

/// The `OpenFile` behind `fd`, as a shared Arc (dup/fork share it).
pub fn fd_open_file(fd: i32) -> Result<Arc<SpinLock<OpenFile>>, u64> {
    if fd < 0 {
        return Err(crate::arch::x86_64::syscalls::EBADF);
    }
    let thread = crate::tasks::current_thread()
        .ok_or(crate::arch::x86_64::syscalls::ESRCH)?;
    let proc_tmp = thread.lock().process.clone();
    let p = proc_tmp.lock();
    let file = p.fd_table.get(fd as usize).cloned().flatten();
    drop(p);
    file.ok_or(crate::arch::x86_64::syscalls::EBADF)
}

/// Clone the vnode and remembered path of `fd` out of the fd table.
///
/// Both guards (process, OpenFile) are dropped before returning, so the
/// caller never holds `process.lock()` while resolving paths or taking
/// mount/leaf locks.
pub fn fd_vnode_and_path(fd: i32) -> Result<(VNode, String), u64> {
    let file = fd_open_file(fd)?;
    let g = file.lock();
    let out = (g.vnode.clone(), g.path.clone());
    drop(g);
    Ok(out)
}

/// Rewrite the remembered path of `fd`'s open file description.
pub fn set_fd_path(fd: i32, path: &str) -> Result<(), u64> {
    let file = fd_open_file(fd)?;
    file.lock().path = String::from(path);
    Ok(())
}

/// Allocate an fd for `vnode`, remembering `path` (empty = anonymous).
///
/// `flags` is the raw open(2) flag word (O_CLOEXEC is honoured by
/// `alloc_fd_for_vnode`); mount-API `*_CLOEXEC` constants are translated by
/// the callers.
pub fn alloc_fd_with_path(vnode: VNode, flags: u64, path: &str) -> Result<u64, u64> {
    let (_, fd) =
        crate::arch::x86_64::syscalls::epoll::alloc_fd_for_vnode(vnode, flags)?;
    if !path.is_empty() {
        set_fd_path(fd as i32, path)?;
    }
    Ok(fd as u64)
}

/// Resolve an at-style (dirfd, path) pair to a canonical absolute path.
///
/// `empty_ok` reflects the caller's `*_EMPTY_PATH` flag: an empty path is
/// ENOENT without it; with it, AT_FDCWD means `/` and a dirfd means the fd's
/// remembered path (EBADF when that is not absolute).
pub fn resolve_at(dfd: i32, path: &str, empty_ok: bool) -> Result<String, u64> {
    if path.is_empty() {
        if !empty_ok {
            return Err(crate::arch::x86_64::syscalls::ENOENT);
        }
        if dfd == AT_FDCWD {
            return Ok(String::from("/"));
        }
        let (_, base) = fd_vnode_and_path(dfd)?;
        if base.is_empty() || !base.starts_with('/') {
            return Err(crate::arch::x86_64::syscalls::EBADF);
        }
        return Ok(base);
    }
    crate::arch::x86_64::syscalls::fsio::resolve_dirfd_path(dfd, path)
        .ok_or(crate::arch::x86_64::syscalls::EBADF)
}

/// Translate a `MOUNT_ATTR_*` word to `MS_*` mount flags.
pub fn ms_from_attr(attr: u64) -> u64 {
    use crate::fs::mount::*;
    let mut ms = 0u64;
    if attr & MOUNT_ATTR_RDONLY != 0 {
        ms |= MS_RDONLY;
    }
    if attr & MOUNT_ATTR_NOSUID != 0 {
        ms |= MS_NOSUID;
    }
    if attr & MOUNT_ATTR_NODEV != 0 {
        ms |= MS_NODEV;
    }
    if attr & MOUNT_ATTR_NOEXEC != 0 {
        ms |= MS_NOEXEC;
    }
    match attr & MOUNT_ATTR__ATIME {
        MOUNT_ATTR_NOATIME => ms |= MS_NOATIME,
        MOUNT_ATTR_STRICTATIME => ms |= MS_STRICTATIME,
        // RELATIME (0) is the default: nothing to set.
        _ => {}
    }
    if attr & MOUNT_ATTR_NODIRATIME != 0 {
        ms |= MS_NODIRATIME;
    }
    if attr & MOUNT_ATTR_NOSYMFOLLOW != 0 {
        ms |= MS_NOSYMFOLLOW;
    }
    ms
}

/// Translate `MS_*` mount flags to a `MOUNT_ATTR_*` word (statmount).
pub fn attr_from_ms(ms: u64) -> u64 {
    use crate::fs::mount::*;
    let mut attr = 0u64;
    if ms & MS_RDONLY != 0 {
        attr |= MOUNT_ATTR_RDONLY;
    }
    if ms & MS_NOSUID != 0 {
        attr |= MOUNT_ATTR_NOSUID;
    }
    if ms & MS_NODEV != 0 {
        attr |= MOUNT_ATTR_NODEV;
    }
    if ms & MS_NOEXEC != 0 {
        attr |= MOUNT_ATTR_NOEXEC;
    }
    if ms & MS_NOATIME != 0 {
        attr |= MOUNT_ATTR_NOATIME;
    } else if ms & MS_STRICTATIME != 0 {
        attr |= MOUNT_ATTR_STRICTATIME;
    }
    if ms & MS_NODIRATIME != 0 {
        attr |= MOUNT_ATTR_NODIRATIME;
    }
    if ms & MS_NOSYMFOLLOW != 0 {
        attr |= MOUNT_ATTR_NOSYMFOLLOW;
    }
    attr
}

/// Validate a `mount_attr` request (mount_setattr/fsmount).
///
/// Unknown bits and idmapped mounts are refused; `__ATIME` must not be
/// cleared (Linux: atime changes are expressed by setting one of the three
/// atime values) and setting all three atime bits at once is invalid.
pub fn validate_mount_attr(attr_set: u64, attr_clr: u64) -> Result<(), u64> {
    let einval = crate::arch::x86_64::syscalls::EINVAL;
    if attr_set & !MOUNT_ATTR_ALL != 0 || attr_clr & !MOUNT_ATTR_ALL != 0 {
        return Err(einval);
    }
    if attr_set & MOUNT_ATTR_IDMAP != 0 || attr_clr & MOUNT_ATTR_IDMAP != 0 {
        return Err(einval);
    }
    if attr_clr & MOUNT_ATTR__ATIME != 0 {
        return Err(einval);
    }
    if attr_set & MOUNT_ATTR__ATIME == MOUNT_ATTR__ATIME {
        return Err(einval);
    }
    Ok(())
}

/// `statfs` magic for a mount's fstype, as Linux reports it.
///
/// Mirrors the private mapping in `arch/x86_64/syscalls/fsio/stat.rs`
/// (`magic_for_fstype`), reusing the same public `*_MAGIC` constants, so only
/// the fstype-to-constant table can drift. Keep both tables in sync.
pub fn magic_for_fstype(fstype: &str) -> u64 {
    use crate::arch::x86_64::syscalls::fsio::{
        CGROUP2_SUPER_MAGIC, EXT4_SUPER_MAGIC, MSDOS_SUPER_MAGIC, PROC_SUPER_MAGIC, SYSFS_MAGIC,
        TMPFS_MAGIC,
    };
    match fstype {
        "tmpfs" | "devtmpfs" => TMPFS_MAGIC,
        "sysfs" => SYSFS_MAGIC,
        "proc" => PROC_SUPER_MAGIC,
        "cgroup2" => CGROUP2_SUPER_MAGIC,
        "vfat" => MSDOS_SUPER_MAGIC,
        _ => EXT4_SUPER_MAGIC,
    }
}
