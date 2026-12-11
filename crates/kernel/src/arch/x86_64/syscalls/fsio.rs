use super::*;
mod poll;
// Poll/select moved to fsio/poll.rs.
pub(crate) use poll::*;
mod stat;
pub use stat::*;
mod mount;
pub use mount::*;
mod tty;
pub(crate) use tty::*;

pub static CONSOLE_KD_MODE: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0); // 0 = KD_TEXT, 1 = KD_GRAPHICS
pub static CONSOLE_KB_MODE: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(2); // 2 = K_UNICODE

/// Advisory byte-range locks for `fcntl(F_GETLK/F_SETLK/F_SETLKW)` and
/// the OFD variants, plus BSD `flock(2)` -- Ferrite `fs/locks.rs`
/// semantics ported onto DragOS primitives.
///
/// Design (per inode key = FsNode pointer):
/// - POSIX locks are owned by (process, inode): any close of an fd to
///   the inode by that process drops ALL its POSIX locks on it; locks
///   are not inherited across fork (child pid differs).
/// - OFD locks are owned by the open file description (OpenFile Arc
///   identity, shared by dup/fork): released when the last reference
///   to that OFD closes. `l_pid` is reported 0 for OFD locks.
/// - Ranges are inclusive [start, end]; unlocking/re-locking a subrange
///   splits existing ranges of the same owner (remnants survive).
/// - Blocking waits park on the broad PipeWait queue and re-test on
///   wake (the epoll pattern); every release wakes all waiters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LockOwner {
    Pid(u64),
    Ofd(usize),
}

#[derive(Clone, Copy)]
struct RangeLock {
    owner: LockOwner,
    pid: i32, // reported by F_GETLK (0 for OFD)
    exclusive: bool,
    start: u64,
    end: u64, // inclusive; u64::MAX = to EOF
}

#[derive(Clone, Copy)]
struct FlockEntry {
    file_id: usize,
    exclusive: bool,
}

const F_RDLCK: i16 = 0;
const F_WRLCK: i16 = 1;
const F_UNLCK: i16 = 2;

static RANGE_LOCKS: SpinLock<alloc::collections::BTreeMap<usize, alloc::vec::Vec<RangeLock>>> =
    SpinLock::new(alloc::collections::BTreeMap::new());
static FLOCK_TABLE: SpinLock<alloc::collections::BTreeMap<usize, alloc::vec::Vec<FlockEntry>>> =
    SpinLock::new(alloc::collections::BTreeMap::new());

fn lock_ranges_overlap(a_s: u64, a_e: u64, b_s: u64, b_e: u64) -> bool {
    a_s <= b_e && b_s <= a_e
}

/// Remove `owner`'s locks overlapping [start, end], keeping split
/// remnants so partial unlocks/re-locks leave the rest intact.
fn remove_lock_range(
    list: &mut alloc::vec::Vec<RangeLock>,
    owner: LockOwner,
    start: u64,
    end: u64,
) {
    let mut next = alloc::vec::Vec::with_capacity(list.len());
    for l in list.drain(..) {
        if l.owner != owner || !lock_ranges_overlap(start, end, l.start, l.end) {
            next.push(l);
            continue;
        }
        if l.start < start {
            next.push(RangeLock {
                end: start - 1,
                ..l
            });
        }
        if l.end > end {
            next.push(RangeLock {
                start: end + 1,
                ..l
            });
        }
    }
    *list = next;
}

fn lock_waiters_wake() {
    crate::tasks::wake_pipe_waiters();
}

fn lock_signal_pending() -> bool {
    match crate::tasks::current_thread() {
        Some(t) => {
            let ready = t.lock().pending | crate::tasks::thread_process(&t).lock().pending;
            ready != 0
        }
        None => false,
    }
}

/// Set/release a byte-range lock. Blocking waits park until granted,
/// a signal arrives (EINTR), mirroring Linux F_SETLKW* semantics.
fn set_range_lock(
    inode_key: usize,
    owner: LockOwner,
    pid_report: i32,
    l_type: i16,
    start: u64,
    end: u64,
    blocking: bool,
) -> u64 {
    if l_type == F_UNLCK {
        let mut removed = false;
        {
            let mut map = RANGE_LOCKS.lock();
            if let Some(list) = map.get_mut(&inode_key) {
                let before = list.len();
                remove_lock_range(list, owner, start, end);
                removed = list.len() != before;
                if list.is_empty() {
                    map.remove(&inode_key);
                }
            }
        }
        if removed {
            lock_waiters_wake();
        }
        return 0;
    }
    let exclusive = l_type == F_WRLCK;
    loop {
        let conflict = {
            let mut map = RANGE_LOCKS.lock();
            let list = map.entry(inode_key).or_default();
            let conflict = list.iter().any(|l| {
                l.owner != owner
                    && lock_ranges_overlap(start, end, l.start, l.end)
                    && (exclusive || l.exclusive)
            });
            if !conflict {
                remove_lock_range(list, owner, start, end);
                list.push(RangeLock {
                    owner,
                    pid: pid_report,
                    exclusive,
                    start,
                    end,
                });
            }
            conflict
        };
        if !conflict {
            lock_waiters_wake();
            return 0;
        }
        if !blocking {
            return EAGAIN;
        }
        if lock_signal_pending() {
            return EINTR;
        }
        crate::tasks::block_current_thread(crate::tasks::PendingBlock::PipeWait);
    }
}

/// First lock conflicting with `owner`'s prospective range lock (for
/// F_GETLK reporting), returned as (type, start, len, pid).
fn get_range_lock_conflict(
    inode_key: usize,
    owner: LockOwner,
    exclusive: bool,
    start: u64,
    end: u64,
) -> Option<(i16, i64, i64, i32)> {
    let map = RANGE_LOCKS.lock();
    let list = map.get(&inode_key)?;
    for l in list {
        if l.owner == owner {
            continue;
        }
        if !lock_ranges_overlap(start, end, l.start, l.end) {
            continue;
        }
        if exclusive || l.exclusive {
            let len = if l.end == u64::MAX {
                0
            } else {
                (l.end - l.start + 1) as i64
            };
            return Some((
                if l.exclusive { F_WRLCK } else { F_RDLCK },
                l.start as i64,
                len,
                l.pid,
            ));
        }
    }
    None
}

/// BSD flock(2) core on `inode_key` for open-file `file_id`.
fn do_flock_lock(inode_key: usize, file_id: usize, exclusive: bool, nonblock: bool) -> u64 {
    loop {
        let conflict = {
            let mut map = FLOCK_TABLE.lock();
            let list = map.entry(inode_key).or_default();
            let conflict = list
                .iter()
                .any(|e| e.file_id != file_id && (exclusive || e.exclusive));
            if !conflict {
                list.retain(|e| e.file_id != file_id);
                list.push(FlockEntry {
                    file_id,
                    exclusive,
                });
            }
            conflict
        };
        if !conflict {
            lock_waiters_wake();
            return 0;
        }
        if nonblock {
            return EAGAIN;
        }
        if lock_signal_pending() {
            return EINTR;
        }
        crate::tasks::block_current_thread(crate::tasks::PendingBlock::PipeWait);
    }
}

fn flock_unlock(inode_key: usize, file_id: usize) {
    let mut removed = false;
    {
        let mut map = FLOCK_TABLE.lock();
        if let Some(list) = map.get_mut(&inode_key) {
            let before = list.len();
            list.retain(|e| e.file_id != file_id);
            removed = list.len() != before;
            if list.is_empty() {
                map.remove(&inode_key);
            }
        }
    }
    if removed {
        lock_waiters_wake();
    }
}

/// Release all POSIX range locks of `pid` on `inode_key` (any-close rule).
pub(super) fn release_posix_on_close(pid: u64, inode_key: usize) {
    let mut removed = false;
    {
        let mut map = RANGE_LOCKS.lock();
        if let Some(list) = map.get_mut(&inode_key) {
            let before = list.len();
            list.retain(|l| l.owner != LockOwner::Pid(pid));
            removed = list.len() != before;
            if list.is_empty() {
                map.remove(&inode_key);
            }
        }
    }
    if removed {
        lock_waiters_wake();
    }
}

/// Release all POSIX range locks of `pid` everywhere (process exit).
pub(crate) fn release_all_posix_locks(pid: u64) {
    let mut removed = false;
    {
        let mut map = RANGE_LOCKS.lock();
        map.retain(|_, list| {
            let before = list.len();
            list.retain(|l| l.owner != LockOwner::Pid(pid));
            if list.len() != before {
                removed = true;
            }
            !list.is_empty()
        });
    }
    if removed {
        lock_waiters_wake();
    }
}

/// Release OFD range locks and flock entries for `file_id` on
/// `inode_key` (last close of the open file description).
fn release_ofd_flock(file_id: usize, inode_key: usize) {
    let mut removed = false;
    {
        let mut map = RANGE_LOCKS.lock();
        if let Some(list) = map.get_mut(&inode_key) {
            let before = list.len();
            list.retain(|l| l.owner != LockOwner::Ofd(file_id));
            removed |= list.len() != before;
            if list.is_empty() {
                map.remove(&inode_key);
            }
        }
    }
    {
        let mut map = FLOCK_TABLE.lock();
        if let Some(list) = map.get_mut(&inode_key) {
            let before = list.len();
            list.retain(|e| e.file_id != file_id);
            removed |= list.len() != before;
            if list.is_empty() {
                map.remove(&inode_key);
            }
        }
    }
    if removed {
        lock_waiters_wake();
    }
}

/// Extract a comparable key from a vnode for use as a file-lock key.
///
/// Only `VNode::FsNode` (real files) supports locking; everything else
/// returns `None`.
fn vnode_lock_key(vnode: &crate::fs::vfs::VNode) -> Option<usize> {
    match vnode {
        crate::fs::vfs::VNode::FsNode { node, .. } => {
            // Cast through a thin pointer: *const dyn FileNode is fat, so go
            // via *const () to get a plain address.
            Some(alloc::sync::Arc::as_ptr(node) as *const () as usize)
        }
        _ => None,
    }
}

/// Look up the vnode key for an fd, returning `None` if the fd is invalid or
/// not a regular file.
fn vnode_key_of_fd(fd: usize) -> Option<usize> {
    let proc = crate::tasks::current_process()?;
    let open_file = {
        let p = proc.lock();
        if fd >= p.fd_table.len() {
            return None;
        }
        p.fd_table[fd].clone()?
    };
    let of = open_file.lock();
    vnode_lock_key(&of.vnode)
}

/// Userspace `struct flock` subset (x86_64 layout: l_type i16 @0,
/// l_whence i16 @2, pad, l_start i64 @8, l_len i64 @16, l_pid i32 @24).
struct FlockReq {
    l_type: i16,
    l_whence: i16,
    l_start: i64,
    l_len: i64,
}

fn read_flock(ptr: u64) -> Option<FlockReq> {
    if !validate_user_read_range(ptr, 32) {
        return None;
    }
    // SAFETY: range validated above; field offsets are the x86_64
    // `struct flock` layout.
    Some(unsafe {
        FlockReq {
            l_type: core::ptr::read_volatile(ptr as *const i16),
            l_whence: core::ptr::read_volatile((ptr + 2) as *const i16),
            l_start: core::ptr::read_volatile((ptr + 8) as *const i64),
            l_len: core::ptr::read_volatile((ptr + 16) as *const i64),
        }
    })
}

/// Write a full GETLK result (whence = SEEK_SET, as Linux reports).
fn write_flock_result(ptr: u64, l_type: i16, l_start: i64, l_len: i64, l_pid: i32) -> bool {
    if !validate_user_write_range(ptr, 32) {
        return false;
    }
    // SAFETY: range validated above.
    unsafe {
        core::ptr::write_volatile(ptr as *mut i16, l_type);
        core::ptr::write_volatile((ptr + 2) as *mut i16, 0); // SEEK_SET
        core::ptr::write_volatile((ptr + 8) as *mut i64, l_start);
        core::ptr::write_volatile((ptr + 16) as *mut i64, l_len);
        core::ptr::write_volatile((ptr + 24) as *mut i32, l_pid);
    }
    true
}

/// Inode key + file cursor + size for lockable `fd` (FsNode only).
fn fd_lock_info(fd: usize) -> Option<(usize, i64, i64)> {
    let proc = crate::tasks::current_process()?;
    let open_file = {
        let p = proc.lock();
        if fd >= p.fd_table.len() {
            return None;
        }
        p.fd_table[fd].clone()?
    };
    let of = open_file.lock();
    let key = vnode_lock_key(&of.vnode)?;
    let (cursor, size) = match &of.vnode {
        crate::fs::vfs::VNode::FsNode { node, cursor } => (*cursor as i64, node.stat().st_size),
        _ => (0, 0),
    };
    Some((key, cursor, size))
}

/// Open-file-description identity of `fd` (OpenFile Arc address):
/// stable across dup/fork shares, which is exactly OFD ownership.
fn ofd_id_of_fd(fd: usize) -> Option<usize> {
    let proc = crate::tasks::current_process()?;
    let open_file = {
        let p = proc.lock();
        if fd >= p.fd_table.len() {
            return None;
        }
        p.fd_table[fd].clone()?
    };
    Some(alloc::sync::Arc::as_ptr(&open_file) as *const () as usize)
}

/// Inode lock key of an open file (for close-time lock release).
pub(super) fn inode_key_of_openfile(
    v: &alloc::sync::Arc<SpinLock<crate::fs::vfs::OpenFile>>,
) -> Option<usize> {
    let of = v.lock();
    vnode_lock_key(&of.vnode)
}

/// Release OFD/flock locks when `v` was the last reference to its open
/// file description (exit-path helper; close path does it inline).
pub(crate) fn release_ofd_flock_for_openfile(
    v: &alloc::sync::Arc<SpinLock<crate::fs::vfs::OpenFile>>,
    kind: &crate::fs::vfs::VNode,
) {
    if alloc::sync::Arc::strong_count(v) == 1 {
        if let Some(key) = vnode_lock_key(kind) {
            release_ofd_flock(alloc::sync::Arc::as_ptr(v) as *const () as usize, key);
        }
    }
}

/// Resolve a flock request to an inclusive [start, end] byte range.
fn flock_range(req: &FlockReq, cursor: i64, size: i64) -> Result<(u64, u64), u64> {
    let base: i64 = match req.l_whence {
        0 => 0, // SEEK_SET
        1 => cursor,
        2 => size,
        _ => return Err(EINVAL),
    };
    let start = base.checked_add(req.l_start).ok_or(EINVAL)?;
    if start < 0 {
        return Err(EINVAL);
    }
    let start = start as u64;
    if req.l_len == 0 {
        return Ok((start, u64::MAX));
    }
    if req.l_len < 0 {
        return Err(EINVAL);
    }
    match start.checked_add((req.l_len as u64) - 1) {
        Some(end) => Ok((start, end)),
        None => Err(EINVAL),
    }
}

/// The current virtual terminal. Re-exported from the VT layer rather than
/// defined here: there used to be a second, independent copy of this counter,
/// and `VT_ACTIVATE` wrote to that one while the console rendered from the
/// other -- so activating a VT moved a number that nothing read.
pub use crate::graphics::vt::ACTIVE_VT;

pub(super) fn sys_read(fd: usize, buf_ptr: *mut u8, count: usize) -> u64 {
    if !validate_user_write_range(buf_ptr as u64, count) {
        return EFAULT;
    }
    let slice = unsafe { core::slice::from_raw_parts_mut(buf_ptr, count) };

    let proc = match crate::tasks::current_process() {
        Some(p) => p,
        None => return EBADF,
    };
    let vnode_opt = {
        let p = proc.lock();
        p.fd_table.get(fd).cloned().flatten()
    };

    if let Some(vnode_arc) = vnode_opt {
        match crate::fs::vfs::OpenFile::read_file(&vnode_arc, slice) {
            Ok(n) => n as u64,
            Err(e) => e,
        }
    } else if fd == 0 && {
        let p = proc.lock();
        p.fd_table.first().cloned().flatten().is_none()
    } {
        match read_stdin_internal(slice) {
            Ok(n) => n as u64,
            Err(e) => e,
        }
    } else {
        EBADF
    }
}

pub(super) fn sys_write(fd: usize, buf_ptr: *const u8, count: usize) -> u64 {
    if !validate_user_read_range(buf_ptr as u64, count) {
        return EFAULT;
    }

    let slice = unsafe { core::slice::from_raw_parts(buf_ptr, count) };

    let vnode_opt = {
        let proc = match crate::tasks::current_process() {
            Some(p) => p,
            None => return EBADF,
        };
        let p = proc.lock();
        if fd < p.fd_table.len() {
            p.fd_table[fd].clone()
        }
        else {
            None
        }
    };

    if let Some(vnode_arc) = vnode_opt {
        return match crate::fs::vfs::OpenFile::write_file(&vnode_arc, slice) {
            Ok(n) => n as u64,
            Err(e) => {
                if e == EPIPE {
                    return handle_sigpipe();
                }
                e
            }
        };
    } else if fd == 1 || fd == 2 {
        match core::str::from_utf8(slice) {
            Ok(s) => {
                tprint!("{}", s);
                crate::print!("{}", s);
                crate::dprint!("{}", s);
            }
            Err(_) => {
                for &b in slice {
                    crate::print!("{}", b as char);
                    tprint!("{}", b as char);
                    crate::dprint!("{}", b as char);
                }
            }
        }
        if CONSOLE_KD_MODE.load(core::sync::atomic::Ordering::Relaxed) == 0 {
            crate::graphics::terminal::WRITER.lock().draw_cursor();
        }
        return count as u64;
    } else {
        EBADF
    }
}

pub(super) fn sys_open(arg1: u64, flags: u64, mode: u64) -> u64 {
    let path = match read_user_cstring(arg1) {
        Some(path) => path,
        None => return EFAULT,
    };
    open_path(path, flags, mode)
}

/// The directory that will receive a new entry needs write+search on it.
///
/// Returns the errno to return when the caller may not create there
/// (`EACCES`), or `0` when the check passes or there is no current process
/// (kernel context, which is unconstrained).
fn check_create_dir(path: &str, creds: &crate::fs::perm::Creds) -> u64 {
    let clean = path.trim_start_matches('/');
    let parent = match clean.rfind('/') {
        Some(idx) if idx > 0 => &clean[..idx],
        _ => "/",
    };
    let parent_node = match crate::fs::lookup_checked(parent) {
        Ok(crate::fs::vfs::VNode::FsNode { node, .. }) => node,
        Err(crate::fs::LookupError::Denied) => return EACCES,
        Err(_) => return ENOENT,
        _ => return ENOTDIR,
    };
    let perms = crate::fs::perm::perms_of(&*parent_node);
    if crate::fs::perm::check(&perms, creds, crate::fs::perm::Access::Create).is_allow() {
        0
    } else {
        EACCES
    }
}

/// Shared open logic used by `open` and `openat`. `path` is already resolved
/// to an absolute or cwd-relative path string.

/// `O_TMPFILE` open: create an unnamed inode in the directory at `path`
/// and return it as a regular fd (Linux semantics: link count 0, no name
/// visible in the directory). tmpfs directories get a proper unnamed
/// TmpFsNode; other filesystems emulate with create+unlink, which has
/// identical observable semantics (the inode lives until last close).
fn open_tmpfile_fd(
    path: &str,
    flags: u64,
    mode: u64,
    creds: &Option<crate::fs::perm::Creds>,
    cloexec: bool,
) -> u64 {
    let dir_vnode = match crate::fs::lookup_checked(path) {
        Ok(v) => v,
        Err(crate::fs::LookupError::Denied) => return EACCES,
        Err(crate::fs::LookupError::NotFound) => return ENOENT,
    };
    let (dir_node, is_tmpfs) = match &dir_vnode {
        VNode::FsNode { node, .. } if node.is_dir() => (
            node.clone(),
            node.as_any()
                .downcast_ref::<crate::fs::tmpfs::TmpFsNode>()
                .is_some(),
        ),
        _ => return ENOTDIR,
    };
    if let Some(c) = creds {
        if check_create_dir(path, c) != 0 {
            return EACCES;
        }
    }
    if let Some((mnt, _)) = crate::fs::mount::resolve_mount_current(path) {
        if mnt.is_readonly() {
            return crate::arch::x86_64::syscalls::EROFS;
        }
    }
    let umask = crate::tasks::current_thread()
        .map(|t| crate::tasks::thread_process(&t).lock().umask)
        .unwrap_or(0o022);
    let mode_final = crate::fs::perm::apply_umask(mode as u32 & 0o7777, umask);
    let (uid, gid) = creds.as_ref().map(|c| (c.uid, c.gid)).unwrap_or((0, 0));
    let dir_disp = if path.ends_with('/') {
        alloc::string::String::from(path)
    } else {
        alloc::format!("{}/", path)
    };
    let (vnode, disp_path) = if is_tmpfs {
        let node = crate::fs::tmpfs::TmpFsNode::new_file_node();
        let _ = node.chown(uid, gid);
        let _ = node.chmod(mode_final);
        let cid = node.cache_id();
        (
            VNode::FsNode { node, cursor: 0 },
            alloc::format!("{}#{} (deleted)", dir_disp, cid),
        )
    } else {
        static TMPFILE_CTR: core::sync::atomic::AtomicU64 =
            core::sync::atomic::AtomicU64::new(0);
        let n = TMPFILE_CTR.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        let pid = crate::tasks::current_thread()
            .map(|t| crate::tasks::thread_process(&t).lock().pid)
            .unwrap_or(0);
        let name = alloc::format!(".tmpfile-{}-{}", pid, n);
        let full = alloc::format!("{}{}", dir_disp, name);
        let v = match crate::fs::create(&full, false, mode_final) {
            Some(v) => v,
            None => return ENOENT,
        };
        let cid = crate::fs::vfs::vnode_cache_id(&v).unwrap_or(0);
        let _ = dir_node.unlink(&name);
        (v, alloc::format!("{}#{} (deleted)", dir_disp, cid))
    };
    let arc_vnode = Arc::new(SpinLock::new(crate::fs::vfs::OpenFile {
        vnode,
        flags,
        path: disp_path,
    }));
    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return EBADF,
    };
    let proc_tmp = thread.lock().process.clone(); let mut p = proc_tmp.lock();
    for (i, slot) in p.fd_table.iter_mut().enumerate() {
        if slot.is_none() {
            *slot = Some(arc_vnode);
            p.fd_cloexec[i] = cloexec;
            return i as u64;
        }
    }
    p.fd_table.push(Some(arc_vnode));
    p.fd_cloexec.push(cloexec);
    (p.fd_table.len() - 1) as u64
}

pub(super) fn open_path(path: alloc::string::String, flags: u64, _mode: u64) -> u64 {
    const O_CREAT: u64 = 0o100;
    const O_WRONLY: u64 = 0o1;
    const O_RDWR: u64 = 0o2;
    const O_EXCL: u64 = 0o200;
    const O_TRUNC: u64 = 0o1000;
    const O_DIRECTORY: u64 = 0o200000;
    const O_CLOEXEC: u64 = 0o2000000;
    let cloexec = (flags & O_CLOEXEC) != 0;

    let clean = path.trim_start_matches('/');
    if clean.is_empty() && path != "/" {
        return ENOENT;
    }

    // The caller's identity, fetched once: the access check below and, in the
    // create branch, the parent-directory write check, both need it.
    let creds = crate::fs::perm::current_creds();

    // O_TMPFILE (__O_TMPFILE bit 0x400000; O_TMPFILE also sets
    // O_DIRECTORY): create an unnamed inode in the directory instead of
    // opening it. Without this branch the directory itself was handed
    // out as a regular fd, and the first mmap/write on it faulted
    // unresolvably (mfbt TemporaryFile, used by Firefox's
    // SharedStringMap builder, hits exactly this).
    if flags & 0x400000 != 0 {
        return open_tmpfile_fd(&path, flags, _mode, &creds, cloexec);
    }

    let vnode = match crate::fs::lookup_checked(&path) {
        Ok(v) => {
            // /proc/self/fd/N and /proc/<pid>/fd/N are magic links:
            // opening one reopens the *target* file (new description,
            // same inode). Substitute the target vnode so reads/mmaps
            // see the real file — handing out the procfs fd node itself
            // made mmap demand-fill from procfs synthetic content
            // (Firefox reopened its memfd via /proc/self/fd/N and read
            // back garbage instead of the SharedStringMap header).
            enum FdRef {
                SelfFd(usize),
                PidFd(u64, usize),
                Other,
            }
            let fdref = if let VNode::FsNode { node, .. } = &v {
                match node
                    .as_any()
                    .downcast_ref::<crate::fs::procfs::ProcFile>()
                {
                    Some(pf) => match &pf.node {
                        crate::fs::procfs::ProcNode::SelfFd { fd } => FdRef::SelfFd(*fd),
                        crate::fs::procfs::ProcNode::PidFd { pid, fd } => {
                            FdRef::PidFd(*pid, *fd)
                        }
                        _ => FdRef::Other,
                    },
                    None => FdRef::Other,
                }
            } else {
                FdRef::Other
            };
            let v = match fdref {
                FdRef::SelfFd(fd) => {
                    let t = match crate::tasks::current_thread() {
                        Some(t) => t,
                        None => return ENOENT,
                    };
                    let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
                    match p.fd_table.get(fd).and_then(|s| s.as_ref()) {
                        Some(f) => f.lock().clone_vnode(),
                        None => return ENOENT,
                    }
                }
                FdRef::PidFd(pid, fd) => {
                    let proc = match crate::fs::procfs::proc_by_pid(pid) {
                        Some(pr) => pr,
                        None => return ENOENT,
                    };
                    let p = proc.lock();
                    match p.fd_table.get(fd).and_then(|s| s.as_ref()) {
                        Some(f) => f.lock().clone_vnode(),
                        None => return ENOENT,
                    }
                }
                FdRef::Other => v,
            };
            if (flags & O_CREAT) != 0 && (flags & O_EXCL) != 0 {
                return EEXIST;
            }
            if (flags & O_DIRECTORY) != 0 {
                if let VNode::FsNode { node, .. } = &v {
                    if !node.is_dir() {
                        return ENOTDIR;
                    }
                }
            }
            // Linux: opening a directory for writing is EISDIR,
            // regardless of permissions (O_RDONLY and O_PATH exempt;
            // access-mode bits are flags & 0x3).
            if (flags & 0x3) != 0 {
                if let VNode::FsNode { node, .. } = &v {
                    if node.is_dir() {
                        return EISDIR;
                    }
                }
            }
            // The access check, at open time as on Linux. The intent comes from
            // the flags — this is the only place that knows whether the caller
            // asked to read or to write — and O_TRUNC counts as a write even
            // when the file is also opened read-only, because it changes the
            // file's contents.
            if let VNode::FsNode { node, .. } = &v {
                let intent = if (flags & (O_WRONLY | O_RDWR | O_TRUNC)) != 0 {
                    crate::fs::perm::Access::Write
                } else {
                    crate::fs::perm::Access::Read
                };
                if let Some(creds) = creds.as_ref() {
                    let decision =
                        crate::fs::perm::check(&crate::fs::perm::perms_of(&**node), creds, intent);
                    if !decision.is_allow() {
                        return decision.errno();
                    }
                }
                // Mount-readonly check: writes through a readonly mount are refused.
                if intent == crate::fs::perm::Access::Write {
                    if let Some((mnt, _)) = crate::fs::mount::resolve_mount_current(&path) {
                        if mnt.is_readonly() {
                            return crate::arch::x86_64::syscalls::EROFS;
                        }
                    }
                }
            }
            if cfg!(feature = "dsp_verbose") { crate::dprintln!("sys_open: '{}' -> OK", path); }
            // ponytail: O_TRUNC on an existing regular file empties it.
            // O_TRUNC on device nodes (/dev/null etc.) is a Linux no-op —
            // VNode::truncate errors ENOSYS there, which must not fail open.
            if (flags & O_TRUNC) != 0 {
                if let VNode::FsNode { node, .. } = &v {
                    if node.is_dir() {
                        return EISDIR;
                    }
                    if v.truncate(0).is_err() {
                        return EIO;
                    }
                }
            }
            v
        }
        // A directory on the path that this caller may not search is EACCES,
        // as on Linux — not ENOENT, which would say the file does not exist.
        // The distinction is reported, never swallowed: a caller that cannot
        // tell "you may not look" from "it is not there" acts on the wrong
        // one.
        Err(crate::fs::LookupError::Denied) => return EACCES,
        Err(crate::fs::LookupError::NotFound) => {
            if (flags & O_DIRECTORY) != 0 {
                return ENOENT;
            }
            if cfg!(feature = "dsp_verbose") { crate::dprintln!("sys_open: '{}' not found, flags={:#x}", path, flags); }
            if (flags & O_CREAT) != 0 {
                // Mount-readonly check: creating through a readonly mount is refused.
                if let Some((mnt, _)) = crate::fs::mount::resolve_mount_current(&path) {
                    if mnt.is_readonly() {
                        return crate::arch::x86_64::syscalls::EROFS;
                    }
                }
                // The directory receiving the new entry needs w+x on it.
                if let Some(creds) = creds.as_ref() {
                    if check_create_dir(&path, creds) != 0 {
                        return EACCES;
                    }
                }
                match crate::fs::create(&path, false, _mode as u32 & 0o7777) {
                    Some(v) => v,
                    None => return ENOENT,
                }
            } else {
                return ENOENT;
            }
        }
    };
    // Opening a locked pty slave fails EIO on Linux (the pair is still
    // in its pre-unlockpt state). O_PATH is exempt.
    if (flags & 0x200000) == 0 {
        if let crate::fs::vfs::VNode::PtySlave(pty) = &vnode {
            if pty.lock().locked {
                return EIO;
            }
        }
    }
    crate::fs::mount::record_open(&path);
    let arc_vnode = Arc::new(SpinLock::new(crate::fs::vfs::OpenFile {
        vnode,
        flags,
        path: path.clone(),
    }));
    if cfg!(feature = "dsp_verbose") { crate::dprintln!("sys_open: path stored in OpenFile = '{}'", path); }
    // ponytail: pty open-description refcount — dup()/fork() share the
    // OpenFile (no hook needed there); last-close releases in sys_close,
    // sys_close_range and the tasks.rs exit teardown below.
    match &arc_vnode.lock().vnode {
        VNode::PtyMaster(pty) => crate::fs::pty::pty_acquire(pty, true),
        VNode::PtySlave(pty) => crate::fs::pty::pty_acquire(pty, false),
        _ => {}
    }
    // ALSA PCM: one opener at a time (snd_pcm_open). Blocking open waits
    // for the substream to free up; O_NONBLOCK fails EBUSY. Released on
    // last close (sys_close / exit teardown / dup3-replace below).
    {
        let snd_sub = match &arc_vnode.lock().vnode {
            VNode::SndPcmDevice { sub } => Some(sub.clone()),
            _ => None,
        };
        if let Some(sub) = snd_sub {
            if let Err(e) = sub.open(flags as u32) {
                return (-(e.0 as i64)) as u64;
            }
        }
    }
    // ponytail: Linux-like per-open evdev stream; keyed by OpenFile Arc ptr
    // so dup()/fork() share it like a shared file offset. Minor was resolved
    // at lookup and rides in the VNode — no re-parse, no TOCTOU.
    let input_minor = match &arc_vnode.lock().vnode {
        crate::fs::vfs::VNode::InputEventDevice { minor }
        | crate::fs::vfs::VNode::InputMiceDevice { minor } => Some(*minor),
        _ => None,
    };
    if let Some(dev) = input_minor {
        crate::drivers::keyboard::input_register(Arc::as_ptr(&arc_vnode) as usize, dev);
    }

    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return EBADF,
    };
    let proc_tmp = thread.lock().process.clone(); let mut p = proc_tmp.lock();

    let pid_dbg = p.pid;
    for (i, slot) in p.fd_table.iter_mut().enumerate() {
        if slot.is_none() {
            if path.contains("iou_test") {
            }
            *slot = Some(arc_vnode);
            // A reused slot can carry a stale O_CLOEXEC from an earlier fd;
            // write the caller's flag, don't inherit the old one.
            p.fd_cloexec[i] = cloexec;
            let pid = p.pid;
            drop(p);
            if cfg!(feature = "dsp_verbose") { crate::dprintln!("sys_open: pid={} '{}' -> fd={}", pid, path, i); }
            return i as u64;
        }
    }
    p.fd_table.push(Some(arc_vnode));
    p.fd_cloexec.push(cloexec);
    let fd = (p.fd_table.len() - 1) as u64;
    drop(p);
    if cfg!(feature = "dsp_verbose") { crate::dprintln!("sys_open: '{}' -> fd={}", path, fd); }
    fd
}

pub(super) fn resolve_dirfd_path(dirfd: i32, path: &str) -> Option<alloc::string::String> {
    const AT_FDCWD: i32 = -100;
    if path.starts_with('/') {
        return Some(crate::fs::canonicalize_path("/", path));
    }
    if dirfd == AT_FDCWD {
        let thread = crate::tasks::current_thread()?;
        let cwd = crate::tasks::thread_process(&thread).lock().cwd.clone();
        return Some(crate::fs::canonicalize_path(&cwd, path));
    }
    if dirfd < 0 {
        return None;
    }
    let thread = crate::tasks::current_thread()?;
    let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
    let slot = p.fd_table.get(dirfd as usize)?.as_ref()?;
    let file = slot.lock();
    let base = file.path.clone();
    let fd_node: Option<alloc::sync::Arc<dyn crate::fs::vfs::FileNode>> = match &file.vnode {
        crate::fs::vfs::VNode::FsNode { node, .. } => Some(node.clone()),
        _ => None,
    };
    drop(file);
    drop(p);
    if base.is_empty() || !base.starts_with('/') {
        return None;
    }
    let candidate = crate::fs::canonicalize_path(&base, path);
    // Fast path: remembered string still resolves to the fd's inode.
    let same_inode = |p: &str| -> bool {
        match (&fd_node, crate::fs::lookup(p)) {
            (Some(want), Some(crate::fs::vfs::VNode::FsNode { node, .. })) => {
                alloc::sync::Arc::ptr_eq(want, &node)
            }
            (None, _) => false,
            _ => false,
        }
    };
    if same_inode(&base) {
        return Some(candidate);
    }
    // Stale pre-pivot path string: the fd's inode now lives at a
    // shallower path after pivot_root rewrote the mount table (fd
    // opened on "/tmp/newroot" pre-pivot is "/" post-pivot). Find the
    // suffix of the remembered base whose lookup returns the fd's
    // actual node, and rebase onto it. (Identity check, not mere
    // existence: a suffix may resolve to a different directory that
    // happens to exist in the new namespace.)
    let comps: Vec<&str> = base.split('/').filter(|c| !c.is_empty()).collect();
    for skip in 1..=comps.len() {
        let suffix_base = alloc::format!("/{}", comps[skip..].join("/"));
        if same_inode(&suffix_base) {
            let r = crate::fs::canonicalize_path(&suffix_base, path);
            return Some(r);
        }
    }
    Some(candidate)
}

/// `openat(dirfd, path, flags, mode)`.
pub(super) fn sys_openat(dirfd: i32, path_ptr: u64, flags: u64, mode: u64) -> u64 {
    let path = match read_user_cstring(path_ptr) {
        Some(p) => p,
        None => return EFAULT,
    };
    if path.is_empty() {
        return ENOENT;
    }
    let full_path = match resolve_dirfd_path(dirfd, &path) {
        Some(p) => p,
        None => return EBADF,
    };
    open_path(full_path.clone(), flags, mode)
}

/// `openat2(2)` (x86-64 437): openat with `struct open_how` + RESOLVE_*
/// confinement. bubblewrap's dirfd-relative helpers (mkdir parents,
/// bind sources) use RESOLVE_BENEATH|RESOLVE_NO_SYMLINKS; undispatched
/// it returned ENOSYS and bwrap died at its first helper call.
pub(super) fn sys_openat2(dirfd: i32, path_ptr: u64, how_ptr: u64, size: usize) -> u64 {
    const RESOLVE_NO_SYMLINKS: u64 = 0x04;
    const RESOLVE_BENEATH: u64 = 0x08;
    const RESOLVE_IN_ROOT: u64 = 0x10;
    const RESOLVE_KNOWN: u64 = 0x3f;
    if size < 24 {
        return EINVAL;
    }
    if !crate::memory::space::validate_user_read_range(how_ptr, 24) {
        return EFAULT;
    }
    let flags = unsafe { core::ptr::read_unaligned(how_ptr as *const u64) };
    let mode = unsafe { core::ptr::read_unaligned(how_ptr.wrapping_add(8) as *const u64) };
    let resolve = unsafe { core::ptr::read_unaligned(how_ptr.wrapping_add(16) as *const u64) };
    if resolve & !RESOLVE_KNOWN != 0 {
        return EINVAL;
    }
    let path = match read_user_cstring(path_ptr) {
        Some(p) => p,
        None => return EFAULT,
    };
    if path.is_empty() {
        return ENOENT;
    }
    // Confinement base: the dirfd directory (or cwd for AT_FDCWD).
    let base: alloc::string::String = if dirfd == -100 {
        crate::fs::canonicalize_user(".")
    } else {
        match resolve_dirfd_path(dirfd, ".") {
            Some(p) => p,
            None => return EBADF,
        }
    };
    let is_under = |p: &str| -> bool {
        base == "/" || p == base || p.starts_with(&alloc::format!("{}/", base.trim_end_matches('/')))
    };
    let abs_path: alloc::string::String = if resolve & RESOLVE_IN_ROOT != 0 {
        // Treat dirfd as root: strip leading '/', clamp ".." at base.
        let rel = path.trim_start_matches('/');
        let mut parts: Vec<&str> = base.split('/').filter(|c| !c.is_empty()).collect();
        for comp in rel.split('/').filter(|c| !c.is_empty() && *c != ".") {
            if comp == ".." {
                parts.pop();
            } else {
                parts.push(comp);
            }
        }
        let mut s = alloc::string::String::from("/");
        s.push_str(&parts.join("/"));
        s
    } else if resolve & RESOLVE_BENEATH != 0 {
        if path.starts_with('/') {
            return EXDEV;
        }
        let joined = crate::fs::canonicalize_path(&base, &path);
        if !is_under(&joined) {
            return EXDEV;
        }
        joined
    } else {
        match resolve_dirfd_path(dirfd, &path) {
            Some(p) => p,
            None => return EBADF,
        }
    };
    if resolve & RESOLVE_NO_SYMLINKS != 0 && openat2_has_symlink(&abs_path) {
        return ELOOP;
    }
    let r = open_path(abs_path.clone(), flags, mode);
    r
}

/// True if any component of `abs` (final included) is a symlink node.
/// Walks parent-by-parent so intermediate links are seen as links,
/// not as their targets.
fn openat2_has_symlink(abs: &str) -> bool {
    let parts: Vec<&str> = abs.split('/').filter(|c| !c.is_empty()).collect();
    for i in 0..parts.len() {
        let parent_path = if i == 0 {
            alloc::string::String::from("/")
        } else {
            alloc::format!("/{}", parts[..i].join("/"))
        };
        let parent_node = match crate::fs::lookup(&parent_path) {
            Some(crate::fs::vfs::VNode::FsNode { node, .. }) => node,
            _ => return false,
        };
        match parent_node.lookup(parts[i]) {
            Ok(child) => {
                if child.stat().st_mode & 0o170000 == 0o120000 {
                    return true;
                }
            }
            Err(_) => return false,
        }
    }
    false
}

pub(super) fn sys_close(fd: usize) -> u64 {
    let proc = match crate::tasks::current_process() {
        Some(p) => p,
        None => return EBADF,
    };
    // Lock order (AGENTS.md §1): process.lock() is innermost — never
    // hold it while locking epoll instances (epoll paths lock those
    // outside process.lock; holding it here while iterating every fd
    // also trips the spin watchdog under load). Collect the epoll
    // instance Arcs under the lock (brief per-entry OpenFile locks),
    // drop it, then remove the interest from each instance.
    let (vnode_arc, epolls, closer_pid) = {
        let mut p = proc.lock();
        let pid = p.pid;
        if fd < p.fd_table.len() {
            let taken = p.fd_table[fd].take();
            let epolls: Vec<Arc<SpinLock<crate::fs::vfs::EpollInstance>>> =
                if taken.is_some() {
                    p.fd_table
                        .iter()
                        .flatten()
                        .filter_map(|entry| match &entry.lock().vnode {
                            crate::fs::vfs::VNode::Epoll(ep) => Some(ep.clone()),
                            _ => None,
                        })
                        .collect()
                } else {
                    Vec::new()
                };
            (taken, epolls, pid)
        } else {
            (None, Vec::new(), pid)
        }
    };
    for ep in &epolls {
        ep.lock().interest.remove(&(fd as i32));
    }

    if let Some(v) = vnode_arc {
        // POSIX lock rule: closing any fd drops this process's POSIX
        // locks on that inode (OFD/flock release happens in
        // release_open_file at last close).
        if let Some(key) = inode_key_of_openfile(&v) {
            release_posix_on_close(closer_pid, key);
        }
        release_open_file(v);
        return 0;
    }
    EBADF
}

/// Release the resources held by a closed `OpenFile`.
///
/// Shared by `close(2)`, `close_range(2)` and the exec-time `O_CLOEXEC`
/// teardown, so all three run the same pty/pipe/input/dsp side effects.
///
/// MUST be called with **no process lock held**: `input_unregister`,
/// `dsp_flush` and `mount::record_close` take other subsystem locks, and
/// `process.lock()` is innermost (AGENTS.md §1). Exec collects the Arcs under
/// the lock and calls this after dropping it.
pub(crate) fn release_open_file(v: Arc<SpinLock<crate::fs::vfs::OpenFile>>) {
    let vnode_kind = { v.lock().vnode.clone() };
    if matches!(vnode_kind, VNode::Pipe { .. }) {
        wake_pipe_waiters();
    }
    // Last close of an io_uring ring fd: unregister + cancel queued
    // work (same last-close guard as the pty arm below; fork/dup
    // shares keep strong_count > 1).
    if Arc::strong_count(&v) == 1 {
        if let VNode::IoUring { slot } = vnode_kind {
            crate::arch::x86_64::syscalls::io_uring::release_ring(slot);
        }
    }
    // ponytail: last close of a pty side (dup/fork shares keep count>1):
    // clear the side so the peer's blocking read sees EOF, not sleep.
    if Arc::strong_count(&v) == 1 {
        match &vnode_kind {
            VNode::PtyMaster(pty) => crate::fs::pty::pty_release(pty, true),
            VNode::PtySlave(pty) => crate::fs::pty::pty_release(pty, false),
            VNode::SeccompListener(l) => l.close(),
            VNode::SndPcmDevice { sub } => sub.release(),
            _ => {}
        }
        // OFD range locks + BSD flock locks die with the last reference
        // to this open file description (fork/dup shares keep count>1).
        if let Some(key) = vnode_lock_key(&vnode_kind) {
            release_ofd_flock(alloc::sync::Arc::as_ptr(&v) as *const () as usize, key);
        }
    }
    if matches!(vnode_kind, VNode::DspAudioDevice) {
        crate::drivers::audio::vfs_node::dsp_flush();
    }
    // ponytail: last close only — fork()/dup() share the OpenFile, and a
    // spawn child's pre-exec cleanup must not unregister the parent's
    // evdev stream (Super+T deafness: drops + readers=0). Same guard as
    // pty above.
    if Arc::strong_count(&v) == 1
        && matches!(vnode_kind, crate::fs::vfs::VNode::InputEventDevice { .. } | crate::fs::vfs::VNode::InputMiceDevice { .. })
    {
        crate::drivers::keyboard::input_unregister(Arc::as_ptr(&v) as usize);
    }
    // mount open-count accounting for umount2 EBUSY
    {
        let of = v.lock();
        crate::fs::mount::record_close(&of.path);
    }
}

/// Close a file descriptor this kernel opened on the client's behalf.
///
/// Narrow wrapper so drivers do not need `sys_close` itself: the fd-release
/// side effects above (pipe wakeups, pty EOF, input-stream unregistration) are
/// process-wide, so a driver that opened an fd internally and then failed the
/// ioctl must close it through the same path the client would have used.
pub fn close_opened_fd(fd: i32) {
    if fd >= 0 {
        let _ = sys_close(fd as usize);
    }
}


pub(super) fn sys_lseek(fd: usize, offset: isize, whence: usize) -> u64 {
    if fd > 2 {
        let vnode_opt = {
            let proc = match crate::tasks::current_process() {
                Some(p) => p,
                None => return EBADF,
            };
            let p = proc.lock();
            p.fd_table.get(fd).cloned().flatten()
        };

        if let Some(vnode_arc) = vnode_opt {
            let mut open_file = vnode_arc.lock();
            let ret = open_file.vnode.lseek(offset, whence) as u64;
            return ret;
        }
    }
    EBADF
}


/// evdev ioctls for /dev/input/eventN — the subset libevdev/libinput probe
/// at device init. Bitmaps come from this node's INPUT_CAPS (caps-driven,
// never dev== branches), so hotplug nodes describe what they actually emit.
pub(super) fn sys_pipe(pipefd: *mut i32, nonblock: bool, cloexec: bool) -> u64 {
    if !validate_user_write_range(pipefd as u64, 2 * core::mem::size_of::<i32>()) {
        return EFAULT;
    }

    let shared = Arc::new(SpinLock::new(PipeBuffer::new()));

    let read_arc = Arc::new(SpinLock::new(crate::fs::vfs::OpenFile {
        vnode: VNode::Pipe {
            shared: shared.clone(),
            end: PipeEnd::Read,
            nonblock,
            token: shared.lock().read_token.clone(),
        },
        flags: 0,
        path: alloc::string::String::from("pipe:[read]"),
    }));
    let write_arc = Arc::new(SpinLock::new(crate::fs::vfs::OpenFile {
        vnode: VNode::Pipe {
            shared: shared.clone(),
            end: PipeEnd::Write,
            nonblock,
            token: shared.lock().write_token.clone(),
        },
        flags: 0,
        path: alloc::string::String::from("pipe:[write]"),
    }));

    let t = crate::tasks::current_thread().expect("sys_pipe2: no current thread");
    let (fd0, fd1) = {
        let proc_tmp = t.lock().process.clone(); let mut p = proc_tmp.lock();

        let mut fd0 = None;
        let mut fd1 = None;
        for i in 0..p.fd_table.len() {
            if p.fd_table[i].is_none() {
                if fd0.is_none() {
                    fd0 = Some(i);
                    p.fd_table[i] = Some(read_arc.clone());
                    p.fd_cloexec[i] = cloexec;
                } else {
                    fd1 = Some(i);
                    p.fd_table[i] = Some(write_arc.clone());
                    p.fd_cloexec[i] = cloexec;
                    break;
                }
            }
        }

        if fd0.is_none() {
            p.fd_table.push(Some(read_arc.clone()));
            p.fd_cloexec.push(cloexec);
            fd0 = Some(p.fd_table.len() - 1);
        }
        if fd1.is_none() {
            p.fd_table.push(Some(write_arc));
            p.fd_cloexec.push(cloexec);
            fd1 = Some(p.fd_table.len() - 1);
        }
        (fd0, fd1)
    };
    crate::tasks::set_current_thread(Some(t));

    unsafe {
        *pipefd = fd0.unwrap() as i32;
        *pipefd.add(1) = fd1.unwrap() as i32;
    }

    0
}

pub(super) fn sys_dup(oldfd: usize) -> u64 {
    let t = crate::tasks::current_thread().expect("sys_dup: no current thread");
    let result = {
        let proc_tmp = t.lock().process.clone(); let mut p = proc_tmp.lock();

        if oldfd >= p.fd_table.len() || p.fd_table[oldfd].is_none() {
            EBADF
        } else {
            let vnode = p.fd_table[oldfd].clone();
            let mut result = None;
            for (i, slot) in p.fd_table.iter_mut().enumerate() {
                if slot.is_none() {
                    *slot = vnode.clone();
                    result = Some(i as u64);
                    break;
                }
            }
            if let Some(r) = result {
                r
            } else {
                p.fd_table.push(vnode);
                p.fd_cloexec.push(false);
                (p.fd_table.len() - 1) as u64
            }
        }
    };
    crate::tasks::set_current_thread(Some(t));
    result
}

pub(super) fn sys_fcntl(fd: usize, cmd: u64, arg: u64) -> u64 {
    const O_NONBLOCK: u64 = 0x800;
    // TEMP-DIAG: which fcntl cmds hit sockets.
    if cfg!(feature = "dsp_verbose") { crate::dprintln!("[fcntl-tmp] pid={} fd={} cmd={} arg={:#x}", crate::tasks::current_thread().map(|t| crate::tasks::thread_process(&t).lock().pid).unwrap_or(0), fd, cmd, arg); }

    match cmd {
        0 | 1030 => {
            let min_fd = arg as usize;
            let t = crate::tasks::current_thread().expect("sys_fcntl: no current thread");
            let result = {
                let proc_tmp = t.lock().process.clone(); let mut p = proc_tmp.lock();
                if fd >= p.fd_table.len() || p.fd_table[fd].is_none() {
                    EBADF
                } else {
                    let vnode = p.fd_table[fd].clone();
                    let mut i = min_fd.max(3);
                    while i < p.fd_table.len() {
                        if p.fd_table[i].is_none() {
                            p.fd_table[i] = vnode.clone();
                            break;
                        }
                        i += 1;
                    }
                    if i >= p.fd_table.len() {
                        p.fd_table.push(vnode);
                        p.fd_cloexec.push(false);
                        (p.fd_table.len() - 1) as u64
                    } else {
                        i as u64
                    }
                }
            };
            crate::tasks::set_current_thread(Some(t));
            result
        }
        1 => {
            // F_GETFD: return file descriptor flags (FD_CLOEXEC == 1).
            let t = crate::tasks::current_thread().expect("sys_fcntl: no current thread");
            let result = {
                let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
                if fd >= p.fd_table.len() || p.fd_table[fd].is_none() {
                    EBADF
                } else {
                    if p.fd_cloexec.get(fd).copied().unwrap_or(false) {
                        1 // FD_CLOEXEC
                    } else {
                        0
                    }
                }
            };
            crate::tasks::set_current_thread(Some(t));
            result
        }
        2 => {
            // F_SETFD: set file descriptor flags (FD_CLOEXEC == 1).
            let t = crate::tasks::current_thread().expect("sys_fcntl: no current thread");
            let result = {
                let proc_tmp = t.lock().process.clone(); let mut p = proc_tmp.lock();
                if fd >= p.fd_table.len() || p.fd_table[fd].is_none() {
                    EBADF
                } else {
                    if fd < p.fd_cloexec.len() {
                        p.fd_cloexec[fd] = (arg & 1) != 0;
                    }
                    0
                }
            };
            crate::tasks::set_current_thread(Some(t));
            result
        }
        // F_GETLK (5) / F_OFD_GETLK (36): report the conflicting lock, if any.
        5 => fcntl_getlk(fd, arg, false),
        36 => fcntl_getlk(fd, arg, true),
        // F_SETLK (6) / F_OFD_SETLK (37): non-blocking.
        6 => fcntl_setlk(fd, arg, false, false),
        37 => fcntl_setlk(fd, arg, false, true),
        // F_SETLKW (7) / F_OFD_SETLKW (38): blocking.
        7 => fcntl_setlk(fd, arg, true, false),
        38 => fcntl_setlk(fd, arg, true, true),
        3 => {
            let thread = crate::tasks::current_thread().expect("sys_fcntl: no current thread");
            let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
            // Only treat fd 0 as the raw console stdin when slot 0 is empty;
            // a real fd 0 (dropped-down stdin, or dropbear's signal pipe
            // allocated there) is an ordinary fd and must report its flags.
            let fd0_slot_empty = fd == 0 && p.fd_table.first().cloned().flatten().is_none();
            if fd0_slot_empty {
                let mut flags = 0o2; // O_RDWR
                if p.stdin_nonblock {
                    flags |= O_NONBLOCK;
                }
                return flags;
            }
            if fd < p.fd_table.len() {
                if let Some(v) = &p.fd_table[fd] {
                    let of = v.lock();
                    return of.flags;
                }
            }
            EBADF
        }
        4 => {
            let nonblock = (arg & O_NONBLOCK) != 0;
            let t = crate::tasks::current_thread().expect("sys_fcntl: no current thread");
            let result = {
                let proc_tmp = t.lock().process.clone(); let mut p = proc_tmp.lock();
                let fd0_slot_empty = fd == 0 && p.fd_table.first().cloned().flatten().is_none();
                if fd0_slot_empty {
                    p.stdin_nonblock = nonblock;
                    0
                } else if fd < p.fd_table.len() {
                    if let Some(v) = &p.fd_table[fd] {
                        let mut of = v.lock();
                        of.flags = arg;
                        if let VNode::Pipe { nonblock: nb, .. } = &mut of.vnode {
                            *nb = nonblock;
                        }
                        // ponytail: O_NONBLOCK must reach sockets too (wayland
                        // listeners/clients set it; without this accept() blocks
                        // forever instead of EAGAIN).
                        if let VNode::UnixSocket(sock) = &of.vnode {
                            sock.lock().nonblock = nonblock;
                        }
                        if let VNode::InetSocket(inet) = &of.vnode {
                            inet.lock().nonblock = nonblock;
                        }
                        if let VNode::UdpSocket(udp) = &of.vnode {
                            udp.lock().nonblock = nonblock;
                        }
                        0
                    } else {
                        EBADF
                    }
                } else {
                    EBADF
                }
            };
            crate::tasks::set_current_thread(Some(t));
            result
        }
        // F_SETOWN (8) / F_GETOWN (9): record/report the SIGIO recipient.
        //
        // SIGIO is not delivered by this kernel (see FIOASYNC in
        // fsio/tty.rs), so the owner is accepted and reported as 0. The call
        // must succeed: nginx calls F_SETOWN on the master<->worker channel
        // right after FIOASYNC and aborts worker spawn if either fails.
        8 => {
            let t = crate::tasks::current_thread().expect("sys_fcntl: no current thread");
            let result = {
                let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
                if fd < p.fd_table.len() && p.fd_table[fd].is_some() {
                    0
                } else {
                    EBADF
                }
            };
            crate::tasks::set_current_thread(Some(t));
            result
        }
        9 => 0,
        1033 => {
            // F_ADD_SEALS: seals on memfd / tmpfs file (stored on the
            // tmpfs node; enforced in truncate/write_at). Gecko's IPC
            // shared-memory safety check requires F_SEAL_SHRINK here.
            if arg & !0x1fu64 != 0 {
                return EINVAL;
            }
            let thread = match crate::tasks::current_thread() {
                Some(t) => t,
                None => return ESRCH,
            };
            let file = {
                let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
                if fd < p.fd_table.len() {
                    p.fd_table[fd].clone()
                } else {
                    None
                }
            };
            match file {
                None => EBADF,
                Some(arc) => {
                    let of = arc.lock();
                    match &of.vnode {
                        VNode::FsNode { node, .. } => match node
                            .as_any()
                            .downcast_ref::<crate::fs::tmpfs::TmpFsNode>()
                        {
                            Some(t) => match t.add_seals(arg as u32) {
                                Ok(()) => 0,
                                Err(e) => e,
                            },
                            None => EINVAL,
                        },
                        _ => EINVAL,
                    }
                }
            }
        }
        1034 => {
            // F_GET_SEALS: current seal mask (0 for unsealed tmpfs/memfd).
            let thread = match crate::tasks::current_thread() {
                Some(t) => t,
                None => return ESRCH,
            };
            let file = {
                let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
                if fd < p.fd_table.len() {
                    p.fd_table[fd].clone()
                } else {
                    None
                }
            };
            match file {
                None => EBADF,
                Some(arc) => {
                    let of = arc.lock();
                    match &of.vnode {
                        VNode::FsNode { node, .. } => match node
                            .as_any()
                            .downcast_ref::<crate::fs::tmpfs::TmpFsNode>()
                        {
                            Some(t) => t.seals() as u64,
                            None => EINVAL,
                        },
                        _ => EINVAL,
                    }
                }
            }
        }
        _ => EINVAL,
    }
}

/// `F_GETLK` (5) / `F_OFD_GETLK` (36): write the conflicting lock into
/// the userspace `struct flock` (F_UNLCK if the range is free).
/// OFD locks report l_pid 0.
fn fcntl_getlk(fd: usize, arg: u64, ofd: bool) -> u64 {
    let req = match read_flock(arg) {
        Some(r) => r,
        None => return EFAULT,
    };
    if req.l_type != F_RDLCK && req.l_type != F_WRLCK && req.l_type != F_UNLCK {
        return EINVAL;
    }
    let (key, cursor, size) = match fd_lock_info(fd) {
        Some(v) => v,
        None => return EBADF,
    };
    let (start, end) = match flock_range(&req, cursor, size) {
        Ok(r) => r,
        Err(e) => return e,
    };
    let owner = if ofd {
        match ofd_id_of_fd(fd) {
            Some(id) => LockOwner::Ofd(id),
            None => return EBADF,
        }
    } else {
        let thread = crate::tasks::current_thread().expect("sys_fcntl: no current thread");
        LockOwner::Pid(crate::tasks::thread_process(&thread).lock().pid)
    };
    match get_range_lock_conflict(key, owner, req.l_type == F_WRLCK, start, end) {
        Some((l_type, l_start, l_len, l_pid)) => {
            write_flock_result(arg, l_type, l_start, l_len, l_pid);
            0
        }
        None => {
            let len = if end == u64::MAX {
                0
            } else {
                (end - start + 1) as i64
            };
            write_flock_result(arg, F_UNLCK, start as i64, len, 0);
            0
        }
    }
}

/// `F_SETLK`/`F_OFD_SETLK` (non-blocking) and `F_SETLKW`/`F_OFD_SETLKW`
/// (blocking): acquire or release an advisory byte-range lock.
fn fcntl_setlk(fd: usize, arg: u64, blocking: bool, ofd: bool) -> u64 {
    let req = match read_flock(arg) {
        Some(r) => r,
        None => return EFAULT,
    };
    if req.l_type != F_RDLCK && req.l_type != F_WRLCK && req.l_type != F_UNLCK {
        return EINVAL;
    }
    let (key, cursor, size) = match fd_lock_info(fd) {
        Some(v) => v,
        None => return EBADF,
    };
    let (start, end) = match flock_range(&req, cursor, size) {
        Ok(r) => r,
        Err(e) => return e,
    };
    let (owner, pid_report) = if ofd {
        match ofd_id_of_fd(fd) {
            Some(id) => (LockOwner::Ofd(id), 0),
            None => return EBADF,
        }
    } else {
        let thread = crate::tasks::current_thread().expect("sys_fcntl: no current thread");
        let pid = crate::tasks::thread_process(&thread).lock().pid;
        (LockOwner::Pid(pid), pid as i32)
    };
    set_range_lock(key, owner, pid_report, req.l_type, start, end, blocking)
}

/// `flock(2)`: whole-file BSD locks keyed by open file description.
pub(super) fn sys_flock(fd: usize, op: i32) -> u64 {
    const LOCK_SH: i32 = 1;
    const LOCK_EX: i32 = 2;
    const LOCK_NB: i32 = 4;
    const LOCK_UN: i32 = 8;
    if op & !(LOCK_SH | LOCK_EX | LOCK_NB | LOCK_UN) != 0 {
        return EINVAL;
    }
    let mode = op & (LOCK_SH | LOCK_EX | LOCK_UN);
    if mode != LOCK_SH && mode != LOCK_EX && mode != LOCK_UN {
        return EINVAL;
    }
    // Valid fd required even for the non-regular no-op path below.
    let file_id = match ofd_id_of_fd(fd) {
        Some(id) => id,
        None => return EBADF,
    };
    let Some(key) = vnode_key_of_fd(fd) else {
        // Non-regular files (pipes/sockets/devices): flock is accepted
        // as a no-op, preserving the previous success behaviour; real
        // locking applies to FsNode-backed files.
        return 0;
    };
    if mode == LOCK_UN {
        flock_unlock(key, file_id);
        return 0;
    }
    do_flock_lock(key, file_id, mode == LOCK_EX, op & LOCK_NB != 0)
}

pub(super) fn sys_getcwd(buf: *mut u8, size: usize) -> u64 {
    if validate_user_write_range(buf as u64, size) {
        let thread = match crate::tasks::current_thread() {
            Some(t) => t,
            None => return ESRCH,
        };
        let (cwd, root) = {
            let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
            (p.cwd.clone(), p.root.clone())
        };
        // getcwd returns the path relative to the process root (chroot-aware).
        // When the root is "/" the result is the absolute path itself
        // (e.g. "/root"); the old code returned "root" here, which made
        // every user program that stats the cwd fail — bash printed
        // "getcwd: cannot access parent directories" at session start.
        let rel = if cwd == root {
            alloc::string::String::from("/")
        } else if root == "/" {
            cwd.clone()
        } else if cwd.starts_with(&root) && cwd.len() > root.len() {
            alloc::string::String::from(&cwd[root.len()..])
        } else {
            cwd.clone()
        };
        let bytes = rel.as_bytes();
        if bytes.len() + 1 <= size {
            unsafe {
                core::ptr::copy_nonoverlapping(bytes.as_ptr(), buf, bytes.len());
                *buf.add(bytes.len()) = 0;
            }
            return (bytes.len() + 1) as u64;
        } else {
            return ERANGE;
        }
    }
    EFAULT
}

/// ponytail: on-disk dirs resolve as FsNode (is_dir), not VNode::Directory
/// (synthetic nodes only) — matching only Directory broke chdir("/").
fn vnode_is_dir(v: &crate::fs::vfs::VNode) -> bool {
    match v {
        crate::fs::vfs::VNode::Directory { .. } => true,
        crate::fs::vfs::VNode::FsNode { node, .. } => node.is_dir(),
        _ => false,
    }
}

pub(super) fn sys_chdir(path_ptr: u64) -> u64 {
    let path = match read_user_cstring(path_ptr) {
        Some(p) => p,
        None => return EFAULT,
    };
    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return ESRCH,
    };
    // Snapshot cwd under the process lock, then release it: the lookup below
    // needs process.lock() itself (it fetches the caller's credentials), and
    // AGENTS.md §1 makes process.lock() the innermost lock.
    let cwd = {
        let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
        p.cwd.clone()
    };
    if let Some(vnode) = crate::fs::lookup_relative_to(&cwd, &path) {
        if vnode_is_dir(&vnode) {
            let proc_tmp = thread.lock().process.clone(); let mut p = proc_tmp.lock();
            p.cwd = crate::fs::canonicalize_path(&cwd, &path);
            return 0;
        } else {
            return ENOTDIR;
        }
    }
    ENOENT
}

/// `fchdir(2)` (x86-64 94): change cwd to the directory named by `fd`.
/// bubblewrap enters its new root via fchdir on an O_DIRECTORY fd; the
/// syscall was undispatched (ENOSYS), so its cwd never moved and the
/// subsequent pivot_root(".", ".") pivoted the wrong directory.
pub(super) fn sys_fchdir(fd: usize) -> u64 {
    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return ESRCH,
    };
    let file_path = {
        let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
        match p.fd_table.get(fd).and_then(|s| s.as_ref().cloned()) {
            Some(of) => {
                let of = of.lock();
                if !vnode_is_dir(&of.vnode) {
                    return ENOTDIR;
                }
                of.path.clone()
            }
            _ => return EBADF,
        }
    };
    // OpenFile.path may be relative (opened relative to an older cwd);
    // canonicalize_user resolves it against the current cwd/root.
    let new_cwd = crate::fs::canonicalize_user(&file_path);
    let proc_tmp = thread.lock().process.clone(); let mut p = proc_tmp.lock();
    p.cwd = new_cwd;
    0
}

/// 161: `chroot(path)`.
/// ponytail: validates like chdir (ENOENT/ENOTDIR) but does NOT confine path
/// resolution — no per-process root yet. Enough for sshd privsep staging
/// (which only needs the call to succeed); real isolation means threading a
/// root through canonicalize_path/lookup if the threat model ever needs it.
pub(super) fn sys_chroot(path_ptr: u64) -> u64 {
    let path = match read_user_cstring(path_ptr) {
        Some(p) => p,
        None => return EFAULT,
    };
    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return ESRCH,
    };
    let cwd = {
        let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
        p.cwd.clone()
    };
    let vnode = match crate::fs::lookup_checked(&path) {
        Ok(v) => v,
        Err(_) => return ENOENT,
    };
    if !vnode_is_dir(&vnode) {
        return ENOTDIR;
    }
    // chroot must be a no-op unless CAP_SYS_ADMIN (Linux behavior).
    let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
    if p.cap_effective & crate::fs::perm::CAP_SYS_ADMIN == 0 {
        return EPERM;
    }
    drop(p);
    let canonical = crate::fs::canonicalize_path(&cwd, &path);
    let proc_tmp = thread.lock().process.clone(); let mut p = proc_tmp.lock();
    p.root = canonical;
    0
}

/// `getdents64(2)` (217): `linux_dirent64` records.
pub(super) fn sys_getdents64(fd: usize, dirp: *mut u8, count: usize) -> u64 {
    sys_getdents_impl(fd, dirp, count, true)
}

/// `getdents(2)` (78): legacy `linux_dirent` records (d_type in the
/// record's last byte). Same cursor semantics as getdents64.
pub(super) fn sys_getdents(fd: usize, dirp: *mut u8, count: usize) -> u64 {
    sys_getdents_impl(fd, dirp, count, false)
}

fn sys_getdents_impl(fd: usize, dirp: *mut u8, count: usize, is64: bool) -> u64 {
    if !validate_user_write_range(dirp as u64, count) {
        return EFAULT;
    }

    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return EBADF,
    };
    let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
    let slot = match p.fd_table.get(fd) {
        Some(s) => s,
        None => return EBADF,
    };
    let vnode = match slot.as_ref() {
        Some(v) => Arc::clone(v),
        None => return EBADF,
    };
    drop(p);

    // ── TAR-backed Directory: extract name+cursor, drop lock, then run list_dir_into.
    // IMPORTANT: we must NOT hold the vnode spinlock while calling vnode.lock() again
    // to update the cursor (that would re-entrantly deadlock the spinlock).
    let dir_info: Option<(alloc::string::String, usize)> = {
        let v = vnode.lock();
        if let crate::fs::vfs::VNode::Directory { name, cursor } = &v.vnode {
            Some((name.clone(), *cursor))
        } else {
            None
        }
        // v (and the spinlock) is released here
    };

    if let Some((dir_name, dir_cursor)) = dir_info {
        let initrd = *INITRD.lock();
        let data = match initrd {
            Some(d) => d,
            None => return 0,
        };
        let out = unsafe { core::slice::from_raw_parts_mut(dirp, count) };
        let (written, new_cursor) =
            crate::fs::dirent::list_dir_into(data, &dir_name, dir_cursor, out, is64);
        if written > 0 {
            // Safe: previous lock was dropped above.
            let mut v2 = vnode.lock();
            if let crate::fs::vfs::VNode::Directory { cursor: c, .. } = &mut v2.vnode {
                *c = new_cursor;
            }
        }
        return written as u64;
    // tprintln!("getdents64: fd={} entries={} written={} new_cursor={}", fd, entries.len(), written, new_cursor);
    }

    // ── FsNode (ext2 / real filesystem / synthetic filesystems) ───────────────────
    let (entries, cursor) = {
        let v = vnode.lock();
        match &v.vnode {
            crate::fs::vfs::VNode::FsNode { node, cursor } => {
                match node.list_dir_types() {
                    Ok(list) => (list, *cursor),
                    Err(_) => return EIO,
                }
            }
            _ => return ENOTDIR,
        }
    };
    crate::dprintln!("sys_getdents64: fd={} cursor={} entries={:?}", fd, cursor, entries);

    let out = unsafe { core::slice::from_raw_parts_mut(dirp, count) };
    let mut written: usize = 0;
    let mut new_cursor = entries.len();
    for (i, (name, d_type)) in entries.iter().enumerate().skip(cursor) {
        let rec = if is64 {
            crate::fs::dirent::pack_dirent64(
                &mut out[written..],
                i as u64,
                (i as i64) + 1,
                *d_type,
                name,
            )
        } else {
            crate::fs::dirent::pack_dirent(
                &mut out[written..],
                i as u64,
                (i as i64) + 1,
                *d_type,
                name,
            )
        };
        if rec == 0 {
            new_cursor = i;
            break;
        }
        written += rec;
    }

    if written > 0 {
        let mut v2 = vnode.lock();
        if let crate::fs::vfs::VNode::FsNode { cursor: c, .. } = &mut v2.vnode {
            *c = new_cursor;
        }
    }

    written as u64
}

pub(super) fn sys_readv(fd: usize, iov: *const [u64; 2], iovcnt: u64) -> u64 {
    if !validate_user_read_range(iov as u64, (iovcnt as usize) * core::mem::size_of::<[u64; 2]>()) {
        return EFAULT;
    }

    let vnode_opt = {
        let thread = crate::tasks::current_thread().expect("sys_readv: no current thread");
        let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
        if fd < p.fd_table.len() {
            p.fd_table[fd].clone()
        } else {
            None
        }
    };

    if let Some(vnode_arc) = vnode_opt {
        let mut total = 0;
        for i in 0..iovcnt {
            let ptr = unsafe { iov.add(i as usize) };
            let base = unsafe { (*ptr)[0] } as *mut u8;
            let len = unsafe { (*ptr)[1] } as usize;
            if len > 0 {
                if !validate_user_write_range(base as u64, len) {
                    return if total == 0 { EFAULT } else { total };
                }
                let slice = unsafe { core::slice::from_raw_parts_mut(base, len) };
                match crate::fs::vfs::OpenFile::read_file(&vnode_arc, slice) {
                    Ok(n) => {
                        total += n as u64;
                        if n < len { break; } // Short read
                    }
                    Err(e) => if total == 0 { return e; } else { break; }
                }
            }
        }
        return total;
    } else if fd == 0 {
        // Fallback for stdin if needed, though usually sys_read is used
        let mut total = 0;
        for i in 0..iovcnt {
            let ptr = unsafe { iov.add(i as usize) };
            let base = unsafe { (*ptr)[0] } as *mut u8;
            let len = unsafe { (*ptr)[1] } as usize;
            if len > 0 {
                let n = sys_read(fd, base, len) as usize;
                total += n as u64;
                if n < len { break; }
            }
        }
        return total;
    }
    EBADF
}

pub(super) fn sys_writev(fd: usize, iov: *const [u64; 2], iovcnt: u64) -> u64 {
    if !validate_user_read_range(iov as u64, (iovcnt as usize) * core::mem::size_of::<[u64; 2]>()) {
        return EFAULT;
    }

    let vnode_opt = {
        let thread = crate::tasks::current_thread().expect("sys_writev: no current thread");
        let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
        if fd < p.fd_table.len() {
            p.fd_table[fd].clone()
        } else {
            None
        }
    };

    if let Some(vnode_arc) = vnode_opt {
        let mut total = 0;
        for i in 0..iovcnt {
            let ptr = unsafe { iov.add(i as usize) };
            let base = unsafe { (*ptr)[0] } as *const u8;
            let len = unsafe { (*ptr)[1] } as usize;
            if len > 0 {
                if !validate_user_read_range(base as u64, len) {
                    return if total == 0 { EFAULT } else { total };
                }
                let slice = unsafe { core::slice::from_raw_parts(base, len) };
                match crate::fs::vfs::OpenFile::write_file(&vnode_arc, slice) {
                    Ok(n) => total += n as u64,
                    Err(e) => if total == 0 { return e; } else { break; }
                }
            }
        }
        return total;
    } else if fd == 1 || fd == 2 {
        let mut total = 0;
        for i in 0..iovcnt {
            let ptr = unsafe { iov.add(i as usize) };
            let base = unsafe { (*ptr)[0] } as *const u8;
            let len = unsafe { (*ptr)[1] } as usize;
            if len > 0 {
                if !validate_user_read_range(base as u64, len) {
                    return if total == 0 { EFAULT } else { total };
                }
                let slice = unsafe { core::slice::from_raw_parts(base, len) };
                if let Ok(s) = core::str::from_utf8(slice) {
                    crate::print!("{}", s);
                    tprint!("{}", s);
                    crate::dprint!("{}", s);
                } else {
                    for &b in slice {
                        crate::print!("{}", b as char);
                        tprint!("{}", b as char);
                        crate::dprint!("{}", b as char);
                    }
                }
                total += len as u64;
            }
        }
        return total as u64;
    }
    EBADF
}

pub(super) fn sys_dup2(oldfd: usize, newfd: usize) -> u64 {
    let t = crate::tasks::current_thread().expect("sys_dup2: no current thread");
    let (result, old_vnode) = {
        let proc_tmp = t.lock().process.clone(); let mut p = proc_tmp.lock();

        if oldfd >= p.fd_table.len() || p.fd_table[oldfd].is_none() {
            (EBADF, None)
        } else if oldfd == newfd {
            (newfd as u64, None)
        } else {
            let vnode = p.fd_table[oldfd].clone();
            let mut old = None;
            if newfd >= p.fd_table.len() {
                p.fd_table.resize(newfd + 1, None);
                p.fd_cloexec.resize(newfd + 1, false);
            } else {
                old = p.fd_table[newfd].take();
            }
            p.fd_table[newfd] = vnode;
            p.fd_cloexec[newfd] = false;
            (newfd as u64, old)
        }
    };
    if let Some(v) = old_vnode {
        let vnode_kind = { v.lock().vnode.clone() };
        if matches!(vnode_kind, VNode::Pipe { .. }) {
            wake_pipe_waiters();
        }
        if matches!(vnode_kind, VNode::DspAudioDevice) {
            crate::drivers::audio::vfs_node::dsp_flush();
        }
        if Arc::strong_count(&v) == 1 {
            if let VNode::SndPcmDevice { sub } = &vnode_kind {
                sub.release();
            }
        }
        if Arc::strong_count(&v) == 1
            && matches!(vnode_kind, crate::fs::vfs::VNode::InputEventDevice { .. } | crate::fs::vfs::VNode::InputMiceDevice { .. })
        {
            crate::drivers::keyboard::input_unregister(Arc::as_ptr(&v) as usize);
        }
    }
    crate::tasks::set_current_thread(Some(t));
    result
}

pub(super) fn sys_dup3(oldfd: usize, newfd: usize, flags: i32) -> u64 {
    let cloexec = (flags & 0o2000000) != 0; // O_CLOEXEC
    if oldfd == newfd {
        return super::EINVAL;
    }
    let t = crate::tasks::current_thread().expect("sys_dup3: no current thread");
    let (result, old_vnode) = {
        let proc_tmp = t.lock().process.clone(); let mut p = proc_tmp.lock();
        if oldfd >= p.fd_table.len() || p.fd_table[oldfd].is_none() {
            (EBADF, None)
        } else {
            let vnode = p.fd_table[oldfd].clone();
            let mut old = None;
            if newfd >= p.fd_table.len() {
                p.fd_table.resize(newfd + 1, None);
                p.fd_cloexec.resize(newfd + 1, false);
            } else {
                old = p.fd_table[newfd].take();
            }
            p.fd_table[newfd] = vnode;
            p.fd_cloexec[newfd] = cloexec;
            (newfd as u64, old)
        }
    };
    if let Some(v) = old_vnode {
        let vnode_kind = { v.lock().vnode.clone() };
        if matches!(vnode_kind, VNode::Pipe { .. }) {
            wake_pipe_waiters();
        }
        if Arc::strong_count(&v) == 1
            && matches!(vnode_kind, crate::fs::vfs::VNode::InputEventDevice { .. } | crate::fs::vfs::VNode::InputMiceDevice { .. })
        {
            crate::drivers::keyboard::input_unregister(Arc::as_ptr(&v) as usize);
        }
    }
    crate::tasks::set_current_thread(Some(t));
    result
}

/// One `utimensat` time field after special-value decoding.
#[derive(Clone, Copy)]
enum UtimeSpec {
    Omit,
    Now,
    Set(i64, u32),
}

fn parse_utime_pair(ptr: u64) -> Result<[UtimeSpec; 2], u64> {
    if ptr == 0 {
        return Ok([UtimeSpec::Now, UtimeSpec::Now]);
    }
    if !validate_user_read_range(ptr, 32) {
        return Err(EFAULT);
    }
    let buf = unsafe { core::slice::from_raw_parts(ptr as *const u8, 32) };
    let mut out = [UtimeSpec::Omit; 2];
    for i in 0..2 {
        let sec = i64::from_ne_bytes(buf[i * 16..i * 16 + 8].try_into().unwrap());
        let nsec = i64::from_ne_bytes(buf[i * 16 + 8..i * 16 + 16].try_into().unwrap());
        out[i] = match nsec {
            1073741823 => UtimeSpec::Now,  // UTIME_NOW
            1073741822 => UtimeSpec::Omit, // UTIME_OMIT
            v if (0..1_000_000_000).contains(&v) => {
                // Negative tv_sec (pre-epoch) is rejected: our on-disk
                // time fields are unsigned epoch seconds.
                if sec < 0 {
                    return Err(EINVAL);
                }
                UtimeSpec::Set(sec, v as u32)
            }
            _ => return Err(EINVAL),
        };
    }
    Ok(out)
}

fn parse_timeval_pair(ptr: u64) -> Result<[UtimeSpec; 2], u64> {
    if ptr == 0 {
        return Ok([UtimeSpec::Now, UtimeSpec::Now]);
    }
    if !validate_user_read_range(ptr, 32) {
        return Err(EFAULT);
    }
    let buf = unsafe { core::slice::from_raw_parts(ptr as *const u8, 32) };
    let mut out = [UtimeSpec::Omit; 2];
    for i in 0..2 {
        let sec = i64::from_ne_bytes(buf[i * 16..i * 16 + 8].try_into().unwrap());
        let usec = i64::from_ne_bytes(buf[i * 16 + 8..i * 16 + 16].try_into().unwrap());
        if sec < 0 || !(0..1_000_000).contains(&usec) {
            return Err(EINVAL);
        }
        out[i] = UtimeSpec::Set(sec, (usec * 1000) as u32);
    }
    Ok(out)
}

fn resolve_utime(spec: UtimeSpec) -> Option<(i64, u32)> {
    match spec {
        UtimeSpec::Omit => None,
        UtimeSpec::Now => {
            let ns = crate::time::realtime_nanos();
            Some((ns.div_euclid(1_000_000_000), ns.rem_euclid(1_000_000_000) as u32))
        }
        UtimeSpec::Set(sec, nsec) => Some((sec, nsec)),
    }
}

fn do_utimensat(dirfd: i32, path_ptr: u64, times: [UtimeSpec; 2], flags: u32) -> u64 {
    const AT_EMPTY_PATH: u32 = 0x1000;
    let path_is_null = path_ptr == 0;
    let path = if path_is_null {
        alloc::string::String::new()
    } else {
        match read_user_cstring(path_ptr) {
            Some(p) => p,
            None => return EFAULT,
        }
    };
    let node: alloc::sync::Arc<dyn crate::fs::vfs::FileNode> = if path.is_empty() {
        // Linux: NULL pathname always means "the fd" (futimens case);
        // an empty STRING requires AT_EMPTY_PATH.
        if !path_is_null && flags & AT_EMPTY_PATH == 0 {
            return ENOENT;
        }
        if dirfd < 0 {
            return EBADF;
        }
        let thread = match crate::tasks::current_thread() {
            Some(t) => t,
            None => return EBADF,
        };
        let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
        match p.fd_table.get(dirfd as usize).cloned().flatten() {
            Some(f) => {
                let g = f.lock();
                match &g.vnode {
                    VNode::FsNode { node, .. } => node.clone(),
                    _ => return EINVAL,
                }
            }
            None => return EBADF,
        }
    } else {
        let full = match resolve_dirfd_path(dirfd, &path) {
            Some(p) => p,
            None => return EBADF,
        };
        match crate::fs::lookup_checked(&full) {
            Ok(VNode::FsNode { node, .. }) => node,
            Ok(_) => return EINVAL,
            Err(crate::fs::LookupError::Denied) => return EACCES,
            Err(_) => return ENOENT,
        }
    };
    // Permission: owner (or root) may set arbitrary times; anyone else
    // needs write permission and may only set times to "now".
    let creds = match crate::fs::perm::current_creds() {
        Some(c) => c,
        None => return EPERM,
    };
    let perms = crate::fs::perm::perms_of(&*node);
    if creds.uid != perms.uid && creds.uid != 0 {
        let now_only = matches!(times[0], UtimeSpec::Now | UtimeSpec::Omit)
            && matches!(times[1], UtimeSpec::Now | UtimeSpec::Omit);
        if !now_only {
            return EACCES;
        }
        if !crate::fs::perm::check(&perms, &creds, crate::fs::perm::Access::Write).is_allow() {
            return EACCES;
        }
    }
    match node.set_times(resolve_utime(times[0]), resolve_utime(times[1])) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

pub(super) fn sys_utimensat(dirfd: i32, path_ptr: u64, times_ptr: u64, flags: u32) -> u64 {
    const AT_SYMLINK_NOFOLLOW: u32 = 0x100;
    const AT_EMPTY_PATH: u32 = 0x1000;
    if flags & !(AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH) != 0 {
        return EINVAL;
    }
    let times = match parse_utime_pair(times_ptr) {
        Ok(t) => t,
        Err(e) => return e,
    };
    do_utimensat(dirfd, path_ptr, times, flags)
}

/// `utimes(2)`: legacy timeval form.
pub(super) fn sys_utimes(path_ptr: u64, times_ptr: u64) -> u64 {
    const AT_FDCWD: i32 = -100;
    let times = match parse_timeval_pair(times_ptr) {
        Ok(t) => t,
        Err(e) => return e,
    };
    do_utimensat(AT_FDCWD, path_ptr, times, 0)
}

/// `utime(2)`: `struct utimbuf { time_t actime; time_t modtime; }`
/// (whole seconds). NULL times means both set to now, as in Linux.
pub(super) fn sys_utime(path_ptr: u64, times_ptr: u64) -> u64 {
    const AT_FDCWD: i32 = -100;
    let times = if times_ptr == 0 {
        [UtimeSpec::Now, UtimeSpec::Now]
    } else {
        if !validate_user_read_range(times_ptr, 16) {
            return EFAULT;
        }
        // SAFETY: range validated above; two native `time_t` (i64)
        // fields are the complete utimbuf.
        let buf = unsafe { core::slice::from_raw_parts(times_ptr as *const u8, 16) };
        let mut out = [UtimeSpec::Omit; 2];
        for i in 0..2 {
            let sec = i64::from_ne_bytes(buf[i * 8..i * 8 + 8].try_into().unwrap());
            if sec < 0 {
                return EINVAL;
            }
            out[i] = UtimeSpec::Set(sec, 0);
        }
        out
    };
    do_utimensat(AT_FDCWD, path_ptr, times, 0)
}

/// `futimesat(2)`: dirfd-relative legacy timeval form.
pub(super) fn sys_futimesat(dirfd: i32, path_ptr: u64, times_ptr: u64) -> u64 {
    let times = match parse_timeval_pair(times_ptr) {
        Ok(t) => t,
        Err(e) => return e,
    };
    do_utimensat(dirfd, path_ptr, times, 0)
}

pub(super) fn sys_renameat(oldfd: i32, oldpath: u64, newfd: i32, newpath: u64) -> u64 {
    let old_path = match read_user_cstring(oldpath) {
        Some(p) => p,
        None => return EFAULT,
    };
    let new_path = match read_user_cstring(newpath) {
        Some(p) => p,
        None => return EFAULT,
    };
    if old_path.is_empty() || new_path.is_empty() {
        return ENOENT;
    }
    let old_full = match resolve_dirfd_path(oldfd, &old_path) {
        Some(p) => p,
        None => return EBADF,
    };
    let new_full = match resolve_dirfd_path(newfd, &new_path) {
        Some(p) => p,
        None => return EBADF,
    };
    renameat_full(&old_full, &new_full, false)
}

/// Cross-directory (or ext4 same-directory) file move built from parent
/// primitives, for filesystems whose node `rename()` is ENOSYS (ext4)
/// or leaf-only (tmpfs stays in its old parent).
///
/// `link` at the destination name then `unlink` at the source name is an
/// ordinary kernel rename decomposed; not atomic (a failure between the
/// two steps rolls back best-effort). Files only: a directory must not
/// take this path -- ext4 `unlink` frees a directory inode outright and
/// tmpfs `link` refuses directories, so either would corrupt or lose
/// the tree. Returns `None` when the primitive pair does not apply
/// (caller keeps its previous ENOSYS); `Some(EXDEV)` when the parents
/// are provably different filesystems (st_dev is 0 on both tmpfs and
/// ext4 nodes, so classification is by concrete node type, and ext4
/// parents must share one Ext4Fs).
fn rename_via_link_unlink(
    old_parent: &crate::fs::vfs::VNode,
    new_parent: &crate::fs::vfs::VNode,
    old_node: &alloc::sync::Arc<dyn crate::fs::vfs::FileNode>,
    old_base: &str,
    new_base: &str,
    dest: Option<(bool, &alloc::sync::Arc<dyn crate::fs::vfs::FileNode>)>,
) -> Option<u64> {
    const EXDEV: u64 = (-18i64) as u64;
    let (old_pnode, new_pnode) = match (old_parent, new_parent) {
        (
            crate::fs::vfs::VNode::FsNode { node: a, .. },
            crate::fs::vfs::VNode::FsNode { node: b, .. },
        ) => (a.clone(), b.clone()),
        _ => return None,
    };
    if old_node.is_dir() {
        return None;
    }
    let old_ext4 = old_pnode.as_any().downcast_ref::<crate::fs::ext4::Ext4Node>();
    let new_ext4 = new_pnode.as_any().downcast_ref::<crate::fs::ext4::Ext4Node>();
    let old_tmp = old_pnode.as_any().downcast_ref::<crate::fs::tmpfs::TmpFsNode>().is_some();
    let new_tmp = new_pnode.as_any().downcast_ref::<crate::fs::tmpfs::TmpFsNode>().is_some();
    // 0 = same fs, 1 = provably different fs, 2 = unclassifiable.
    let cls = match (old_ext4, new_ext4) {
        (Some(a), Some(b)) => {
            if alloc::sync::Arc::ptr_eq(&a.fs, &b.fs) { 0 } else { 1 }
        }
        (None, None) if old_tmp && new_tmp => 0,
        (Some(_), None) if new_tmp => 1,
        (None, Some(_)) if old_tmp => 1,
        _ => 2,
    };
    match cls {
        1 => return Some(EXDEV),
        2 => return None,
        _ => {}
    }
    // An existing destination file is replaced (Linux rename semantics);
    // a destination directory is not (EISDIR). Directory sources never
    // reach here (returned None above).
    if let Some((dest_is_dir, dest_node)) = dest {
        // Destination aliasing the source (hardlink, or a symlink the
        // lookup followed onto the source inode): renaming a name onto
        // itself. Unlinking the destination first would free the shared
        // inode under the source, so leave both names in place.
        let same_inode = alloc::sync::Arc::ptr_eq(old_node, dest_node)
            || match (
                old_node.as_any().downcast_ref::<crate::fs::ext4::Ext4Node>(),
                dest_node.as_any().downcast_ref::<crate::fs::ext4::Ext4Node>(),
            ) {
                (Some(a), Some(b)) => {
                    a.ino == b.ino && alloc::sync::Arc::ptr_eq(&a.fs, &b.fs)
                }
                _ => false,
            };
        if same_inode {
            return Some(0);
        }
        if dest_is_dir {
            return Some(EISDIR);
        }
        if let Err(e) = new_pnode.unlink(new_base) {
            // tmpfs unlink reports Err(0) for a vanished/non-empty entry.
            return Some(if e == 0 { ENOENT } else { e });
        }
    }
    if let Err(e) = new_pnode.link(new_base, old_node.clone()) {
        return Some(e);
    }
    match old_pnode.unlink(old_base) {
        Ok(()) => Some(0),
        Err(e) => {
            let _ = new_pnode.unlink(new_base);
            Some(if e == 0 { ENOENT } else { e })
        }
    }
}

/// Shared core of renameat/renameat2 operating on already-resolved paths.
/// `noreplace` (RENAME_NOREPLACE) fails EEXIST when the destination
/// exists, checked against the same lookup the rename itself uses rather
/// than a separate pre-check that could race a create between check and
/// rename.
fn renameat_full(old_full: &str, new_full: &str, noreplace: bool) -> u64 {
    let creds = match crate::fs::perm::current_creds() {
        Some(c) => c,
        None => return EPERM,
    };
    let old_vn = match crate::fs::lookup_checked(&old_full) {
        Ok(v) => v,
        Err(crate::fs::LookupError::Denied) => return EACCES,
        Err(_) => return ENOENT,
    };
    let new_vn = match crate::fs::lookup_checked(&new_full) {
        Ok(v) => Some(v),
        Err(crate::fs::LookupError::Denied) => return EACCES,
        Err(_) => None,
    };
    if noreplace && new_vn.is_some() {
        return EEXIST;
    }
    // The parent directory of a path: the directory whose w bit gates adding
    // or removing the leaf name.
    let parent_of = |path: &str| -> Option<crate::fs::vfs::VNode> {
        let clean = path.trim_start_matches('/');
        match clean.rfind('/') {
            Some(idx) => {
                let parent = if idx == 0 { "/" } else { &clean[..idx] };
                crate::fs::lookup_checked(parent).ok()
            }
            None => crate::fs::lookup_checked("/").ok(),
        }
    };
    let old_parent = match parent_of(&old_full) {
        Some(p) => p,
        None => return ENOENT,
    };
    let new_parent = match parent_of(&new_full) {
        Some(p) => p,
        None => return ENOENT,
    };
    // Removing the source entry needs w on the source parent and clears the
    // sticky-bit rule there.
    let old_owner = match &old_vn {
        crate::fs::vfs::VNode::FsNode { node, .. } => crate::fs::perm::perms_of(node.as_ref()).uid,
        _ => return EPERM,
    };
    let old_perms = match &old_parent {
        crate::fs::vfs::VNode::FsNode { node, .. } => crate::fs::perm::perms_of(node.as_ref()),
        _ => return EPERM,
    };
    if !crate::fs::perm::check(&old_perms, &creds, crate::fs::perm::Access::Remove).is_allow() {
        return EACCES;
    }
    if !crate::fs::perm::check_sticky(&old_perms, old_owner, &creds).is_allow() {
        return EPERM;
    }
    // Adding the destination entry needs w on the destination parent and, if
    // it already exists, clears its sticky-bit rule.
    if let Some(ref nv) = new_vn {
        let new_owner = match nv {
            crate::fs::vfs::VNode::FsNode { node, .. } => crate::fs::perm::perms_of(node.as_ref()).uid,
            _ => return EPERM,
        };
        let new_perms = match &new_parent {
            crate::fs::vfs::VNode::FsNode { node, .. } => crate::fs::perm::perms_of(node.as_ref()),
            _ => return EPERM,
        };
        if !crate::fs::perm::check(&new_perms, &creds, crate::fs::perm::Access::Create).is_allow() {
            return EACCES;
        }
        if !crate::fs::perm::check_sticky(&new_perms, new_owner, &creds).is_allow() {
            return EPERM;
        }
    }
    // Renaming a path onto itself is a successful no-op on Linux (the
    // existence checks above already passed); without this the generic
    // link/unlink fallback would unlink the source as its own
    // destination.
    if old_full == new_full {
        return 0;
    }
    match &old_vn {
        crate::fs::vfs::VNode::FsNode { node, .. } => {
            if node.vfat_fs_ptr() != 0 {
                let target_parent = match &new_parent {
                    crate::fs::vfs::VNode::FsNode { node, .. } => node.vfat_dir_cluster(),
                    _ => None,
                };
                let target_fs = match &new_parent {
                    crate::fs::vfs::VNode::FsNode { node, .. } => node.vfat_fs_ptr(),
                    _ => 0,
                };
                const EXDEV: u64 = (-18i64) as u64;
                if target_fs != 0 && target_fs != node.vfat_fs_ptr() {
                    return EXDEV;
                }
                match node.rename_with_target_parent(&new_full, target_parent) {
                    Ok(_) => 0,
                    Err(e) => e,
                }
            } else {
                let old_base = old_full.rsplit('/').next().unwrap_or(old_full);
                let new_base = new_full.rsplit('/').next().unwrap_or(new_full);
                let old_parent_str = {
                    let clean = old_full.trim_start_matches('/');
                    match clean.rfind('/') {
                        Some(idx) => &clean[..idx],
                        None => "",
                    }
                };
                let new_parent_str = {
                    let clean = new_full.trim_start_matches('/');
                    match clean.rfind('/') {
                        Some(idx) => &clean[..idx],
                        None => "",
                    }
                };
                let same_parent = old_parent_str == new_parent_str;
                // Same-directory: the leaf primitives are exact here
                // (tmpfs rename/rename_child). Cross-directory must NOT
                // call node.rename(): tmpfs rename() moves only the
                // basename within the OLD parent and returns success,
                // silently leaving the file in the wrong directory.
                if same_parent {
                    match node.rename(&new_full) {
                        Ok(_) => return 0,
                        Err(e) if e != ENOSYS => return e,
                        Err(_) => {
                            if let crate::fs::vfs::VNode::FsNode { node: pnode, .. } = &old_parent {
                                if pnode.rename_child(old_base, new_base).is_ok() {
                                    return 0;
                                }
                            }
                        }
                    }
                }
                // ext4 (rename is unconditional ENOSYS) and cross-parent
                // tmpfs land here: move the entry via the parents'
                // link/unlink pair. Files only (see helper); anything
                // else keeps the honest ENOSYS.
                let dest = match &new_vn {
                    Some(crate::fs::vfs::VNode::FsNode { node: dn, .. }) => Some((dn.is_dir(), dn)),
                    _ => None,
                };
                match rename_via_link_unlink(
                    &old_parent, &new_parent, node, old_base, new_base, dest,
                ) {
                    Some(r) => r,
                    None => ENOSYS,
                }
            }
        },
        _ => EPERM,
    }
}

pub(super) fn sys_renameat2(oldfd: i32, oldpath: u64, newfd: i32, newpath: u64, flags: u32) -> u64 {
    const RENAME_NOREPLACE: u32 = 1;
    const RENAME_EXCHANGE: u32 = 2;
    const RENAME_WHITEOUT: u32 = 4;
    const RENAME_NOWHITEOUT: u32 = 8;

    if flags & !(RENAME_NOREPLACE | RENAME_EXCHANGE | RENAME_WHITEOUT | RENAME_NOWHITEOUT) != 0 {
        return EINVAL;
    }
    // This VFS has no whiteout support. Linux fails filesystems that
    // cannot honour RENAME_WHITEOUT rather than dropping the flag and
    // performing a plain rename; RENAME_NOWHITEOUT gets the same EINVAL
    // here (documented deviation: on a whiteout-capable fs Linux would
    // accept NOWHITEOUT with a plain rename).
    if flags & (RENAME_WHITEOUT | RENAME_NOWHITEOUT) != 0 {
        return EINVAL;
    }
    if flags & RENAME_EXCHANGE != 0 {
        // Linux: RENAME_EXCHANGE|RENAME_NOREPLACE is an invalid combo.
        if flags & RENAME_NOREPLACE != 0 {
            return EINVAL;
        }
        return rename_exchange(oldfd, oldpath, newfd, newpath);
    }
    let noreplace = flags & RENAME_NOREPLACE != 0;
    let old_path = match read_user_cstring(oldpath) {
        Some(p) => p,
        None => return EFAULT,
    };
    let new_path = match read_user_cstring(newpath) {
        Some(p) => p,
        None => return EFAULT,
    };
    if old_path.is_empty() || new_path.is_empty() {
        return ENOENT;
    }
    let old_full = match resolve_dirfd_path(oldfd, &old_path) {
        Some(p) => p,
        None => return EBADF,
    };
    let new_full = match resolve_dirfd_path(newfd, &new_path) {
        Some(p) => p,
        None => return EBADF,
    };
    renameat_full(&old_full, &new_full, noreplace)
}

/// RENAME_EXCHANGE: swap two existing paths.
///
/// The VFS rename primitive is same-directory only (tmpfs `rename` moves
/// the leaf within its own parent; ext4 `rename` is ENOSYS and falls back
/// to same-parent `rename_child`), so exchange is restricted to a single
/// parent directory and fails EINVAL across parents rather than silently
/// swapping leaf names in the wrong directories. Within one parent it is
/// three chained `renameat_full` steps via a unique temp leaf: correct,
/// but not atomic like Linux's single exchange; a failure mid-sequence
/// rolls back best-effort (temp leaf back to the old path).
fn rename_exchange(oldfd: i32, oldpath: u64, newfd: i32, newpath: u64) -> u64 {
    let old_path = match read_user_cstring(oldpath) {
        Some(p) => p,
        None => return EFAULT,
    };
    let new_path = match read_user_cstring(newpath) {
        Some(p) => p,
        None => return EFAULT,
    };
    if old_path.is_empty() || new_path.is_empty() {
        return ENOENT;
    }
    let old_full = match resolve_dirfd_path(oldfd, &old_path) {
        Some(p) => p,
        None => return EBADF,
    };
    let new_full = match resolve_dirfd_path(newfd, &new_path) {
        Some(p) => p,
        None => return EBADF,
    };
    let lookup_one = |p: &str| -> Result<crate::fs::vfs::VNode, u64> {
        match crate::fs::lookup_checked(p) {
            Ok(v) => Ok(v),
            Err(crate::fs::LookupError::Denied) => Err(EACCES),
            Err(_) => Err(ENOENT),
        }
    };
    let old_vn = match lookup_one(&old_full) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let new_vn = match lookup_one(&new_full) {
        Ok(v) => v,
        Err(e) => return e,
    };
    if old_full == new_full {
        return 0;
    }
    // Parent directory strings, mirroring renameat_full's parent_of.
    let old_parent = {
        let clean = old_full.trim_start_matches('/');
        match clean.rfind('/') {
            Some(idx) => &clean[..idx],
            None => "",
        }
    };
    let new_parent = {
        let clean = new_full.trim_start_matches('/');
        match clean.rfind('/') {
            Some(idx) => &clean[..idx],
            None => "",
        }
    };
    if old_parent != new_parent {
        return EINVAL;
    }
    let (old_is_dir, new_is_dir) = match (&old_vn, &new_vn) {
        (
            crate::fs::vfs::VNode::FsNode { node: a, .. },
            crate::fs::vfs::VNode::FsNode { node: b, .. },
        ) => (a.is_dir(), b.is_dir()),
        _ => return EPERM,
    };
    if old_is_dir != new_is_dir {
        return EINVAL;
    }
    // Unique temp leaf in the shared parent. The lookup just above makes
    // a collision with either operand impossible; the loop only guards
    // against leftovers from a previously interrupted exchange.
    static XCHG_SEQ: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
    let parent_prefix = match old_full.rfind('/') {
        Some(0) | None => "",
        Some(idx) => &old_full[..idx],
    };
    let mut tmp_full = alloc::string::String::new();
    for _ in 0..16 {
        let seq = XCHG_SEQ.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        tmp_full = alloc::format!("{}/.dragos-xchg-{}", parent_prefix, seq);
        if crate::fs::lookup(&tmp_full).is_none() {
            break;
        }
    }
    if crate::fs::lookup(&tmp_full).is_some() {
        return EEXIST;
    }
    let r1 = renameat_full(&old_full, &tmp_full, false);
    if r1 != 0 {
        return r1;
    }
    let r2 = renameat_full(&new_full, &old_full, false);
    if r2 != 0 {
        let _ = renameat_full(&tmp_full, &old_full, false);
        return r2;
    }
    let r3 = renameat_full(&tmp_full, &new_full, false);
    if r3 != 0 {
        let _ = renameat_full(&old_full, &new_full, false);
        let _ = renameat_full(&tmp_full, &old_full, false);
        return r3;
    }
    0
}

struct FbInfoSys {
    phys_addr: u64,
    width: u32,
    height: u32,
    pitch: u32,
    bpp: u8,
}

pub(super) fn sys_get_fb_info(arg1: u64) -> u64 {
    if !validate_user_write_range(arg1, core::mem::size_of::<FbInfoSys>()) {
        return EFAULT;
    }
    
    let info = unsafe { crate::graphics::FRAMEBUFFER_INFO };
    if let Some(fb) = info {
        let mut alloc = FRAME_ALLOCATOR.lock();
        let mut mapper = mapper_for(read_cr3());
        let page_count = (fb.size as usize + PAGE_SIZE as usize - 1) / PAGE_SIZE as usize;
        let _ = mapper.map_range(
            &mut *alloc,
            VirtAddr(fb.address.0),
            PhysAddr(fb.address.0),
            page_count * PAGE_SIZE as usize,
            PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::USER,
        );
        drop(alloc);
        unsafe {
            write_cr3(read_cr3());
        }

        let ptr = arg1 as *mut FbInfoSys;
        unsafe {
            (*ptr).phys_addr = fb.address.0;
            (*ptr).width = fb.width as u32;
            (*ptr).height = fb.height as u32;
            (*ptr).pitch = fb.stride as u32;
            (*ptr).bpp = 32;
        }
        0
    } else {
        ENOSYS
    }
}

pub(super) fn sys_access(path_ptr: u64, mode: u32) -> u64 {
    const AT_FDCWD: i32 = -100;
    sys_faccessat(AT_FDCWD, path_ptr, mode, 0)
}

pub(super) fn sys_faccessat(dirfd: i32, path_ptr: u64, mode: u32, flags: u32) -> u64 {
    const AT_SYMLINK_NOFOLLOW: u32 = 0x100;
    const AT_EACCESS: u32 = 0x200;
    const AT_EMPTY_PATH: u32 = 0x1000;
    if mode & !0b111 != 0 {
        return EINVAL;
    }
    if flags & !(AT_SYMLINK_NOFOLLOW | AT_EACCESS | AT_EMPTY_PATH) != 0 {
        return EINVAL;
    }
    let path = match read_user_cstring(path_ptr) {
        Some(p) => p,
        None => return EFAULT,
    };
    let mut st = Stat::default();
    let rc = if path.is_empty() {
        if flags & AT_EMPTY_PATH == 0 {
            return ENOENT;
        }
        if dirfd < 0 {
            return EBADF;
        }
        fstat_internal(dirfd as usize, &mut st)
    } else {
        let full_path = match resolve_dirfd_path(dirfd, &path) {
            Some(p) => p,
            None => return EBADF,
        };
        if flags & AT_SYMLINK_NOFOLLOW != 0 {
            stat_internal_nofollow(&full_path, &mut st)
        } else {
            stat_internal(&full_path, &mut st)
        }
    };
    if rc != 0 {
        return rc;
    }
    if mode == 0 {
        return 0;
    }
    // Permission check as the fsuid-mapped creds (current_creds):
    // root passes except X_OK needs some execute bit on non-dirs;
    // otherwise the applicable class bits (owner/group incl.
    // supplementary groups/other) must cover every requested bit.
    let creds = match crate::fs::perm::current_creds() {
        Some(c) => c,
        None => return EPERM,
    };
    if creds.uid == 0 {
        if mode & 1 != 0 && st.st_mode & 0o111 == 0 && st.st_mode & 0o170000 != 0o040000 {
            return EACCES;
        }
        return 0;
    }
    let bits = if st.st_uid == creds.uid {
        (st.st_mode >> 6) & 7
    } else if st.st_gid == creds.gid || creds.groups.contains(&st.st_gid) {
        (st.st_mode >> 3) & 7
    } else {
        st.st_mode & 7
    };
    if mode & !bits != 0 {
        EACCES
    } else {
        0
    }
}

/// `faccessat2(2)` (x86-64 439): faccessat with flag validation.
/// Shares sys_faccessat's real mode check (AT_EACCESS accepted;
/// creds already run as fsuid, which is what Linux checks).
pub(super) fn sys_faccessat2(dirfd: i32, path_ptr: u64, mode: u32, flags: u32) -> u64 {
    const AT_SYMLINK_NOFOLLOW: u32 = 0x100;
    const AT_EACCESS: u32 = 0x200;
    const AT_EMPTY_PATH: u32 = 0x1000;
    if flags & !(AT_SYMLINK_NOFOLLOW | AT_EACCESS | AT_EMPTY_PATH) != 0 {
        return EINVAL;
    }
    sys_faccessat(dirfd, path_ptr, mode, flags)
}

pub(super) fn sys_unlinkat(dirfd: i32, path_ptr: u64, flags: u32) -> u64 {
    const AT_REMOVEDIR: u32 = 0x200;
    if flags & !AT_REMOVEDIR != 0 {
        return EINVAL;
    }
    let path = match read_user_cstring(path_ptr) {
        Some(p) => p,
        None => return EFAULT,
    };
    if path.is_empty() {
        return ENOENT;
    }
    let full_path = match resolve_dirfd_path(dirfd, &path) {
        Some(p) => p,
        None => return EBADF,
    };
    let clean = full_path.trim_start_matches('/');
    if clean.is_empty() {
        return EBUSY;
    }
    let must_be_dir = (flags & AT_REMOVEDIR) != 0;
    let target_vn = match crate::fs::lookup_checked(&full_path) {
        Ok(v) => v,
        Err(crate::fs::LookupError::Denied) => return EACCES,
        Err(_) => return ENOENT,
    };
    match &target_vn {
        VNode::FsNode { node, .. } => {
            if must_be_dir && !node.is_dir() {
                return ENOTDIR;
            }
            if !must_be_dir && node.is_dir() {
                return EISDIR;
            }
        }
        _ => {
            if must_be_dir {
                return ENOTDIR;
            }
            return EPERM;
        }
    }
    let creds = match crate::fs::perm::current_creds() {
        Some(c) => c,
        None => return EPERM,
    };
    let (parent_rel, name) = match clean.rfind('/') {
        Some(pos) => (&clean[..pos], &clean[pos + 1..]),
        None => ("", clean),
    };
    if name == "." || name == ".." {
        return if must_be_dir { EINVAL } else { EISDIR };
    }
    let parent_vn = if parent_rel.is_empty() {
        crate::fs::lookup("/")
    } else {
        crate::fs::lookup(&alloc::format!("/{}", parent_rel))
    };
    match parent_vn {
        Some(VNode::FsNode { node, .. }) => {
            // The directory needs w+x, and the sticky bit further restricts
            // who may remove an entry they do not own (Linux's /tmp rule).
            let parent_perms = crate::fs::perm::perms_of(node.as_ref());
            if !crate::fs::perm::check(&parent_perms, &creds, crate::fs::perm::Access::Remove)
                .is_allow()
            {
                return EACCES;
            }
            let entry_owner = match &target_vn {
                VNode::FsNode { node, .. } => crate::fs::perm::perms_of(node.as_ref()).uid,
                _ => return EPERM,
            };
            if !crate::fs::perm::check_sticky(&parent_perms, entry_owner, &creds).is_allow() {
                return EPERM;
            }
            match node.unlink(name) {
                Ok(()) => {
                    crate::arch::x86_64::syscalls::net::remove_listener(&full_path);
                    crate::fs::dentry_remove(&full_path);
                    0 },
                Err(e) => if e == 0 { ENOTEMPTY } else { e },
            }
        }
        Some(_) => ENOTDIR,
        None => ENOENT,
    }
}

pub(super) fn sys_unlink(path_ptr: u64) -> u64 {
    const AT_FDCWD: i32 = -100;
    sys_unlinkat(AT_FDCWD, path_ptr, 0)
}

pub(super) fn sys_rmdir(path_ptr: u64) -> u64 {
    const AT_FDCWD: i32 = -100;
    sys_unlinkat(AT_FDCWD, path_ptr, 0x200)
}

/// `close_range(first, last, flags)`: closes every fd in `first..=last`.
/// Only `flags == 0` (or CLOSE_RANGE_UNSHARE, a no-op here) is accepted.
pub(super) fn sys_close_range(first: u32, last: u32, flags: u32) -> u64 {
    const CLOSE_RANGE_UNSHARE: u32 = 0x2;
    if flags & !CLOSE_RANGE_UNSHARE != 0 {
        return EINVAL;
    }
    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return ESRCH,
    };
    let mut to_close = alloc::vec::Vec::new();
    {
        let proc_tmp = thread.lock().process.clone(); let mut p = proc_tmp.lock();
        let max_fd = (last as usize).min(p.fd_table.len().saturating_sub(1));
        if (first as usize) <= max_fd {
            for fd in (first as usize)..=max_fd {
                if let Some(v) = p.fd_table[fd].take() {
                    to_close.push(v);
                }
            }
        }
    }
    let closer_pid = crate::tasks::thread_process(&thread).lock().pid;
    for v in to_close {
        if let Some(key) = inode_key_of_openfile(&v) {
            release_posix_on_close(closer_pid, key);
        }
        release_open_file(v);
    }
    0
}

pub(super) fn sys_fstatat(dirfd: i32, path_ptr: u64, statbuf: *mut Stat, flags: u32) -> u64 {
    const AT_FDCWD: i32 = -100;
    const AT_SYMLINK_NOFOLLOW: u32 = 0x100;
    const AT_NO_AUTOMOUNT: u32 = 0x800;
    const AT_EMPTY_PATH: u32 = 0x1000;

    let valid_flags = AT_SYMLINK_NOFOLLOW | AT_NO_AUTOMOUNT | AT_EMPTY_PATH | 0x6000;
    if flags & !valid_flags != 0 {
        return EINVAL;
    }
    if !validate_user_write_range(statbuf as u64, core::mem::size_of::<Stat>()) {
        return EFAULT;
    }
    let path = match read_user_cstring(path_ptr) {
        Some(p) => p,
        None => return EFAULT,
    };
    let mut st = Stat::default();
    let ret = if path.is_empty() && (flags & AT_EMPTY_PATH) != 0 {
        if dirfd == AT_FDCWD {
            stat_internal("/", &mut st)
        } else {
            fstat_internal(dirfd as usize, &mut st)
        }
    } else {
        let full_path = match resolve_dirfd_path(dirfd, &path) {
            Some(p) => p,
            None => {
                crate::dprintln!("sys_fstatat: dirfd={} path='{}' -> EBADF", dirfd, path);
                return EBADF;
            }
        };
        if flags & AT_SYMLINK_NOFOLLOW != 0 {
            stat_internal_nofollow(&full_path, &mut st)
        } else {
            stat_internal(&full_path, &mut st)
        }
    };
    if ret == 0 {
        unsafe {
            core::ptr::write(statbuf, st);
        }
    }
    crate::dprintln!("sys_fstatat: dirfd={} path='{}' -> ret={}", dirfd, path, ret);
    ret
}

/// `mkdir(path, mode)`: creates a directory via the mounted fs.
pub(super) fn sys_mkdir(path_ptr: u64, mode: u32) -> u64 {
    // mkdir(2) is mkdirat(AT_FDCWD, path, mode).
    sys_mkdirat(-100, path_ptr, mode) // AT_FDCWD
}

/// `mkdirat(2)` (x86-64 258).
///
/// Needed in its own right because glibc's `fs::create_dir` calls it directly,
/// not `mkdir`. Without it, syscall 258 fell through to the dispatcher's
/// default arm and returned ENOSYS, so every glibc program that created a
/// directory died at the call — zellij at its very first statement, creating
/// its temp dir, with the panic pointing at its own logging setup rather than
/// at the missing syscall.
pub(super) fn sys_mkdirat(dirfd: i32, path_ptr: u64, mode: u32) -> u64 {
    const AT_FDCWD_LOCAL: i32 = -100;
    let path = match read_user_cstring(path_ptr) {
        Some(p) => p,
        None => return EFAULT,
    };
    if path.is_empty() {
        return ENOENT;
    }
    // A dirfd other than AT_FDCWD names an open directory; resolve against it
    // rather than treating the path as absolute.
    let full_path = if dirfd == AT_FDCWD_LOCAL {
        path.clone()
    } else {
        match resolve_dirfd_path(dirfd, &path) {
            Some(p) => p,
            None => return EBADF,
        }
    };
    if crate::fs::lookup(&full_path).is_some() {
        return EEXIST;
    }
    // The parent directory needs w+x on it; the umask and the new entry's
    // owner are applied inside fs::create.
    let creds = crate::fs::perm::current_creds();
    if let Some(creds) = creds.as_ref() {
        let rc = check_create_dir(&full_path, creds);
        if rc != 0 {
            return rc;
        }
    }
    match crate::fs::create(&full_path, true, mode as u32 & 0o7777) {
        Some(_) => 0,
        None => {
            ENOENT
        }
    }
}

/// `sendfile(2)` (40): copy a regular file to a writable fd (usually a
/// socket), optionally at an explicit file offset.
///
/// This is deliberately a buffered copy, not a zero-copy page-cache splice:
/// there is no page-cache-to-socket path in this kernel, and a copy that reads
/// through the same VFS the rest of the kernel uses is auditable. The 64 KiB
/// chunk keeps the heap buffer bounded and is the size nginx's sendfile path
/// is comfortable with.
pub(super) fn sys_sendfile(out_fd: usize, in_fd: usize, offset_ptr: u64, count: usize) -> u64 {
    const CHUNK: usize = 64 * 1024;

    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return EBADF,
    };
    let (in_file, out_file) = {
        let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
        let i = match p.fd_table.get(in_fd).cloned().flatten() {
            Some(f) => f,
            None => return EBADF,
        };
        let o = match p.fd_table.get(out_fd).cloned().flatten() {
            Some(f) => f,
            None => return EBADF,
        };
        (i, o)
    };

    // `in_fd` must name a regular file. Sockets, pipes and devices are not
    // sendfile sources.
    if !{
        let f = in_file.lock();
        matches!(
            f.vnode,
            crate::fs::vfs::VNode::FsNode { .. }
                | crate::fs::vfs::VNode::InitrdFile { .. }
                | crate::fs::vfs::VNode::BlockFile { .. }
        )
    } {
        return EINVAL;
    }

    let explicit_offset = offset_ptr != 0;
    let mut offset: u64 = 0;
    if explicit_offset {
        if !validate_user_read_range(offset_ptr, core::mem::size_of::<u64>())
            || !validate_user_write_range(offset_ptr, core::mem::size_of::<u64>())
        {
            return EFAULT;
        }
        offset = unsafe { *(offset_ptr as *const u64) };
    }

    if count == 0 {
        return 0;
    }

    let mut buf = alloc::vec![0u8; core::cmp::min(count, CHUNK)];
    let mut total: usize = 0;

    while total < count {
        let want = core::cmp::min(count - total, buf.len());
        let chunk = &mut buf[..want];

        let read_res = if explicit_offset {
            read_regular_at(&in_file, offset as usize, chunk)
        } else {
            crate::fs::vfs::OpenFile::read_file(&in_file, chunk)
        };

        let n = match read_res {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                if total > 0 {
                    break;
                }
                return e;
            }
        };

        let written = match crate::fs::vfs::OpenFile::write_file(&out_file, &buf[..n]) {
            Ok(w) => w,
            Err(e) if e == EAGAIN => {
                // A non-blocking destination with buffer room missing: report
                // what has already been transferred, or EAGAIN if nothing.
                if total == 0 && !explicit_offset {
                    unread_regular(&in_file, n);
                }
                if total > 0 {
                    break;
                }
                return EAGAIN;
            }
            Err(e) if e == EPIPE => return super::handle_sigpipe(),
            Err(e) => {
                if total == 0 && !explicit_offset {
                    unread_regular(&in_file, n);
                }
                if total > 0 {
                    break;
                }
                return e;
            }
        };

        total += written;
        if explicit_offset {
            offset += written as u64;
        }
        if written < n {
            // Short write: the file position must only advance by what the
            // destination actually took, or the unwritten tail is lost.
            if !explicit_offset {
                unread_regular(&in_file, n - written);
            }
            break;
        }
    }

    if explicit_offset {
        unsafe {
            *(offset_ptr as *mut u64) = offset;
        }
    }
    total as u64
}

/// Read `buf.len()` bytes at `offset` from a regular-file `OpenFile` without
/// moving its cursor (the explicit-offset `sendfile` path).
fn read_regular_at(
    file: &alloc::sync::Arc<crate::arch::sync::spinlock::SpinLock<crate::fs::vfs::OpenFile>>,
    offset: usize,
    buf: &mut [u8],
) -> Result<usize, u64> {
    let mut f = file.lock();
    // BlockFile has no positioned read, so borrow its cursor briefly, use the
    // cursor-advancing VNode::read, then restore. Done before the match below
    // so the two borrows of `f.vnode` cannot overlap.
    if let crate::fs::vfs::VNode::BlockFile { cursor, .. } = &mut f.vnode {
        let saved = *cursor;
        *cursor = offset;
        let res = f.vnode.read(buf);
        if let crate::fs::vfs::VNode::BlockFile { cursor, .. } = &mut f.vnode {
            *cursor = saved;
        }
        return res;
    }
    match &mut f.vnode {
        crate::fs::vfs::VNode::FsNode { node, .. } => node.read_at(offset, buf),
        crate::fs::vfs::VNode::InitrdFile { data, .. } => {
            if offset >= data.len() {
                return Ok(0);
            }
            let n = core::cmp::min(data.len() - offset, buf.len());
            buf[..n].copy_from_slice(&data[offset..offset + n]);
            Ok(n)
        }
        _ => Err(EINVAL),
    }
}

/// Put `n` bytes back on a regular file's cursor after a short write.
fn unread_regular(
    file: &alloc::sync::Arc<crate::arch::sync::spinlock::SpinLock<crate::fs::vfs::OpenFile>>,
    n: usize,
) {
    let mut f = file.lock();
    match &mut f.vnode {
        crate::fs::vfs::VNode::FsNode { cursor, .. }
        | crate::fs::vfs::VNode::InitrdFile { cursor, .. }
        | crate::fs::vfs::VNode::BlockFile { cursor, .. } => {
            *cursor = cursor.saturating_sub(n);
        }
        _ => {}
    }
}

pub(super) fn sys_pread64(fd: usize, buf_ptr: u64, count: usize, offset: u64) -> u64 {
    if !validate_user_write_range(buf_ptr, count) {
        return EFAULT;
    }
    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return EBADF,
    };
    let file = {
        let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
        match p.fd_table.get(fd).cloned().flatten() {
            Some(f) => f,
            None => return EBADF,
        }
    };
    let file_guard = file.lock();
    match &file_guard.vnode {
        VNode::InitrdFile { data, .. } => {
            let off = offset as usize;
            if off >= data.len() {
                return 0;
            }
            let avail = data.len() - off;
            let n = core::cmp::min(avail, count);
            let user_buf = unsafe { core::slice::from_raw_parts_mut(buf_ptr as *mut u8, count) };
            user_buf[..n].copy_from_slice(&data[off..off + n]);
            n as u64
        }
        VNode::FsNode { node, .. } => {
            let user_buf = unsafe { core::slice::from_raw_parts_mut(buf_ptr as *mut u8, count) };
            match node.read_at(offset as usize, user_buf) {
                Ok(bytes) => bytes as u64,
                Err(_) => EIO,
            }
        }
        _ => EINVAL,
    }
}

pub(super) fn sys_pwrite64(fd: usize, buf_ptr: u64, count: usize, offset: u64) -> u64 {
    if !validate_user_read_range(buf_ptr, count) {
        return EFAULT;
    }
    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return EBADF,
    };
    let file = {
        let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
        match p.fd_table.get(fd).cloned().flatten() {
            Some(f) => f,
            None => return EBADF,
        }
    };
    let mut file_guard = file.lock();
    match &mut file_guard.vnode {
        VNode::FsNode { node, .. } => {
            let user_buf = unsafe { core::slice::from_raw_parts(buf_ptr as *const u8, count) };
            match node.write_at(offset as usize, user_buf) {
                Ok(bytes) => bytes as u64,
                Err(_) => EIO,
            }
        }
        _ => EINVAL,
    }
}

/// `creat(2)`: legacy open(path, O_WRONLY|O_CREAT|O_TRUNC, mode).
pub(super) fn sys_creat(path_ptr: u64, mode: u64) -> u64 {
    sys_open(path_ptr, 0x241, mode) // O_WRONLY(01) | O_CREAT(0100) | O_TRUNC(01000) octal
}

/// `mknod(2)`: legacy form of mknodat(AT_FDCWD, ...).
pub(super) fn sys_mknod(path_ptr: u64, mode: u32, dev: u64) -> u64 {
    const AT_FDCWD: i32 = -100;
    sys_mknodat(AT_FDCWD, path_ptr, mode, dev)
}

/// `lchown(2)`: like chown but without following a final symlink. Our
/// fchownat lookup follows symlinks (same limitation as sys_chown), so this
/// shares its path with AT_SYMLINK_NOFOLLOW passed through.
pub(super) fn sys_lchown(path_ptr: u64, uid: u32, gid: u32) -> u64 {
    const AT_FDCWD: i32 = -100;
    sys_fchownat(AT_FDCWD, path_ptr, uid, gid, 0x100) // AT_SYMLINK_NOFOLLOW
}

/// `fadvise64(2)` / `posix_fadvise(2)`: range advice is a performance hint
/// only; validate the fd and advice value, then succeed without acting.
pub(super) fn sys_fadvise64(fd: usize, _offset: u64, _len: u64, advice: i32) -> u64 {
    if !(0..=5).contains(&advice) {
        return EINVAL;
    }
    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return EBADF,
    };
    let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
    match p.fd_table.get(fd) {
        Some(Some(_)) => 0,
        _ => EBADF,
    }
}

/// Shared engine for preadv/pwritev(295/296) and preadv2/pwritev2(327/328).
/// `offset < 0` means "use (and advance) the file cursor", as with readv.
/// Flags: RWF_HIPRI/DSYNC/SYNC are accepted and ignored (the I/O itself is
/// performed identically; only the durability hint is dropped), RWF_NOWAIT
/// is refused with EAGAIN rather than silently blocking, RWF_APPEND on
/// writes ignores the offset and appends via the cursor.
fn sys_preadv_impl(
    fd: usize,
    iov: *const [u64; 2],
    iovcnt: u64,
    offset: i64,
    flags: u32,
    write: bool,
) -> u64 {
    const RWF_HIPRI: u32 = 0x1;
    const RWF_DSYNC: u32 = 0x2;
    const RWF_SYNC: u32 = 0x4;
    const RWF_NOWAIT: u32 = 0x8;
    const RWF_APPEND: u32 = 0x10;
    if flags & !(RWF_HIPRI | RWF_DSYNC | RWF_SYNC | RWF_NOWAIT | RWF_APPEND) != 0 {
        return EINVAL;
    }
    if flags & RWF_NOWAIT != 0 {
        return EAGAIN;
    }
    if iovcnt > 1024 {
        return EINVAL; // IOV_MAX
    }
    if !validate_user_read_range(iov as u64, (iovcnt as usize) * core::mem::size_of::<[u64; 2]>()) {
        return EFAULT;
    }
    let effective_offset = if write && flags & RWF_APPEND != 0 { -1 } else { offset };
    let mut total: u64 = 0;
    let mut pos = effective_offset;
    for i in 0..iovcnt {
        let ptr = unsafe { iov.add(i as usize) };
        let base = unsafe { (*ptr)[0] };
        let len = unsafe { (*ptr)[1] } as usize;
        if len == 0 {
            continue;
        }
        let n = if write {
            if !validate_user_read_range(base, len) {
                return if total == 0 { EFAULT } else { total };
            }
            if pos < 0 {
                // Sequential write through the cursor.
                match crate::tasks::current_thread() {
                    Some(t) => {
                        let vnode_arc = {
                            let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
                            p.fd_table.get(fd).cloned().flatten()
                        };
                        match vnode_arc {
                            Some(v) => {
                                let slice = unsafe { core::slice::from_raw_parts(base as *const u8, len) };
                                match crate::fs::vfs::OpenFile::write_file(&v, slice) {
                                    Ok(n) => n as u64,
                                    Err(e) => e,
                                }
                            }
                            None => EBADF,
                        }
                    }
                    None => EBADF,
                }
            } else {
                sys_pwrite64(fd, base, len, pos as u64)
            }
        } else {
            if !validate_user_write_range(base, len) {
                return if total == 0 { EFAULT } else { total };
            }
            if pos < 0 {
                match crate::tasks::current_thread() {
                    Some(t) => {
                        let vnode_arc = {
                            let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
                            p.fd_table.get(fd).cloned().flatten()
                        };
                        match vnode_arc {
                            Some(v) => {
                                let slice = unsafe { core::slice::from_raw_parts_mut(base as *mut u8, len) };
                                match crate::fs::vfs::OpenFile::read_file(&v, slice) {
                                    Ok(n) => n as u64,
                                    Err(e) => e,
                                }
                            }
                            None => EBADF,
                        }
                    }
                    None => EBADF,
                }
            } else {
                sys_pread64(fd, base, len, pos as u64)
            }
        };
        if (n as i64) < 0 {
            // Error return (negative errno encoded as u64).
            return if total == 0 { n } else { total };
        }
        total += n;
        if pos >= 0 {
            pos += n as i64;
        }
        if n < len as u64 {
            break; // short transfer
        }
    }
    total
}

pub(super) fn sys_preadv(fd: usize, iov: *const [u64; 2], iovcnt: u64, offset: i64) -> u64 {
    sys_preadv_impl(fd, iov, iovcnt, offset, 0, false)
}

pub(super) fn sys_pwritev(fd: usize, iov: *const [u64; 2], iovcnt: u64, offset: i64) -> u64 {
    sys_preadv_impl(fd, iov, iovcnt, offset, 0, true)
}

pub(super) fn sys_preadv2(fd: usize, iov: *const [u64; 2], iovcnt: u64, offset: i64, flags: u32) -> u64 {
    if flags & 0x10 != 0 {
        return EINVAL; // RWF_APPEND is write-only
    }
    sys_preadv_impl(fd, iov, iovcnt, offset, flags, false)
}

pub(super) fn sys_pwritev2(fd: usize, iov: *const [u64; 2], iovcnt: u64, offset: i64, flags: u32) -> u64 {
    sys_preadv_impl(fd, iov, iovcnt, offset, flags, true)
}

/// `copy_file_range(2)`: copy bytes between two files in-kernel. Regular
/// files only (both ends must be FsNodes; anything else is EXDEV, matching
/// Linux's cross-filesystem refusal). NULL offset pointers use and advance
/// the file cursors.
pub(super) fn sys_copy_file_range(
    fd_in: usize,
    off_in_ptr: u64,
    fd_out: usize,
    off_out_ptr: u64,
    len: usize,
    flags: u32,
) -> u64 {
    if flags != 0 {
        return EINVAL;
    }
    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return EBADF,
    };
    let (in_arc, out_arc) = {
        let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
        let get = |fd: usize| p.fd_table.get(fd).cloned().flatten();
        (get(fd_in), get(fd_out))
    };
    let (in_arc, out_arc) = match (in_arc, out_arc) {
        (Some(a), Some(b)) => (a, b),
        _ => return EBADF,
    };
    let read_ptr_off = |ptr: u64| -> Result<i64, u64> {
        if ptr == 0 {
            return Ok(-1);
        }
        if !validate_user_read_range(ptr, 8) {
            return Err(EFAULT);
        }
        let v = unsafe { core::ptr::read_unaligned(ptr as *const i64) };
        if v < 0 {
            return Err(EINVAL);
        }
        Ok(v)
    };
    let in_off = match read_ptr_off(off_in_ptr) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let out_off = match read_ptr_off(off_out_ptr) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let (in_node, in_cursor) = {
        let g = in_arc.lock();
        match &g.vnode {
            VNode::FsNode { node, cursor } => (node.clone(), *cursor as i64),
            _ => return EXDEV,
        }
    };
    let (out_node, out_cursor) = {
        let g = out_arc.lock();
        match &g.vnode {
            VNode::FsNode { node, cursor } => (node.clone(), *cursor as i64),
            _ => return EXDEV,
        }
    };
    let mut in_pos = if in_off >= 0 { in_off } else { in_cursor };
    let mut out_pos = if out_off >= 0 { out_off } else { out_cursor };
    if len == 0 {
        return 0;
    }
    let mut buf = alloc::vec![0u8; 8192];
    let mut total: u64 = 0;
    while (total as usize) < len {
        let chunk = core::cmp::min(8192, len - total as usize);
        let nread = match in_node.read_at(in_pos as usize, &mut buf[..chunk]) {
            Ok(n) => n,
            Err(_) => return if total == 0 { EIO } else { total },
        };
        if nread == 0 {
            break; // EOF on the source
        }
        let nwritten = match out_node.write_at(out_pos as usize, &buf[..nread]) {
            Ok(n) => n,
            Err(_) => return if total == 0 { EIO } else { total },
        };
        in_pos += nread as i64;
        out_pos += nwritten as i64;
        total += nwritten as u64;
        if nwritten < nread {
            break;
        }
    }
    if total > 0 {
        // Advance cursors for NULL-offset forms and report new positions
        // through the offset pointers for the explicit forms.
        if off_in_ptr == 0 {
            let mut g = in_arc.lock();
            if let VNode::FsNode { cursor, .. } = &mut g.vnode {
                *cursor = in_pos as usize;
            }
        } else if validate_user_write_range(off_in_ptr, 8) {
            unsafe { core::ptr::write_unaligned(off_in_ptr as *mut i64, in_pos) };
        }
        if off_out_ptr == 0 {
            let mut g = out_arc.lock();
            if let VNode::FsNode { cursor, .. } = &mut g.vnode {
                *cursor = out_pos as usize;
            }
        } else if validate_user_write_range(off_out_ptr, 8) {
            unsafe { core::ptr::write_unaligned(off_out_ptr as *mut i64, out_pos) };
        }
    }
    total
}

/// One end of a splice/tee transfer: the open file plus, for regular
/// files, its node (for positioned I/O when an offset pointer is given).
enum SpliceEnd {
    File(alloc::sync::Arc<crate::arch::sync::spinlock::SpinLock<crate::fs::vfs::OpenFile>>),
    Node(
        alloc::sync::Arc<crate::arch::sync::spinlock::SpinLock<crate::fs::vfs::OpenFile>>,
        alloc::sync::Arc<dyn crate::fs::vfs::FileNode>,
    ),
}

fn splice_resolve(fd: i32) -> Result<SpliceEnd, u64> {
    if fd < 0 {
        return Err(EBADF);
    }
    let thread = crate::tasks::current_thread().ok_or(EBADF)?;
    let file = {
        let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
        p.fd_table.get(fd as usize).cloned().flatten().ok_or(EBADF)?
    };
    let node = {
        let g = file.lock();
        match &g.vnode {
            VNode::FsNode { node, .. } => Some(node.clone()),
            _ => None,
        }
    };
    Ok(match node {
        Some(n) => SpliceEnd::Node(file, n),
        None => SpliceEnd::File(file),
    })
}

fn splice_read(end: &SpliceEnd, pos: Option<i64>, buf: &mut [u8]) -> Result<usize, u64> {
    match end {
        SpliceEnd::Node(_, node) => match pos {
            Some(p) => node.read_at(p as usize, buf),
            None => {
                let f = match end {
                    SpliceEnd::Node(f, _) => f,
                    SpliceEnd::File(f) => f,
                };
                crate::fs::vfs::OpenFile::read_file(f, buf)
            }
        },
        SpliceEnd::File(f) => {
            if pos.is_some() {
                return Err(crate::arch::x86_64::syscalls::ESPIPE);
            }
            crate::fs::vfs::OpenFile::read_file(f, buf)
        }
    }
}

fn splice_write(end: &SpliceEnd, pos: Option<i64>, buf: &[u8]) -> Result<usize, u64> {
    match end {
        SpliceEnd::Node(_, node) => match pos {
            Some(p) => node.write_at(p as usize, buf),
            None => {
                let f = match end {
                    SpliceEnd::Node(f, _) => f,
                    SpliceEnd::File(f) => f,
                };
                crate::fs::vfs::OpenFile::write_file(f, buf)
            }
        },
        SpliceEnd::File(f) => {
            if pos.is_some() {
                return Err(crate::arch::x86_64::syscalls::ESPIPE);
            }
            crate::fs::vfs::OpenFile::write_file(f, buf)
        }
    }
}

fn splice_file_arc(end: &SpliceEnd) -> &alloc::sync::Arc<crate::arch::sync::spinlock::SpinLock<crate::fs::vfs::OpenFile>> {
    match end {
        SpliceEnd::Node(f, _) => f,
        SpliceEnd::File(f) => f,
    }
}

/// Buffered byte count if `end` is a pipe read end, else None.
fn splice_pipe_len(end: &SpliceEnd) -> Option<usize> {
    let g = splice_file_arc(end).lock();
    match &g.vnode {
        VNode::Pipe { shared, end: crate::fs::vfs::PipeEnd::Read, .. } => Some(shared.lock().buffer.len()),
        _ => None,
    }
}

fn splice_advance_cursor(end: &SpliceEnd, delta: usize) {
    let mut g = splice_file_arc(end).lock();
    if let VNode::FsNode { cursor, .. } = &mut g.vnode {
        *cursor += delta;
    }
}

fn read_offset_ptr(ptr: u64) -> Result<Option<i64>, u64> {
    if ptr == 0 {
        return Ok(None);
    }
    if !validate_user_read_range(ptr, 8) {
        return Err(EFAULT);
    }
    let v = unsafe { core::ptr::read_unaligned(ptr as *const i64) };
    if v < 0 {
        return Err(EINVAL);
    }
    Ok(Some(v))
}

fn write_offset_ptr(ptr: u64, val: i64) {
    if ptr != 0 && validate_user_write_range(ptr, 8) {
        unsafe { core::ptr::write_unaligned(ptr as *mut i64, val) };
    }
}

/// `splice(2)`: move data between an fd and a pipe without copying through
/// userspace. Implemented as chunked kernel-buffer copies (the data still
/// passes through a kernel buffer, unlike Linux's pipe-buffer splicing —
/// observable semantics are the same).
pub(super) fn sys_splice(
    fd_in: i32,
    off_in_ptr: u64,
    fd_out: i32,
    off_out_ptr: u64,
    len: usize,
    flags: u32,
) -> u64 {
    const SPLICE_F_NONBLOCK: u32 = 0x2;
    const SPLICE_F_APPEND: u32 = 0x8;
    if flags & !0x1f != 0 {
        return EINVAL;
    }
    let in_end = match splice_resolve(fd_in) {
        Ok(e) => e,
        Err(e) => return e,
    };
    let out_end = match splice_resolve(fd_out) {
        Ok(e) => e,
        Err(e) => return e,
    };
    let off_in = match read_offset_ptr(off_in_ptr) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let mut off_out = match read_offset_ptr(off_out_ptr) {
        Ok(v) => v,
        Err(e) => return e,
    };
    if flags & SPLICE_F_APPEND != 0 {
        // Append ignores the supplied offset: start at EOF (regular files).
        match &out_end {
            SpliceEnd::Node(_, node) => {
                off_out = Some(node.size() as i64);
            }
            SpliceEnd::File(_) => return EINVAL,
        }
    }
    if len == 0 {
        return 0;
    }
    let nonblock = flags & SPLICE_F_NONBLOCK != 0;
    let mut in_pos = off_in;
    let mut out_pos = off_out;
    let mut total_read: usize = 0;
    let mut total_written: usize = 0;
    let mut buf = alloc::vec![0u8; 8192];
    while total_read < len {
        if nonblock {
            if let Some(0) = splice_pipe_len(&in_end) {
                if total_written == 0 {
                    return EAGAIN;
                }
                break;
            }
        }
        let want = core::cmp::min(8192, len - total_read);
        let nread = match splice_read(&in_end, in_pos, &mut buf[..want]) {
            Ok(0) => break, // EOF
            Ok(n) => n,
            Err(e) => {
                if total_written == 0 {
                    return e;
                }
                break;
            }
        };
        if let Some(p) = in_pos.as_mut() {
            *p += nread as i64;
        }
        total_read += nread;
        let mut written = 0usize;
        while written < nread {
            match splice_write(&out_end, out_pos, &buf[written..nread]) {
                Ok(0) => break,
                Ok(n) => {
                    if let Some(p) = out_pos.as_mut() {
                        *p += n as i64;
                    }
                    written += n;
                }
                Err(e) => {
                    if total_written == 0 && written == 0 {
                        return e;
                    }
                    written = nread; // stop transferring this chunk
                    break;
                }
            }
        }
        total_written += written;
        if written < nread {
            break;
        }
    }
    // Report advanced positions: explicit offset pointers get the new
    // position; NULL-offset regular files advance their fd cursor.
    if total_read > 0 {
        match in_pos {
            Some(p) => write_offset_ptr(off_in_ptr, p),
            None => {
                if matches!(in_end, SpliceEnd::Node(..)) {
                    splice_advance_cursor(&in_end, total_read);
                }
            }
        }
    }
    if total_written > 0 {
        match out_pos {
            Some(p) => write_offset_ptr(off_out_ptr, p),
            None => {
                if matches!(out_end, SpliceEnd::Node(..)) {
                    splice_advance_cursor(&out_end, total_written);
                }
            }
        }
    }
    total_written as u64
}

/// `tee(2)`: copy data from one pipe to another without consuming the
/// source. Both fds must be pipes.
pub(super) fn sys_tee(fd_in: i32, fd_out: i32, len: usize, flags: u32) -> u64 {
    const SPLICE_F_NONBLOCK: u32 = 0x2;
    if flags & !0x1f != 0 {
        return EINVAL;
    }
    let in_file = match splice_resolve(fd_in) {
        Ok(e) => splice_file_arc(&e).clone(),
        Err(e) => return e,
    };
    let out_end = match splice_resolve(fd_out) {
        Ok(e) => e,
        Err(e) => return e,
    };
    let in_shared = {
        let g = in_file.lock();
        match &g.vnode {
            VNode::Pipe { shared, end: crate::fs::vfs::PipeEnd::Read, .. } => shared.clone(),
            _ => return EINVAL,
        }
    };
    if len == 0 {
        return 0;
    }
    // Peek (blocking like read until data or writer-close).
    let peeked: alloc::vec::Vec<u8> = loop {
        let mut buf = in_shared.lock();
        if !buf.buffer.is_empty() {
            let n = core::cmp::min(len, buf.buffer.len());
            break buf.buffer.iter().take(n).copied().collect();
        }
        if alloc::sync::Arc::strong_count(&buf.write_token) == 1 {
            return 0; // no writers left and no data: EOF
        }
        let nonblock = flags & SPLICE_F_NONBLOCK != 0
            || matches!(&in_file.lock().vnode, VNode::Pipe { nonblock: true, .. });
        if nonblock {
            return EAGAIN;
        }
        drop(buf);
        crate::tasks::block_current_thread(crate::tasks::PendingBlock::PipeWait);
    };
    let mut written = 0usize;
    while written < peeked.len() {
        match splice_write(&out_end, None, &peeked[written..]) {
            Ok(0) => break,
            Ok(n) => written += n,
            Err(e) => {
                if written == 0 {
                    return e;
                }
                break;
            }
        }
    }
    written as u64
}

/// `vmsplice(2)`: splice user iovecs into a pipe.
pub(super) fn sys_vmsplice(fd: i32, iov_ptr: u64, nr_segs: i32, flags: u32) -> u64 {
    const SPLICE_F_GIFT: u32 = 0x1;
    if flags & !SPLICE_F_GIFT != 0 {
        return EINVAL;
    }
    if nr_segs < 0 || nr_segs > 1024 {
        return EINVAL;
    }
    let end = match splice_resolve(fd) {
        Ok(e) => e,
        Err(e) => return e,
    };
    // Destination must be a pipe write end.
    {
        let g = splice_file_arc(&end).lock();
        match &g.vnode {
            VNode::Pipe { end: crate::fs::vfs::PipeEnd::Write, .. } => {}
            _ => return EINVAL,
        }
    }
    if !validate_user_read_range(iov_ptr, (nr_segs as usize) * 16) {
        return EFAULT;
    }
    let mut total: usize = 0;
    for i in 0..nr_segs as usize {
        let base = unsafe { *((iov_ptr as *const u64).add(i * 2)) };
        let len = unsafe { *((iov_ptr as *const u64).add(i * 2 + 1)) } as usize;
        if len == 0 {
            continue;
        }
        if !validate_user_read_range(base, len) {
            return if total == 0 { EFAULT } else { total as u64 };
        }
        let mut off = 0usize;
        while off < len {
            let chunk = core::cmp::min(8192, len - off);
            let slice = unsafe { core::slice::from_raw_parts((base + off as u64) as *const u8, chunk) };
            match splice_write(&end, None, slice) {
                Ok(0) => break,
                Ok(n) => {
                    off += n;
                    total += n;
                }
                Err(e) => return if total == 0 { e } else { total as u64 },
            }
            if off == 0 {
                break;
            }
        }
    }
    total as u64
}

pub(super) fn sys_readlink(pathname_ptr: u64, buf_ptr: *mut u8, bufsiz: usize) -> u64 {
    let path = match read_user_cstring(pathname_ptr) {
        Some(path) => path,
        None => return EFAULT,
    };
    sys_readlinkat(AT_FDCWD, pathname_ptr, buf_ptr, bufsiz)
}

pub(super) fn sys_readlinkat(dirfd: i32, pathname_ptr: u64, buf_ptr: *mut u8, bufsiz: usize) -> u64 {
    if bufsiz == 0 {
        return EINVAL;
    }
    if !validate_user_write_range(buf_ptr as u64, bufsiz) {
        return EFAULT;
    }
    let path = match read_user_cstring(pathname_ptr) {
        Some(p) => p,
        None => return EFAULT,
    };
    let full_path = match resolve_dirfd_path(dirfd, &path) {
        Some(p) => p,
        None => return EBADF,
    };

    // Generic /proc symlink targets (cwd/root/exe/ns/...): ask the
    // procfs node itself instead of the whole-path lookup below,
    // which would resolve through the symlink to its target vnode.
    if full_path.starts_with("/proc/") {
        let rel = full_path.trim_start_matches("/proc/");
        if let Some(pf) = crate::fs::procfs::resolve_proc(rel) {
            if let Ok(target) = pf.node.read_link() {
                let bytes = target.as_bytes();
                let len = bytes.len().min(bufsiz);
                unsafe {
                    core::ptr::copy_nonoverlapping(bytes.as_ptr(), buf_ptr, len);
                }
                return len as u64;
            }
        }
    }

    let trimmed = full_path.trim_end_matches('/');
    let (parent_path, leaf) = match trimmed.rfind('/') {
        Some(idx) => {
            let p = if idx == 0 { "/" } else { &trimmed[..idx] };
            (p, &trimmed[idx + 1..])
        }
        None => ("/", trimmed),
    };
    // Resolve the leaf as an entry of its parent first: that is the only route
    // that yields the link inode itself rather than what it points at. But the
    // synthetic devtmpfs/sysfs/procfs nodes (`/dev/input`, `/dev/dri/card0`,
    // `/sys/class`, `/proc/self`, ...) are produced by the whole-path arms in
    // `fs::lookup`; they are not children of the on-disk directory that shares
    // their name, and the pseudo mount roots (`/dev`, `/sys`) resolve to empty
    // directories. Several `lookup` impls also report a miss as `Err(0)`, which
    // is not an errno at all. So when the directory-entry route misses, fall
    // back to resolving the whole path and answer from its `read_link`.
    //
    // This matters beyond tidiness: Linux answers EINVAL for "not a symlink",
    // and glibc's `realpath` treats any other errno — and a 0-length success —
    // as fatal or truncating. Returning 0/ENOENT here made `realpath` collapse
    // `/dev/input/event0` to `/dev`, so seatd refused to open the device
    // (`/dev is not a supported device type`) and libinput/DRM came up empty.
    let entry = if leaf.is_empty() {
        None
    } else {
        match crate::fs::lookup_checked(parent_path) {
            Ok(crate::fs::vfs::VNode::FsNode { node: parent_node, .. }) => {
                parent_node.lookup(leaf).ok()
            }
            Ok(_) => None,
            Err(crate::fs::LookupError::Denied) => return EACCES,
            Err(crate::fs::LookupError::NotFound) => None,
        }
    };

    let read_res = match entry {
        Some(node) => node.read_link(),
        None => match crate::fs::lookup_checked(&full_path) {
            Ok(vnode) => vnode.read_link(),
            Err(crate::fs::LookupError::Denied) => return EACCES,
            Err(crate::fs::LookupError::NotFound) => return ENOENT,
        },
    };

    match read_res {
        Ok(target) => {
            let bytes = target.as_bytes();
            let len = bytes.len().min(bufsiz);
            unsafe {
                core::ptr::copy_nonoverlapping(bytes.as_ptr(), buf_ptr, len);
            }
            crate::dprintln!("sys_readlinkat: '{}' -> '{}'", full_path, target);
            len as u64
        }
        Err(err) => {
            crate::dprintln!("sys_readlinkat: '{}' not symlink, err={}", full_path, err);
            err
        }
    }
}


pub(super) fn sys_chmod(path_ptr: u64, mode: u32) -> u64 {
    let path = match read_user_cstring(path_ptr) {
        Some(p) => p,
        None => return EFAULT,
    };
    let vnode = match crate::fs::lookup_checked(&path) {
        Ok(v) => v,
        Err(crate::fs::LookupError::Denied) => return EACCES,
        Err(_) => return ENOENT,
    };
    let creds = match crate::fs::perm::current_creds() {
        Some(c) => c,
        None => return EPERM,
    };
    match &vnode {
        VNode::FsNode { node, .. } => {
            let perms = crate::fs::perm::perms_of(node.as_ref());
            if !crate::fs::perm::check(&perms, &creds, crate::fs::perm::Access::Chmod).is_allow() {
                return EPERM;
            }
        }
        VNode::UnixSocket(_) | VNode::PtySlave(_) => {}
        _ => return EPERM,
    };
    match vnode.chmod(mode) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

/// `posix_openpt(2)` (x86-64 622).
///
/// Returns an fd for a new PTY master. The POSIX counterpart to opening
/// `/dev/ptmx`, and the one zellij uses: glibc routes `posix_openpt` straight
/// to this syscall rather than to `open(2)`. It was undispatched, so the call
/// returned ENOSYS and zellij stalled at "spawning tabs" — no panic, no error
/// message, just no panes and no `/dev/ptmx` in the log.
///
/// `ptyrun` was unaffected because it opens `/dev/ptmx` directly, which is why
/// PTYs looked healthy while zellij could not get one.
pub(super) fn sys_posix_openpt(flags: u32) -> u64 {
    // Linux rejects a master opened for writing only; O_RDWR or O_RDONLY.
    if flags & 0o3 == 0o1 {
        return EINVAL;
    }
    let (id, pty) = crate::fs::pty::alloc_pty();
    crate::fs::pty::register_master_fd(id, flags, pty)
}

/// `grantpt(2)` (x86-64 624).
///
/// Linux changes the slave's ownership to the caller and its mode to
/// `0666`-minus-umask. There is no separate owner here — everything runs as
/// uid 0 — so this is a success unless there is no such pty, which the
/// kernel cannot know from the arguments alone. Accepted as a no-op.
pub(super) fn sys_grantpt(_fd: u32) -> u64 {
    0
}

/// `unlockpt(2)` (x86-64 625).
///
/// Unlocks the slave so it can be opened. The unlock state lives on the pair
/// (`PtyPair::locked`), and clearing it here is what lets `/dev/pts/<n>` be
/// opened by the next step.
pub(super) fn sys_unlockpt(fd: u32) -> u64 {
    crate::fs::pty::unlock_master(fd)
}

/// `ptsname_r(2)` (x86-64 626).
///
/// Writes the slave's path into `buf` and returns its length, or the number of
/// bytes that *would* be needed if the buffer is too small (`ERANGE`).
/// `ptsname(2)` (627) is the non-reentrant wrapper in libc.
///
/// NOTE: glibc's `ptsname_r` does not issue this syscall. It composes the path
/// itself from `ioctl(TIOCGPTN)`, which is already handled — so on this kernel
/// this arm is reachable only from a caller that issues 626 directly. It is
/// kept because the number is part of the ABI and a program is entitled to call
/// it, but the route a real glibc program takes is `TIOCGPTN`.
pub(super) fn sys_ptsname_r(fd: u32, buf: u64, buflen: usize) -> u64 {
    let Some(id) = crate::fs::pty::master_id(fd) else {
        return EBADF;
    };
    let path = alloc::format!("/dev/pts/{}", id);
    // Linux returns ERANGE and the required length, writing nothing.
    if buflen < path.len() {
        return crate::arch::x86_64::syscalls::ERANGE;
    }
    if !validate_user_write_range(buf, path.len()) {
        return EFAULT;
    }
    unsafe {
        core::ptr::copy_nonoverlapping(path.as_ptr(), buf as *mut u8, path.len());
    }
    path.len() as u64
}

/// `fchmodat(2)` (x86-64 268).
///
/// Linux's `chmod(2)` is `fchmodat(AT_FDCWD, path, mode)`, and Rust's
/// `fs::set_permissions` uses the same shape. This number was not in the
/// dispatcher at all, so those calls fell through to the ENOSYS default arm
/// and returned "Function not implemented" — which is what killed zellij at
/// `set_permissions` on its own temp dir, after `create_dir` had already
/// succeeded.
/// `umask(2)` (x86-64 95).
///
/// Returns the *previous* mask and installs the new one. Both halves matter:
/// the return value is how a program saves and restores a mask around a
/// temporary change, so returning 0 unconditionally would be wrong.
pub(super) fn sys_umask(new_mask: u32) -> u64 {
    // Only the permission bits are meaningful; Linux masks the argument to
    // 0o777 and ignores the rest.
    let new_mask = new_mask & 0o777;
    let proc = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return 0,
    };
    // current_thread() returns a clone, so the change must be written back.
    let t = proc;
    let old = {
        let proc_tmp = t.lock().process.clone(); let mut p = proc_tmp.lock();
        let old = p.umask;
        p.umask = new_mask;
        old
    };
    crate::tasks::set_current_thread(Some(t));
    old as u64
}

pub(super) fn sys_fchmodat(dirfd: i32, path_ptr: u64, mode: u32) -> u64 {
    const AT_FDCWD_LOCAL: i32 = -100;
    let path = match read_user_cstring(path_ptr) {
        Some(p) => p,
        None => return EFAULT,
    };
    let full_path = if dirfd == AT_FDCWD_LOCAL {
        path
    } else {
        match resolve_dirfd_path(dirfd, &path) {
            Some(p) => p,
            None => return EBADF,
        }
    };
    // Linux accepts AT_SYMLINK_NOFOLLOW (0x100) in flags, but flags is not
    // passed here; chmod on a symlink's target is the default and matches
    // plain chmod(2).
    match crate::fs::lookup(&full_path) {
        Some(vnode) => match vnode.chmod(mode) {
            Ok(()) => 0,
            Err(e) => e,
        },
        None => ENOENT,
    }
}

/// `fchownat(2)` — what glibc's `chown(2)` actually calls.
///
/// Without it `chown` fell through to the dispatcher's ENOSYS default, so no
/// program could give a file a group of its own. `(uid, gid)` of `u32::MAX`
/// means "leave unchanged", as in Linux.
pub(super) fn sys_fchownat(dirfd: i32, path_ptr: u64, uid: u32, gid: u32, _flags: u32) -> u64 {
    const AT_FDCWD_LOCAL: i32 = -100;
    let path = match read_user_cstring(path_ptr) {
        Some(p) => p,
        None => return EFAULT,
    };
    let full_path = if dirfd == AT_FDCWD_LOCAL {
        path
    } else {
        match resolve_dirfd_path(dirfd, &path) {
            Some(p) => p,
            None => return EBADF,
        }
    };
    let vnode = match crate::fs::lookup_checked(&full_path) {
        Ok(v) => v,
        Err(crate::fs::LookupError::Denied) => return EACCES,
        Err(_) => return ENOENT,
    };
    let creds = match crate::fs::perm::current_creds() {
        Some(c) => c,
        None => return EPERM,
    };
    let perms = match &vnode {
        VNode::FsNode { node, .. } => crate::fs::perm::perms_of(node.as_ref()),
        VNode::PtySlave(_) if creds.uid == 0 => {
            return match vnode.chown(uid, gid) {
                Ok(()) => 0,
                Err(e) => e,
            };
        }
        _ => return EPERM,
    };
    // Changing either id is privileged. The single exception Linux grants is a
    // *owner* changing the **group**, and only to a group it belongs to.
    let privileged = crate::fs::perm::check(&perms, &creds, crate::fs::perm::Access::Chown)
        == crate::fs::perm::Decision::Allow;
    if !privileged {
        let owner_ok = creds.uid == perms.uid;
        let uid_unchanged = uid == u32::MAX || uid == perms.uid;
        let group_ok = gid == u32::MAX || creds.in_group(gid);
        if !(owner_ok && uid_unchanged && group_ok) {
            return EPERM;
        }
    }
    let new_uid = if uid == u32::MAX { perms.uid } else { uid };
    let new_gid = if gid == u32::MAX { perms.gid } else { gid };
    match vnode.chown(new_uid, new_gid) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

pub(super) fn sys_fchmod(fd: usize, mode: u32) -> u64 {
    let t = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return EBADF,
    };
    let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
    if let Some(Some(vnode)) = p.fd_table.get(fd) {
        let f = vnode.lock(); match f.vnode.chmod(mode) {
            Ok(_) => 0,
            Err(e) => e,
        }
    } else {
        EBADF
    }
}

pub(super) fn sys_chown(path_ptr: u64, uid: u32, gid: u32) -> u64 {
    let path = match read_user_cstring(path_ptr) {
        Some(p) => p,
        None => return EFAULT,
    };
    let vnode = match crate::fs::lookup_checked(&path) {
        Ok(v) => v,
        Err(crate::fs::LookupError::Denied) => return EACCES,
        Err(_) => return ENOENT,
    };
    let creds = match crate::fs::perm::current_creds() {
        Some(c) => c,
        None => return EPERM,
    };
    let perms = match &vnode {
        VNode::FsNode { node, .. } => crate::fs::perm::perms_of(node.as_ref()),
        VNode::PtySlave(_) if creds.uid == 0 => {
            return match vnode.chown(uid, gid) {
                Ok(()) => 0,
                Err(e) => e,
            };
        }
        _ => return EPERM,
    };
    // Changing either id is privileged. The single exception Linux grants is a
    // *owner* changing the **group**, and only to a group it belongs to.
    let privileged =
        crate::fs::perm::check(&perms, &creds, crate::fs::perm::Access::Chown)
            == crate::fs::perm::Decision::Allow;
    if !privileged {
        let owner_ok = creds.uid == perms.uid;
        let uid_unchanged = uid == u32::MAX || uid == perms.uid;
        let group_ok = gid == u32::MAX || creds.in_group(gid);
        if !(owner_ok && uid_unchanged && group_ok) {
            return EPERM;
        }
    }
    let new_uid = if uid == u32::MAX { perms.uid } else { uid };
    let new_gid = if gid == u32::MAX { perms.gid } else { gid };
    match vnode.chown(new_uid, new_gid) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

pub(super) fn sys_fchown(fd: usize, uid: u32, gid: u32) -> u64 {
    let t = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return EBADF,
    };
    let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
    if let Some(Some(vnode)) = p.fd_table.get(fd) {
        let f = vnode.lock(); match f.vnode.chown(uid, gid) {
            Ok(_) => 0,
            Err(e) => e,
        }
    } else {
        EBADF
    }
}

pub(super) fn sys_rename(oldpath_ptr: u64, newpath_ptr: u64) -> u64 {
    // rename(2) is renameat2(AT_FDCWD, ..., AT_FDCWD, ..., 0): share the
    // renameat core so nr 82 gets the same-parent rename_child fallback
    // and the link/unlink file move ext4 needs. Ext4Node::rename is
    // unconditionally ENOSYS, which the old duplicated body here
    // propagated verbatim -- every ext4 rename returned -ENOSYS (the
    // Firefox nr=82 trace). Same delegation pattern as sys_mkdir.
    sys_renameat(AT_FDCWD, oldpath_ptr, AT_FDCWD, newpath_ptr)
}

pub(super) fn sys_link(oldpath_ptr: u64, newpath_ptr: u64) -> u64 {
    let oldpath = match read_user_cstring(oldpath_ptr) {
        Some(p) => p,
        None => return EFAULT,
    };
    let newpath = match read_user_cstring(newpath_ptr) {
        Some(p) => p,
        None => return EFAULT,
    };
    link_paths(&oldpath, &newpath)
}

/// linkat(2): dirfd-relative hardlink (io_uring LINKAT + syscall 265).
/// AT_SYMLINK_FOLLOW is accepted and ignored (we link the resolved node,
/// matching sys_link's existing follow behaviour).
pub(super) fn sys_linkat(
    olddfd: i32,
    oldpath_ptr: u64,
    newdfd: i32,
    newpath_ptr: u64,
    flags: u32,
) -> u64 {
    const AT_SYMLINK_FOLLOW: u32 = 0x400;
    if flags & !AT_SYMLINK_FOLLOW != 0 {
        return EINVAL;
    }
    let oldpath = match read_user_cstring(oldpath_ptr) {
        Some(p) => p,
        None => return EFAULT,
    };
    let newpath = match read_user_cstring(newpath_ptr) {
        Some(p) => p,
        None => return EFAULT,
    };
    let old_full = match resolve_dirfd_path(olddfd, &oldpath) {
        Some(p) => p,
        None => return EBADF,
    };
    let new_full = match resolve_dirfd_path(newdfd, &newpath) {
        Some(p) => p,
        None => return EBADF,
    };
    link_paths(&old_full, &new_full)
}

fn link_paths(oldpath: &str, newpath: &str) -> u64 {
    let creds = match crate::fs::perm::current_creds() {
        Some(c) => c,
        None => return EPERM,
    };
    // Source must exist (traversal is enforced by lookup). link() itself does
    // not read the source, so no read check on it — only its existence.
    let target_node = match crate::fs::lookup(&oldpath) {
        Some(crate::fs::vfs::VNode::FsNode { node, .. }) => node,
        _ => return ENOENT,
    };
    // The directory getting the new link needs w+x on it.
    let last_slash = newpath.rfind('/');
    let (parent_path, name) = if let Some(idx) = last_slash {
        let parent = if idx == 0 { "/" } else { &newpath[..idx] };
        (parent, &newpath[idx + 1..])
    } else {
        ("/", newpath)
    };
    let parent_node = match crate::fs::lookup_checked(parent_path) {
        Ok(crate::fs::vfs::VNode::FsNode { node, .. }) => node,
        Err(crate::fs::LookupError::Denied) => return EACCES,
        Err(_) => return ENOENT,
        _ => return ENOTDIR,
    };
    let perms = crate::fs::perm::perms_of(&*parent_node);
    if !crate::fs::perm::check(&perms, &creds, crate::fs::perm::Access::Create).is_allow() {
        return EACCES;
    }
    match parent_node.link(name, target_node) {
        Ok(_) => 0,
        Err(e) => e,
    }
}

fn do_symlink(target: &str, linkpath: &str) -> u64 {
    let creds = match crate::fs::perm::current_creds() {
        Some(c) => c,
        None => return EPERM,
    };

    let last_slash = linkpath.rfind('/');
    let (parent_path, name) = if let Some(idx) = last_slash {
        let parent = if idx == 0 { "/" } else { &linkpath[..idx] };
        (parent, &linkpath[idx + 1..])
    } else {
        ("/", linkpath)
    };

    // The directory getting the new symlink needs w+x on it.
    let parent_node = match crate::fs::lookup_checked(parent_path) {
        Ok(crate::fs::vfs::VNode::FsNode { node, .. }) => node,
        Err(crate::fs::LookupError::Denied) => return EACCES,
        Err(_) => return ENOENT,
        _ => return ENOTDIR,
    };
    let perms = crate::fs::perm::perms_of(&*parent_node);
    if !crate::fs::perm::check(&perms, &creds, crate::fs::perm::Access::Create).is_allow() {
        return EACCES;
    }
    match parent_node.symlink(name, target) {
        Ok(_) => 0,
        Err(e) => e,
    }
}

pub(super) fn sys_symlink(target_ptr: u64, linkpath_ptr: u64) -> u64 {
    let target = match read_user_cstring(target_ptr) {
        Some(p) => p,
        None => return EFAULT,
    };
    let linkpath = match read_user_cstring(linkpath_ptr) {
        Some(p) => p,
        None => return EFAULT,
    };
    do_symlink(&target, &linkpath)
}

pub(super) fn sys_ftruncate(fd: usize, length: u64) -> u64 {
    let t = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return EBADF,
    };
    let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
    if let Some(Some(vnode_arc)) = p.fd_table.get(fd) {
        let f = vnode_arc.lock();
        match f.vnode.truncate(length as usize) {
            Ok(_) => 0,
            Err(e) => e,
        }
    } else {
        EBADF
    }
}

/// fallocate(2): preallocate file space.
///
/// Modes:
///   FALLOC_FL_ALLOCATE_RANGE (0): extend the file to cover [offset, offset+len)
///     if needed (like truncate, but preserves existing data).
///   FALLOC_FL_KEEP_SIZE (1): allocate blocks without changing the file size.
///     For our non-sparse filesystems this is a no-op when the range is within
///     the current size; beyond it we cannot allocate without extending, so we
///     return success without changing size (best effort).
///   Other modes (PUNCH_HOLE, ZERO_RANGE, COLLAPSE_RANGE, INSERT_RANGE):
///     return EOPNOTSUPP — not supported by our VFS layer.
pub(super) fn sys_fallocate(fd: usize, mode: i32, offset: u64, len: u64) -> u64 {
    const FALLOC_FL_KEEP_SIZE: i32 = 0x01;
    const FALLOC_FL_PUNCH_HOLE: i32 = 0x02;
    const FALLOC_FL_COLLAPSE_RANGE: i32 = 0x08;
    const FALLOC_FL_ZERO_RANGE: i32 = 0x10;
    const FALLOC_FL_INSERT_RANGE: i32 = 0x20;

    // Only ALLOCATE_RANGE (0) and KEEP_SIZE are supported; the rest need
    // hole punching or range manipulation our VFS does not implement.
    let unsupported = FALLOC_FL_PUNCH_HOLE
        | FALLOC_FL_COLLAPSE_RANGE
        | FALLOC_FL_ZERO_RANGE
        | FALLOC_FL_INSERT_RANGE;
    if mode & unsupported != 0 {
        return EOPNOTSUPP;
    }
    if mode & !FALLOC_FL_KEEP_SIZE != 0 {
        return EOPNOTSUPP;
    }
    if len == 0 {
        return EINVAL;
    }

    let end = match offset.checked_add(len) {
        Some(v) => v,
        None => return 27u64.wrapping_neg(), // EFBIG
    };

    let t = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return EBADF,
    };
    let vnode_arc = {
        let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
        p.fd_table.get(fd).cloned().flatten()
    };
    let Some(vnode_arc) = vnode_arc else {
        return EBADF;
    };
    let cur_size = vnode_arc.lock().vnode.size() as u64;
    if end > cur_size && (mode & FALLOC_FL_KEEP_SIZE) == 0 {
        // Extend the file to cover the requested range.
        match vnode_arc.lock().vnode.truncate(end as usize) {
            Ok(()) => 0,
            Err(e) => e,
        }
    } else {
        // KEEP_SIZE, or the range is already inside the file: for our
        // non-sparse filesystems there is nothing more to do.
        0
    }
}

pub(super) fn sys_truncate(path_ptr: u64, length: u64) -> u64 {
    let path = match read_user_cstring(path_ptr) {
        Some(p) => p,
        None => return EFAULT,
    };
    if let Some(vnode) = crate::fs::lookup(&path) {
        match vnode.truncate(length as usize) {
            Ok(_) => 0,
            Err(e) => e,
        }
    } else {
        ENOENT
    }
}

/// `sync()`: flush all dirty filesystem blocks and superblocks to disk.
pub(super) fn sys_sync() -> u64 {
    crate::fs::sync_all();
    0
}

/// `fsync(fd)` / `fdatasync(fd)`: validate the fd, then flush filesystems.
/// ponytail: no per-file dirty tracking — flush everything (correct, coarse).
pub(super) fn sys_fsync(fd: usize) -> u64 {
    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return EBADF,
    };
    let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
    match p.fd_table.get(fd).cloned().flatten() {
        Some(_) => {
            drop(p);
            crate::fs::sync_all();
            0
        }
        None => EBADF,
    }
}

pub(super) fn sys_memfd_create(name_ptr: u64, flags: u32) -> u64 {
    let name = match read_user_cstring(name_ptr) {
        Some(s) => s,
        None => return EFAULT,
    };
    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return ESRCH,
    };
    let node = crate::fs::tmpfs::TmpFsNode::new_file_node();
    // Without MFD_ALLOW_SEALING (0x2) the memfd starts with
    // F_SEAL_SEAL and refuses F_ADD_SEALS (Linux semantics).
    if flags & 0x2 == 0 {
        if let Some(t) = node
            .as_any()
            .downcast_ref::<crate::fs::tmpfs::TmpFsNode>()
        {
            t.seal_unsealable();
        }
    }
    let vnode = VNode::FsNode {
        node,
        cursor: 0,
    };
    let arc_vnode = Arc::new(SpinLock::new(crate::fs::vfs::OpenFile {
        vnode,
        flags: 0x2,
        path: alloc::format!("/memfd:{}", name),
    }));

    let fd = {
        let proc_tmp = thread.lock().process.clone(); let mut p = proc_tmp.lock();
        let mut found = None;
        for (i, slot) in p.fd_table.iter_mut().enumerate() {
            if slot.is_none() {
                *slot = Some(arc_vnode.clone());
                found = Some(i as u64);
                break;
            }
        }
        match found {
            Some(i) => i,
            None => {
                p.fd_table.push(Some(arc_vnode));
                p.fd_cloexec.push(false);
                (p.fd_table.len() - 1) as u64
            }
        }
    };
    if flags & 0x1 != 0 {
        // MFD_CLOEXEC
        let proc_tmp = thread.lock().process.clone(); let mut p = proc_tmp.lock();
        if (fd as usize) < p.fd_cloexec.len() {
            p.fd_cloexec[fd as usize] = true;
        }
    }
    crate::dprintln!("sys_memfd_create: '{}' -> fd={}", name, fd);
    fd
}

// ── mount(2) / umount2(2) ────────────────────────────────────────────────────

