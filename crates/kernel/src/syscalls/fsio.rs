use super::*;
mod poll;
// Poll/select moved to fsio/poll.rs.
pub(crate) use poll::*;
mod stat;
pub use stat::*;
mod meta;
pub use meta::*;
mod mount;
pub use mount::*;
mod tty;
pub(crate) use tty::*;
use crate::fs::vfs::inotify;

pub static CONSOLE_KD_MODE: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0); // 0 = KD_TEXT, 1 = KD_GRAPHICS
pub static CONSOLE_KB_MODE: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(2); // 2 = K_UNICODE

/// Advisory byte-range locks for `fcntl(F_GETLK/F_SETLK/F_SETLKW)` and
/// the OFD variants, plus BSD `flock(2)` -- Ferrite `fs/locks.rs`
/// semantics ported onto DragOS primitives.
///
/// Design (per inode key = `LockKey`, the stable identity every `VNode`
/// kind derives in `vnode_lock_key`):
/// - POSIX locks are owned by (process, inode): any close of an fd to
///   the inode by that process drops ALL its POSIX locks on it; locks
///   are not inherited across fork (child pid differs).
/// - OFD locks are owned by the open file description (OpenFile Arc
///   identity, shared by dup/fork): released when the last reference
///   to that OFD closes. `l_pid` is reported 0 for OFD locks.
/// - BSD `flock(2)` locks are also OFD-owned, in their own table, so they
///   never conflict with POSIX/OFD byte-range locks (Linux keeps them
///   independent too).
/// - Ranges are inclusive [start, end]; unlocking/re-locking a subrange
///   splits existing ranges of the same owner (remnants survive).
/// - Blocking waits park on the broad PipeWait queue (with a periodic
///   `PipeWaitDeadline` re-check) and re-test on wake (the epoll
///   pattern); every release wakes all waiters.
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

/// No locks available (Linux `ENOLCK`): the BSD flock table is at its
/// entry cap (see `FLOCK_MAX_ENTRIES`).
const ENOLCK: u64 = (-37i64) as u64;

/// Cap on live BSD `flock(2)` entries (one per (inode, open file
/// description) pair). Linux returns `ENOLCK` when it cannot allocate a
/// lock; this kernel's allocator aborts on OOM instead, so the cap is the
/// one exhaustion case that can be reported cleanly. A conversion (same
/// OFD re-flock) never counts as a new entry.
const FLOCK_MAX_ENTRIES: usize = 4096;

/// Periodic re-check interval (milliseconds -- the unit of `TICKS`) for a
/// blocking lock wait. A wake can race the conflict check (a release
/// between the check and the park), and the broad pipe wake queue has no
/// per-lock registration to close that race; a bounded park turns a lost
/// wake into a one-second delay instead of a permanent sleep.
const LOCK_RECHECK_MS: u64 = 1000;

/// Stable identity of the inode behind a `VNode`, used as the key of both
/// lock tables (`RANGE_LOCKS` for POSIX/OFD byte ranges, `FLOCK_TABLE` for
/// BSD `flock(2)`).
///
/// `ns` namespaces the payload: two kinds of object may legitimately reuse
/// the same numeric payload (a device index 3 vs a DRM minor 3), and
/// address payloads are only unique among *live* objects. `a`/`b` carry the
/// identity within that namespace.
///
/// Two opens of the SAME underlying object must derive the SAME key -- that
/// is what makes independent opens of one pipe/socket/device conflict, as
/// Linux's inode-keyed locks do -- and different objects must differ.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct LockKey {
    ns: u16,
    a: u64,
    b: u64,
}

const fn lk(ns: u16, a: u64) -> LockKey {
    LockKey { ns, a, b: 0 }
}
const fn lk2(ns: u16, a: u64, b: u64) -> LockKey {
    LockKey { ns, a, b }
}

// LockKey namespaces.
/// An object addressed by its allocation address (Arc payload, static data,
/// or `dyn FileNode`). Unique among live objects.
const LK_PTR: u16 = 1;
/// Initrd archive file: `a` = data slice address, `b` = length.
const LK_INITRD: u16 = 2;
/// Raw block device file: `a` = first sector, `b` = size.
const LK_BLOCKFILE: u16 = 3;
/// Registered block disk/partition: `a` = disk id.
const LK_BLOCK_DEVICE: u16 = 4;
/// Namespace object: `a` = namespace kind, `b` = namespace id.
const LK_NAMESPACE: u16 = 5;
/// Synthetic directory: `a` = FNV-1a hash of its name.
const LK_DIR: u16 = 6;
/// io_uring ring: `a` = ring registry slot.
const LK_IOURING: u16 = 7;
/// Singleton/parameterised device: `a` = device class, `b` = sub-index.
const LK_DEVICE: u16 = 8;
/// DRM node: `a` = minor.
const LK_DRM: u16 = 9;
/// PTY: `a` = `PtyPair` address, `b` = 1 master / 2 slave.
const LK_PTY: u16 = 10;

// LK_DEVICE classes.
const DEV_PCSPEAKER: u64 = 1;
const DEV_DSP: u64 = 2;
const DEV_TTY: u64 = 3;
const DEV_INPUT_EVENT: u64 = 4;
const DEV_INPUT_MICE: u64 = 5;
const DEV_FB: u64 = 6;
const DEV_NULL: u64 = 7;
const DEV_RANDOM: u64 = 8;
const DEV_ZERO: u64 = 9;
const DEV_SERIAL: u64 = 10;
const DEV_SND_CONTROL: u64 = 11;
const DEV_FUSE: u64 = 12;

// LK_NAMESPACE kinds.
const NS_MOUNT: u64 = 1;
const NS_USER: u64 = 2;
const NS_PID: u64 = 3;
const NS_NET: u64 = 4;

/// POSIX/OFD byte-range lock table, keyed by inode identity.
///
/// Exhaustion divergence: this table has no ENOLCK path -- a failed `Vec`/
/// BTreeMap allocation aborts via the allocator, exactly as before. Only
/// `FLOCK_TABLE` is capped and returns ENOLCK; byte-range locks stay
/// allocation-bound because their split-on-partial-unlock behaviour makes a
/// flat entry cap an accounting problem of its own.
static RANGE_LOCKS: SpinLock<alloc::collections::BTreeMap<LockKey, alloc::vec::Vec<RangeLock>>> =
    SpinLock::new(alloc::collections::BTreeMap::new());
/// BSD `flock(2)` table, keyed by inode identity; owners are open file
/// descriptions. Capped at `FLOCK_MAX_ENTRIES` so exhaustion reports
/// ENOLCK instead of aborting.
static FLOCK_TABLE: SpinLock<alloc::collections::BTreeMap<LockKey, alloc::vec::Vec<FlockEntry>>> =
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

/// Park a lock waiter until a lock-release wake or `LOCK_RECHECK_MS`
/// elapses, whichever comes first. Never called with a lock table held
/// (AGENTS §1): the caller drops its guard before parking and re-tests its
/// condition on resume. The deadline is what bounds a lost wake.
fn lock_wait_park() {
    let now = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64;
    crate::tasks::block_current_thread(crate::tasks::PendingBlock::PipeWaitDeadline {
        deadline: now.saturating_add(LOCK_RECHECK_MS),
    });
}

fn lock_signal_pending() -> bool {
    // Mask-aware (was any-bit): a pending-but-blocked signal must not
    // EINTR a blocking F_SETLKW/flock — it stays pending (cf. poll.rs:386,
    // sound::signal_pending which already masks).
    crate::tasks::signal_ready() != 0
}

/// Set/release a byte-range lock. Blocking waits park until granted,
/// a signal arrives (EINTR), mirroring Linux F_SETLKW* semantics.
fn set_range_lock(
    inode_key: LockKey,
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
        lock_wait_park();
    }
}

/// First lock conflicting with `owner`'s prospective range lock (for
/// F_GETLK reporting), returned as (type, start, len, pid).
fn get_range_lock_conflict(
    inode_key: LockKey,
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
///
/// `file_id` is the open file description, so dup/fork shares convert the
/// same lock (Linux `flock` semantics): a same-OFD re-flock is a conversion
/// -- upgrade can block against other holders, downgrade never does.
/// Independent OFDs on the same inode conflict. Returns `ENOLCK` when a
/// *new* entry would exceed `FLOCK_MAX_ENTRIES`.
///
/// Conversion is non-atomic, exactly as Linux documents it (`flock(2)`):
/// the existing lock is dropped *before* the conflict check, so a pending
/// request by another OFD may be granted in between. Two upgraders
/// therefore cannot deadlock each other, and a conversion that fails
/// (`EWOULDBLOCK`) or is interrupted (`EINTR`) leaves this OFD unlocked.
fn do_flock_lock(inode_key: LockKey, file_id: usize, exclusive: bool, nonblock: bool) -> u64 {
    loop {
        let conflict = {
            let mut map = FLOCK_TABLE.lock();
            if let Some(list) = map.get_mut(&inode_key) {
                // Same OFD already holds the requested type: nothing to do.
                if list
                    .iter()
                    .any(|e| e.file_id == file_id && e.exclusive == exclusive)
                {
                    return 0;
                }
                // Conversion: drop the old lock first (Linux semantics).
                list.retain(|e| e.file_id != file_id);
                if list.is_empty() {
                    map.remove(&inode_key);
                }
            }
            let conflict = map
                .get(&inode_key)
                .map(|list| list.iter().any(|e| exclusive || e.exclusive))
                .unwrap_or(false);
            if !conflict {
                // Check the cap before taking the entry borrow below.
                if map.values().map(|v| v.len()).sum::<usize>() >= FLOCK_MAX_ENTRIES {
                    // Linux reports ENOLCK when it cannot allocate a lock.
                    return ENOLCK;
                }
                map.entry(inode_key).or_default().push(FlockEntry {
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
            // EWOULDBLOCK == EAGAIN (11) on x86_64 Linux.
            return EAGAIN;
        }
        if lock_signal_pending() {
            return EINTR;
        }
        lock_wait_park();
    }
}

fn flock_unlock(inode_key: LockKey, file_id: usize) {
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
pub(super) fn release_posix_on_close(pid: u64, inode_key: LockKey) {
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
    // Process-exit teardown also covers SysV SEM_UNDO: the tasks.rs exit
    // path (last thread only) calls this function as its unconditional
    // per-process hook, and undo adjustments must be applied before the
    // parent is notified -- Linux applies them in exit_sem() inside
    // do_exit() for the same reason. The set values are updated (clamped at
    // zero) and waiters woken; a removed set has already dropped its undo
    // entries in IPC_RMID.
    crate::ipc::sysv::sem_undo_exit(pid);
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
fn release_ofd_flock(file_id: usize, inode_key: LockKey) {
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

/// Address identity of an `Arc` payload (thin pointer; a fat `dyn` pointer
/// is cast through `*const ()`).
fn arc_key<T: ?Sized>(arc: &alloc::sync::Arc<T>) -> u64 {
    alloc::sync::Arc::as_ptr(arc) as *const () as u64
}

/// FNV-1a 64-bit hash (synthetic-directory identity).
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Stable inode identity for every `VNode` kind, so both lock tables work on
/// ANY inode the way Linux's inode-keyed locks do.
///
/// Deliberately total: `flock(2)` and `fcntl` locks are properties of the
/// underlying inode, not of the file type, so there is no "non-regular:
/// no-op" case. Two opens of one object agree (shared Arc/static address,
/// registry index, device class); distinct objects differ (namespace tag +
/// payload).
fn vnode_lock_key(vnode: &crate::fs::vfs::VNode) -> LockKey {
    use crate::fs::vfs::VNode;
    match vnode {
        // Real filesystem inode. `cache_id()` is the filesystem's stable
        // (fs_id, inode) identity and survives ext4's fresh-node-per-lookup;
        // nodes without one (vfat, default 0) fall back to the object address.
        VNode::FsNode { node, .. } => {
            let id = node.cache_id();
            if id != 0 {
                lk(LK_PTR, id)
            } else {
                lk(LK_PTR, arc_key(node))
            }
        }
        VNode::InitrdFile { data, .. } => lk2(LK_INITRD, data.as_ptr() as u64, data.len() as u64),
        VNode::BlockFile {
            start_sector,
            size,
            ..
        } => lk2(LK_BLOCKFILE, *start_sector, *size as u64),
        VNode::BlockDevice { disk_id, .. } => lk(LK_BLOCK_DEVICE, *disk_id),
        VNode::Namespace(kind) => match kind {
            crate::fs::ns::NamespaceKind::Mount(ns) => lk2(LK_NAMESPACE, NS_MOUNT, ns.id),
            crate::fs::ns::NamespaceKind::User(ns) => lk2(LK_NAMESPACE, NS_USER, ns.id),
            crate::fs::ns::NamespaceKind::Pid(ns) => lk2(LK_NAMESPACE, NS_PID, ns.id),
            crate::fs::ns::NamespaceKind::Net(ns) => lk2(LK_NAMESPACE, NS_NET, ns.id),
        },
        VNode::FsContext(arc) => lk(LK_PTR, arc_key(arc)),
        VNode::MountFd(arc) => lk(LK_PTR, arc_key(arc)),
        // Master and slave of one pair are distinct inodes in Linux, so the
        // side is part of the key; two opens of the same side share it.
        VNode::PtyMaster(pty) => lk2(LK_PTY, arc_key(pty), 1),
        VNode::PtySlave(pty) => lk2(LK_PTY, arc_key(pty), 2),
        // Synthetic directories have no inode of their own; the name is the
        // only identity they carry. Distinct same-named synthetic dirs would
        // share a lock domain -- advisory only, so accepted.
        VNode::Directory { name, .. } => lk(LK_DIR, fnv1a(name.as_bytes())),
        VNode::IoUring { slot } => lk(LK_IOURING, *slot as u64),
        VNode::DmaBuf(arc) => lk(LK_PTR, arc_key(arc)),
        VNode::SyncFile { fence } => lk(LK_PTR, arc_key(fence)),
        VNode::SyncObjFile { obj } => lk(LK_PTR, arc_key(obj)),
        // Both ends of one pipe share `shared`, matching the one pipe inode.
        VNode::Pipe { shared, .. } => lk(LK_PTR, arc_key(shared)),
        VNode::PcSpeakerDevice => lk2(LK_DEVICE, DEV_PCSPEAKER, 0),
        VNode::DspAudioDevice => lk2(LK_DEVICE, DEV_DSP, 0),
        VNode::TtyDevice { vt } => lk2(LK_DEVICE, DEV_TTY, *vt as u64),
        VNode::InputEventDevice { minor } => lk2(LK_DEVICE, DEV_INPUT_EVENT, *minor as u64),
        VNode::InputMiceDevice { minor } => lk2(LK_DEVICE, DEV_INPUT_MICE, *minor as u64),
        VNode::FbDevice { .. } => lk2(LK_DEVICE, DEV_FB, 0),
        // `file_id` is per-open, not inode identity -- the DRM node is the minor.
        VNode::DrmDevice { minor, .. } => lk(LK_DRM, *minor as u64),
        VNode::NullDevice => lk2(LK_DEVICE, DEV_NULL, 0),
        VNode::RandomDevice => lk2(LK_DEVICE, DEV_RANDOM, 0),
        VNode::ZeroDevice => lk2(LK_DEVICE, DEV_ZERO, 0),
        VNode::SerialDevice => lk2(LK_DEVICE, DEV_SERIAL, 0),
        VNode::SndControlDevice { card } => lk2(LK_DEVICE, DEV_SND_CONTROL, *card as u64),
        VNode::SndPcmDevice { sub } => lk(LK_PTR, arc_key(sub)),
        VNode::Epoll(arc) => lk(LK_PTR, arc_key(arc)),
        VNode::UnixSocket(arc) => lk(LK_PTR, arc_key(arc)),
        VNode::InetSocket(arc) => lk(LK_PTR, arc_key(arc)),
        VNode::UdpSocket(arc) => lk(LK_PTR, arc_key(arc)),
        VNode::EventFd(arc) => lk(LK_PTR, arc_key(arc)),
        VNode::TimerFd(arc) => lk(LK_PTR, arc_key(arc)),
        VNode::SignalFd(arc) => lk(LK_PTR, arc_key(arc)),
        VNode::SeccompListener(arc) => lk(LK_PTR, arc_key(arc)),
        VNode::Inotify(arc) => lk(LK_PTR, arc_key(arc)),
        VNode::FuseDevice => lk2(LK_DEVICE, DEV_FUSE, 0),
    }
}

/// Inode key of an fd, `None` only for an invalid fd.
fn vnode_key_of_fd(fd: usize) -> Option<LockKey> {
    let proc = crate::tasks::current_process()?;
    let open_file = {
        let p = proc.lock();
        if fd >= p.files.lock().fd_table.len() {
            return None;
        }
        p.files.lock().fd_table[fd].clone()?
    };
    let of = open_file.lock();
    Some(vnode_lock_key(&of.vnode))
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

/// Inode key + file cursor + size for byte-range locking on `fd`.
///
/// Byte-range (`fcntl`/POSIX/OFD) locks stay restricted to `FsNode` files:
/// only those carry a meaningful file offset and size for `l_whence`.
/// `flock(2)` is inode-wide and keys through `vnode_key_of_fd` directly.
fn fd_lock_info(fd: usize) -> Option<(LockKey, i64, i64)> {
    let proc = crate::tasks::current_process()?;
    let open_file = {
        let p = proc.lock();
        if fd >= p.files.lock().fd_table.len() {
            return None;
        }
        p.files.lock().fd_table[fd].clone()?
    };
    let of = open_file.lock();
    let crate::fs::vfs::VNode::FsNode { node, cursor } = &of.vnode else {
        return None;
    };
    Some((vnode_lock_key(&of.vnode), *cursor as i64, node.stat().st_size))
}

/// Open-file-description identity of `fd` (OpenFile Arc address):
/// stable across dup/fork shares, which is exactly OFD ownership.
fn ofd_id_of_fd(fd: usize) -> Option<usize> {
    let proc = crate::tasks::current_process()?;
    let open_file = {
        let p = proc.lock();
        if fd >= p.files.lock().fd_table.len() {
            return None;
        }
        p.files.lock().fd_table[fd].clone()?
    };
    Some(alloc::sync::Arc::as_ptr(&open_file) as *const () as usize)
}

/// Inode lock key of an open file (for close-time lock release).
pub(super) fn inode_key_of_openfile(
    v: &alloc::sync::Arc<SpinLock<crate::fs::vfs::OpenFile>>,
) -> Option<LockKey> {
    let of = v.lock();
    Some(vnode_lock_key(&of.vnode))
}

/// Release OFD/flock locks when `v` was the last reference to its open
/// file description (exit-path helper; close path does it inline).
pub(crate) fn release_ofd_flock_for_openfile(
    v: &alloc::sync::Arc<SpinLock<crate::fs::vfs::OpenFile>>,
    kind: &crate::fs::vfs::VNode,
) {
    if alloc::sync::Arc::strong_count(v) == 1 {
        let key = vnode_lock_key(kind);
        release_ofd_flock(alloc::sync::Arc::as_ptr(v) as *const () as usize, key);
        // Exit-path counterpart of the `VNode::DrmDevice` arm in
        // `release_open_file`: the process-exit fd teardown (tasks.rs:2351)
        // calls this helper under the same last-reference guard (dup/fork
        // shares keep count > 1), and it does not go through
        // `release_open_file`. Without this, a DRM file's syncobj handle
        // table (and every object only it references) leaks at process exit.
        if let crate::fs::vfs::VNode::DrmDevice { file_id, .. } = kind {
            crate::drivers::drm::syncobj::release_file(*file_id);
        }
        // Last close of a bound AF_UNIX socket: release its address. The
        // dentry cache may pin the SockInner past the fd, so the LISTENERS
        // entry is removed here rather than waiting for SockInner::drop.
        if let crate::fs::vfs::VNode::UnixSocket(s) = kind {
            crate::syscalls::net::unix_socket_closed(s);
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

/// Linux user-copy semantics: the leading run of writable bytes in
/// `[ptr, ptr+len)`. Validates page by page (demand-faulting where the fault
/// path allows), stopping at the first page that cannot be made writable.
/// `None` when not even the first byte is writable (EFAULT). A caller that
/// copies only `n` bytes must NOT fail just because a later page is bad:
/// Linux faults per touched page and returns a short count.
///
/// `pub(super)` so net.rs can reuse the same semantics instead of carrying
/// its own copy.
pub(super) fn writable_prefix(ptr: u64, len: usize) -> Option<usize> {
    if len == 0 {
        return Some(0);
    }
    if !crate::memory::space::validate_user_write_range(ptr, 1) {
        return None;
    }
    let end = ptr + len as u64;
    let mut cur = ptr;
    while cur < end {
        let page_end = (cur & !(PAGE_SIZE - 1)) + PAGE_SIZE;
        let chunk_end = end.min(page_end);
        let chunk = (chunk_end - cur) as usize;
        if !crate::memory::space::validate_user_write_range(cur, chunk) {
            break;
        }
        cur = chunk_end;
    }
    Some((cur - ptr) as usize)
}

/// Read-side twin of [`writable_prefix`] for source buffers.
pub(super) fn readable_prefix(ptr: u64, len: usize) -> Option<usize> {
    if len == 0 {
        return Some(0);
    }
    if !crate::memory::space::validate_user_read_range(ptr, 1) {
        return None;
    }
    let end = ptr + len as u64;
    let mut cur = ptr;
    while cur < end {
        let page_end = (cur & !(PAGE_SIZE - 1)) + PAGE_SIZE;
        let chunk_end = end.min(page_end);
        let chunk = (chunk_end - cur) as usize;
        if !crate::memory::space::validate_user_read_range(cur, chunk) {
            break;
        }
        cur = chunk_end;
    }
    Some((cur - ptr) as usize)
}

/// Linux `copy_to_user` for one buffer: copy the writable prefix of `src`
/// (capped to `limit`) and return the byte count copied. A short return means
/// the copy faulted; the caller decides between EFAULT (readlink/getsockname
/// shape, where Linux returns EFAULT even after a partial copy) and a short
/// count (read/write shape).
fn copy_to_user_prefix(dst: u64, src: &[u8], limit: usize) -> usize {
    let len = src.len().min(limit);
    let prefix = writable_prefix(dst, len).unwrap_or(0);
    if prefix > 0 {
        // SAFETY: writable_prefix validated [dst, dst+prefix) as writable user
        // memory, and src holds at least len >= prefix bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(src.as_ptr(), dst as *mut u8, prefix);
        }
    }
    prefix
}

pub(super) fn sys_read(fd: usize, buf_ptr: *mut u8, count: usize) -> u64 {
    // Short-read semantics: clamp to the writable prefix instead of
    // rejecting the whole read when a tail page is not backed (Mesa's
    // drirc read hit exactly this and got EFAULT).
    let count = match writable_prefix(buf_ptr as u64, count) {
        Some(n) => n,
        None => return EFAULT,
    };
    let slice = unsafe { core::slice::from_raw_parts_mut(buf_ptr, count) };

    let proc = match crate::tasks::current_process() {
        Some(p) => p,
        None => return EBADF,
    };
    let vnode_opt = {
        let p = proc.lock();
        p.files.lock().fd_table.get(fd).cloned().flatten()
    };

    if let Some(vnode_arc) = vnode_opt {
        match crate::fs::vfs::OpenFile::read_file(&vnode_arc, slice) {
            Ok(n) => n as u64,
            Err(e) => e,
        }
    } else if fd == 0 && {
        let p = proc.lock();
        p.files.lock().fd_table.first().cloned().flatten().is_none()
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
    // Short-write semantics: clamp to the readable prefix (Linux copies
    // what it can and returns that count).
    let count = match readable_prefix(buf_ptr as u64, count) {
        Some(n) => n,
        None => return EFAULT,
    };

    let slice = unsafe { core::slice::from_raw_parts(buf_ptr, count) };

    let vnode_opt = {
        let proc = match crate::tasks::current_process() {
            Some(p) => p,
            None => return EBADF,
        };
        let p = proc.lock();
        if fd < p.files.lock().fd_table.len() {
            p.files.lock().fd_table[fd].clone()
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
    // lookup_checked resolves a relative path against the CWD, so the
    // stripped parent ("run/user/0") must be re-anchored at "/" -- otherwise
    // open(O_CREAT) fails EACCES whenever the process's cwd is not "/"
    // (observed: login's session, cwd /root, could not create its Wayland
    // socket in /run/user/0 while the same open worked from a cwd of /).
    let mut parent_abs = alloc::string::String::from("/");
    parent_abs.push_str(parent.trim_start_matches('/'));
    let parent_node = match crate::fs::lookup_checked(&parent_abs) {
        Ok(crate::fs::vfs::VNode::FsNode { node, .. }) => node,
        Err(crate::fs::LookupError::Denied) => return EACCES,
        Err(crate::fs::LookupError::Loop) => return ELOOP,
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

/// The final component of `path` as a directory entry of its parent,
/// without following a symlink there.
///
/// `lookup_checked` resolves symlinks at every position, final included.
/// Callers that must distinguish "the link itself" (`O_NOFOLLOW`,
/// `AT_SYMLINK_NOFOLLOW`, `linkat` without `AT_SYMLINK_FOLLOW`) need the
/// entry node instead. Parent resolution stays the normal one: earlier
/// components follow, exactly as on Linux.
///
/// `None` when the path names the root, or when the entry cannot be reached
/// this way (synthetic nodes such as `/dev/input/event0` are produced only
/// by the whole-path lookup arms); callers then fall back to the resolving
/// lookup, the same policy `sys_readlinkat` documents.
fn lookup_final_entry(path: &str) -> Option<alloc::sync::Arc<dyn crate::fs::vfs::FileNode>> {
    // Same base as `lookup`: relative paths against the process cwd. The
    // parent is then re-resolved through `lookup_checked`, which applies
    // the process root exactly once.
    let cwd = match crate::tasks::current_thread() {
        Some(t) => crate::tasks::thread_process(&t).lock().cwd.clone(),
        None => alloc::string::String::from("/"),
    };
    let full_path = crate::fs::canonicalize_path(&cwd, path);
    let trimmed = full_path.trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let (parent_path, leaf) = match trimmed.rfind('/') {
        Some(0) => ("/", &trimmed[1..]),
        Some(idx) => (&trimmed[..idx], &trimmed[idx + 1..]),
        None => ("/", trimmed),
    };
    if leaf.is_empty() {
        return None;
    }
    match crate::fs::lookup_checked(parent_path) {
        Ok(crate::fs::vfs::VNode::FsNode { node, .. }) => node.lookup(leaf).ok(),
        _ => None,
    }
}

/// The current working directory as a VNode.
///
/// For `AT_EMPTY_PATH` with `AT_FDCWD`: since Linux 6.11 the "file" behind
/// AT_FDCWD is the cwd (verified on a 7.x host for fstatat, faccessat2,
/// fchownat and utimensat). The stored cwd string is used directly as a
/// namespace path -- `lookup` would re-apply the process root to an
/// absolute path.
fn cwd_vnode() -> Result<crate::fs::vfs::VNode, u64> {
    let cwd = match crate::tasks::current_thread() {
        Some(t) => crate::tasks::thread_process(&t).lock().cwd.clone(),
        None => alloc::string::String::from("/"),
    };
    crate::fs::lookup_relative_to(&cwd, ".").ok_or(ENOENT)
}

/// Stat an already-resolved vnode into `st`.
fn stat_vnode(v: &crate::fs::vfs::VNode, st: &mut Stat) -> u64 {
    stat::fill_stat_from_vnode(st as *mut Stat, v);
    0
}

/// Whether a directory entry is a symlink.
///
/// `st_mode` is the primary test (Linux `S_ISLNK`), but some filesystems'
/// `stat()` is a stub returning zeros (ext2) while their `read_link` is the
/// only type-revealing call, so a successful `read_link` also counts.
fn is_symlink_node(node: &alloc::sync::Arc<dyn crate::fs::vfs::FileNode>) -> bool {
    let mode = node.stat().st_mode;
    if mode & 0o170000 != 0 {
        // A real type: S_ISLNK is the answer, no second inode read.
        return mode & 0o170000 == 0o120000;
    }
    // No type reported at all (ext2 stub stat): read_link is the only
    // call that can still tell.
    node.read_link().is_ok()
}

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
        Err(crate::fs::LookupError::Loop) => return ELOOP,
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
            return crate::syscalls::EROFS;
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
    {
        let mut files = p.files.lock();
        for i in 0..files.fd_table.len() {
            if files.fd_table[i].is_none() {
                files.fd_table[i] = Some(arc_vnode.clone());
                files.fd_cloexec[i] = cloexec;
                return i as u64;
            }
        }
    }
    p.files.lock().fd_table.push(Some(arc_vnode));
    p.files.lock().fd_cloexec.push(cloexec);
    (p.files.lock().fd_table.len() - 1) as u64
}

pub(super) fn open_path(path: alloc::string::String, flags: u64, mode: u64) -> u64 {
    open_path_inner(path, flags, mode, false)
}

fn open_path_inner(
    path: alloc::string::String,
    flags: u64,
    _mode: u64,
    bypass_root: bool,
) -> u64 {
    const O_CREAT: u64 = 0o100;
    const O_WRONLY: u64 = 0o1;
    const O_RDWR: u64 = 0o2;
    const O_EXCL: u64 = 0o200;
    const O_TRUNC: u64 = 0o1000;
    const O_DIRECTORY: u64 = 0o200000;
    const O_CLOEXEC: u64 = 0o2000000;
    // Final component must not be a symlink (Linux open(2): ELOOP).
    const O_NOFOLLOW: u64 = 0o400000;
    // Location handle, not a data stream: see `vfs::O_PATH`.
    const O_PATH: u64 = crate::fs::vfs::O_PATH;
    let cloexec = (flags & O_CLOEXEC) != 0;
    let is_path = crate::fs::vfs::is_path_flags(flags);

    // Linux build_open_flags rejects bits it does not know with EINVAL
    // instead of silently ignoring them (VALID_OPEN_FLAGS). O_SYNC is
    // __O_SYNC|O_DSYNC, O_TMPFILE is __O_TMPFILE|O_DIRECTORY.
    const VALID_OPEN_FLAGS: u64 = 0o3 // access mode
        | 0o100 // O_CREAT
        | 0o200 // O_EXCL
        | 0o400 // O_NOCTTY
        | 0o1000 // O_TRUNC
        | 0o2000 // O_APPEND
        | 0o4000 // O_NONBLOCK
        | 0o10000 // O_DSYNC
        | 0o20000 // O_ASYNC / FASYNC
        | 0o40000 // O_DIRECT
        | 0o100000 // O_LARGEFILE
        | 0o200000 // O_DIRECTORY
        | 0o400000 // O_NOFOLLOW
        | 0o1000000 // O_NOATIME
        | 0o2000000 // O_CLOEXEC
        | 0o4000000 // __O_SYNC
        | 0o10000000 // O_PATH
        | 0o20000000; // __O_TMPFILE
    if flags & !VALID_OPEN_FLAGS != 0 {
        return EINVAL;
    }

    let clean = path.trim_start_matches('/');
    if clean.is_empty() && path != "/" {
        return ENOENT;
    }

    // The caller's identity, fetched once: the access check below and, in the
    // create branch, the parent-directory write check, both need it.
    let creds = crate::fs::perm::current_creds();

    // Linux build_open_flags for O_PATH: every flag except O_DIRECTORY and
    // O_NOFOLLOW is dropped (O_CLOEXEC is an fd flag, kept in `cloexec`).
    // This is what makes O_PATH|O_TRUNC not truncate, O_PATH|O_CREAT not
    // create, O_PATH|O_WRONLY skip the write-intent checks, and O_PATH|
    // O_EXCL not report EEXIST -- matching open(2)'s "flag bits other than
    // O_CLOEXEC, O_DIRECTORY, and O_NOFOLLOW are ignored". O_TMPFILE is
    // dropped too: Linux opens the directory O_PATH (verified: F_GETFL is
    // O_PATH|O_DIRECTORY, read is EBADF), so this mask must run before the
    // O_TMPFILE branch.
    let flags = if is_path {
        flags & (O_PATH | O_DIRECTORY | O_NOFOLLOW)
    } else {
        flags
    };

    // O_TMPFILE (__O_TMPFILE bit 0x400000; O_TMPFILE also sets
    // O_DIRECTORY): create an unnamed inode in the directory instead of
    // opening it. Without this branch the directory itself was handed
    // out as a regular fd, and the first mmap/write on it faulted
    // unresolvably (mfbt TemporaryFile, used by Firefox's
    // SharedStringMap builder, hits exactly this).
    if flags & 0x400000 != 0 {
        if let Err(e) = crate::syscalls::landlock::check_current_path_access(
            &path,
            crate::syscalls::landlock::LANDLOCK_ACCESS_FS_MAKE_REG,
        ) {
            return e;
        }
        return open_tmpfile_fd(&path, flags, _mode, &creds, cloexec);
    }

    // O_NOFOLLOW applies to the final component only: earlier components
    // still follow (Linux open(2)). A trailing slash makes the last
    // component a directory lookup, which follows the link (verified on
    // Linux: open("link-to-dir/", O_NOFOLLOW) succeeds), so only a path
    // without one can name a symlink here.
    //
    // With O_PATH the open succeeds and returns a handle to the link
    // itself; otherwise it is ELOOP. `lookup_checked` below resolves the
    // whole path, final link included, so the entry has to be inspected in
    // its parent first.
    let nofollow_link = if (flags & O_NOFOLLOW) != 0 && !path.ends_with('/') {
        lookup_final_entry(&path).filter(is_symlink_node)
    } else {
        None
    };
    if nofollow_link.is_some() && !is_path {
        return ELOOP;
    }

    let vnode = if let Some(link) = nofollow_link {
        // O_PATH|O_NOFOLLOW on a symlink: Linux returns a descriptor
        // referring to the link itself (open(2), O_PATH notes).
        if (flags & O_DIRECTORY) != 0 {
            return ENOTDIR;
        }
        VNode::FsNode { node: link, cursor: 0 }
    } else {
        let lookup_res = if bypass_root {
            // Relative openat(dirfd, rel) resolves against the already-open
            // directory fd's absolute path without re-applying p.root (Linux
            // path_lookupat semantics — used by Chromium's CountOpenFds after
            // DropFileSystemAccess chroots into /proc/self/fdinfo).
            crate::fs::lookup_relative_to_checked("/", &path)
        } else {
            crate::fs::lookup_checked(&path)
        };
        match lookup_res {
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
                    match p.files.lock().fd_table.get(fd).and_then(|s| s.as_ref()) {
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
                    match p.files.lock().fd_table.get(fd).and_then(|s| s.as_ref()) {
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
            //
            // O_PATH is exempt: Linux performs no permission check on the
            // file itself for it (only directory search, already done by
            // lookup), and it has no write intent to guard.
            if !is_path {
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
                                return crate::syscalls::EROFS;
                            }
                        }
                    }
                }
            }
            if let Err(e) = crate::syscalls::landlock::check_current_open(&path, &v, flags, is_path) {
                return e;
            }
            // Named-FIFO translation: replace the persistent FIFO inode with a
            // live pipe endpoint. The rendezvous IS the open (Linux), so this
            // must happen after the inode access check above and before
            // O_TRUNC (which Linux ignores on FIFOs). O_PATH never
            // rendezvouses: it returns the plain inode fd for stat-only use.
            let is_fifo = match &v {
                VNode::FsNode { node, .. } => node.is_fifo(),
                _ => false,
            };
            let v = if is_fifo && !crate::fs::vfs::is_path_flags(flags) {
                let node = match &v {
                    VNode::FsNode { node, .. } => node.clone(),
                    _ => unreachable!("is_fifo implies FsNode"),
                };
                let shared = match node.fifo_shared_pipe() {
                    Some(s) => s,
                    None => return ENODEV,
                };
                let acc = flags & 0x3;
                if acc == 3 {
                    return EINVAL; // invalid O_ACCMODE
                }
                match VNode::fifo_open_endpoint(shared, acc, (flags & 0o4000) != 0) {
                    Ok(pv) => pv,
                    Err(e) => return e,
                }
            } else {
                v
            };
            if cfg!(feature = "dsp_verbose") { crate::dprintln!("sys_open: '{}' -> OK", path); }
            // ponytail: O_TRUNC on an existing regular file empties it.
            // O_TRUNC on device nodes (/dev/null etc.) is a Linux no-op —
            // VNode::truncate errors ENOSYS there, which must not fail open.
            if (flags & O_TRUNC) != 0 {
                if let VNode::FsNode { node, .. } = &v {
                    if node.is_dir() {
                        return EISDIR;
                    }
                    // O_PATH on a FIFO keeps the inode fd (no rendezvous), and
                    // Linux ignores O_TRUNC there; a FIFO has no contents.
                    if !node.is_fifo() {
                        if v.truncate(0).is_err() {
                            return EIO;
                        }
                        // inotify: O_TRUNC on an existing file is IN_MODIFY.
                        inotify::notify_node(node, inotify::IN_MODIFY, 0, &[]);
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
        Err(crate::fs::LookupError::Loop) => return ELOOP,
        Err(crate::fs::LookupError::NotFound) => {
            if (flags & O_DIRECTORY) != 0 {
                return ENOENT;
            }
            if cfg!(feature = "dsp_verbose") { crate::dprintln!("sys_open: '{}' not found, flags={:#x}", path, flags); }
            if (flags & O_CREAT) != 0 {
                // Mount-readonly check: creating through a readonly mount is refused.
                if let Some((mnt, _)) = crate::fs::mount::resolve_mount_current(&path) {
                    if mnt.is_readonly() {
                        return crate::syscalls::EROFS;
                    }
                }
                // The directory receiving the new entry needs w+x on it.
                if let Some(creds) = creds.as_ref() {
                    if check_create_dir(&path, creds) != 0 {
                        return EACCES;
                    }
                }
                if let Err(e) = crate::syscalls::landlock::check_current_create(&path, flags) {
                    return e;
                }
                match crate::fs::create(&path, false, _mode as u32 & 0o7777) {
                    Some(v) => {
                        // inotify: O_CREAT creating a new entry is
                        // IN_CREATE on the parent directory.
                        inotify::notify_parent_of(&path, inotify::IN_CREATE, 0);
                        v
                    }
                    None => return ENOENT,
                }
            } else {
                return ENOENT;
            }
        }
        }
    };
    // Opening a locked pty slave fails EIO on Linux (the pair is still
    // in its pre-unlockpt state). O_PATH is exempt.
    if !crate::fs::vfs::is_path_flags(flags) {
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

    let _pid_dbg = p.pid;
    let mut files = p.files.lock();
    for (i, slot) in files.fd_table.iter_mut().enumerate() {
        if slot.is_none() {
            if path.contains("iou_test") {
            }
            *slot = Some(arc_vnode);
            // A reused slot can carry a stale O_CLOEXEC from an earlier fd;
            // write the caller's flag, don't inherit the old one.
            files.fd_cloexec[i] = cloexec;
            let pid = p.pid;
            drop(files);
            drop(p);
            if cfg!(feature = "dsp_verbose") { crate::dprintln!("sys_open: pid={} '{}' -> fd={}", pid, path, i); }
            return i as u64;
        }
    }
    files.fd_table.push(Some(arc_vnode));
    files.fd_cloexec.push(cloexec);
    let fd = (files.fd_table.len() - 1) as u64;
    drop(files);
    drop(p);
    if cfg!(feature = "dsp_verbose") { crate::dprintln!("sys_open: '{}' -> fd={}", path, fd); }
    fd
}

pub(crate) fn resolve_dirfd_path(dirfd: i32, path: &str) -> Option<alloc::string::String> {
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
    let slot = {
        let files_guard = p.files.lock();
        files_guard.fd_table.get(dirfd as usize)?.as_ref()?.clone()
    };
    let file = slot.lock();
    let base = file.path.clone();
    let fd_node: Option<alloc::sync::Arc<dyn crate::fs::vfs::FileNode>> = match &file.vnode {
        crate::fs::vfs::VNode::FsNode { node, .. } => Some(node.clone()),
        _ => None,
    };
    let cwd = p.cwd.clone();
    drop(file);
    drop(p);
    if base.is_empty() {
        return None;
    }
    // A relative remembered path (plain open(2) stores the path as given):
    // resolve it against the cwd. The fd's inode stays authoritative -- the
    // identity checks below verify the string still names it.
    let base = if base.starts_with('/') {
        base
    } else {
        crate::fs::canonicalize_path(&cwd, &base)
    };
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
    // TEMP-DIAG (FF fd7 open/close loop hunt): pid6 openat trace.
    let bypass_root = dirfd >= 0 && !path.starts_with('/');
    let r = open_path_inner(full_path.clone(), flags, mode, bypass_root);
    #[cfg(feature = "trace_syscalls")]
    if crate::tasks::get_current_pid() == 6 {
        static NOP: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
        if NOP.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 2000 {
            crate::dprintln!("[ffopen] path={} flags={:#x} -> {:#x}", full_path, flags, r);
        }
    }
    r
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
    // RESOLVE_NO_SYMLINKS: the final component is exempt for the
    // O_PATH|O_NOFOLLOW pair, where Linux returns a handle to the link
    // itself (verified on a 7.x host: openat2 succeeds, plain
    // O_RDONLY|O_NOFOLLOW is ELOOP).
    let opath_nofollow = crate::fs::vfs::is_path_flags(flags) && (flags & 0o400000) != 0;
    if resolve & RESOLVE_NO_SYMLINKS != 0 && openat2_has_symlink(&abs_path, opath_nofollow) {
        return ELOOP;
    }
    let r = open_path(abs_path.clone(), flags, mode);
    r
}

/// True if a component of `abs` is a symlink node. Walks parent-by-parent
/// so intermediate links are seen as links, not as their targets. With
/// `allow_final_link` the last component is not inspected (the caller
/// handles it: O_PATH|O_NOFOLLOW opens the link itself).
fn openat2_has_symlink(abs: &str, allow_final_link: bool) -> bool {
    let parts: Vec<&str> = abs.split('/').filter(|c| !c.is_empty()).collect();
    let checked = if allow_final_link {
        parts.len().saturating_sub(1)
    } else {
        parts.len()
    };
    for i in 0..checked {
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
    if crate::tasks::get_current_pid() == 4 {
        use core::sync::atomic::{AtomicU32, Ordering::Relaxed};
        static C4: AtomicU32 = AtomicU32::new(0);
        let n = C4.fetch_add(1, Relaxed);
        if n < 2000 && (38..=50).contains(&fd) {
            let tid = crate::tasks::current_thread().map(|t| t.lock().id).unwrap_or(0);
            crate::dprintln!("[cl4] n={} tid={} fd={}", n, tid, fd);
        }
    }
    // TEMP-DIAG (FF forkserver fd lifecycle): pid6 closes.
    #[cfg(feature = "trace_syscalls")]
    if crate::tasks::get_current_pid() == 6 {
        static NCL: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
        if NCL.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 120 {
            crate::dprintln!("[ffclose] fd={}", fd);
        }
    }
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
    let (vnode_arc, fd_entries, closer_pid) = {
        let mut p = proc.lock();
        let pid = p.pid;
        if fd < p.files.lock().fd_table.len() {
            let taken = p.files.lock().fd_table[fd].take();
            // Linux removes epoll interests when the watched open file
            // description is finally closed, not when a forked child closes
            // its inherited descriptor while the parent still holds the
            // same OpenFile. Only sweep epoll interests on the last ref.
            let last_ref = taken
                .as_ref()
                .map(|v| Arc::strong_count(v) == 1)
                .unwrap_or(false);
            // Collect OpenFile Arcs under process.lock() and drop it before
            // taking any OpenFile.lock() (AGENTS.md §1: prevents AB-BA with
            // release_open_file / check_fd_readiness_depth paths).
            let entries: Vec<Arc<SpinLock<crate::fs::vfs::OpenFile>>> = if last_ref {
                p.files.lock().fd_table.iter().flatten().cloned().collect()
            } else {
                Vec::new()
            };
            (taken, entries, pid)
        } else {
            (None, Vec::new(), pid)
        }
    };
    let epolls: Vec<Arc<SpinLock<crate::fs::vfs::EpollInstance>>> = fd_entries
        .into_iter()
        .filter_map(|entry| match &entry.lock().vnode {
            crate::fs::vfs::VNode::Epoll(ep) => Some(ep.clone()),
            _ => None,
        })
        .collect();
    let mut removed_hit = false;
    if let Some(v) = vnode_arc.as_ref() {
        let target_id = Arc::as_ptr(v) as usize;
        for ep in &epolls {
            let mut g = ep.lock();
            if g.interest_target.get(&(fd as i32)) == Some(&target_id) {
                g.interest_target.remove(&(fd as i32));
                g.last_reported_events.remove(&(fd as i32));
                g.last_reported_gen.remove(&(fd as i32));
                if g.interest.remove(&(fd as i32)).is_some() {
                    removed_hit = true;
                }
            }
        }
    }
    if removed_hit || (closer_pid == 4 && (38..=50).contains(&fd)) {
        crate::dprintln!("[clrm] pid={} fd={} took={} epolls={} hit={}", closer_pid, fd, vnode_arc.is_some(), epolls.len(), removed_hit);
    }

    if let Some(v) = vnode_arc {
        // TEMP-DIAG (unix channel close): log which end/fd is closing.
        #[cfg(feature = "trace_syscalls")]
        {
            let g = v.lock();
            if let crate::fs::vfs::VNode::UnixSocket(s) = &g.vnode {
                if let Some((st, end)) = crate::syscalls::net::unix_diag_tag(s) {
                    let tid = crate::tasks::current_thread().map(|t| t.lock().id).unwrap_or(0);
                    crate::dprintln!(
                        "[uxclose] pid={} tid={} fd={} st={:#x} end={}",
                        closer_pid, tid, fd, st, end
                    );
                }
            }
        }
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
    let (vnode_kind, oflags, opath) = {
        let g = v.lock();
        (g.vnode.clone(), g.flags, g.path.clone())
    };
    // Pipe EOF/EPIPE/rendezvous wake is emitted at the END of this function,
    // after the last token clone this close owns is dropped (see the note
    // there). Capture whether this is a pipe now, before `vnode_kind` moves.
    let is_pipe = matches!(vnode_kind, VNode::Pipe { .. });
    // TEMP-DIAG (gai dual-query): socket identity at last close, to place
    // the resolver's close relative to [dnsrx]/[udprx].
    if Arc::strong_count(&v) == 1 && crate::tasks::get_current_pid() <= 5 {
        static NCLS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
        if NCLS.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 300 {
            match &vnode_kind {
                VNode::UdpSocket(u) => {
                    let h = u.try_lock().map(|g| alloc::format!("{}", g.handle)).unwrap_or_default();
                    crate::dprintln!("[sockclose] udp handle={}", h);
                }
                VNode::InetSocket(i) => {
                    let (h, port) = i
                        .try_lock()
                        .map(|g| (alloc::format!("{}", g.handle), g.bound_port.unwrap_or(0)))
                        .unwrap_or_default();
                    crate::dprintln!("[sockclose] inet handle={} port={}", h, port);
                }
                _ => {}
            }
        }
    }
    // Last close of an io_uring ring fd: unregister + cancel queued
    // work (same last-close guard as the pty arm below; fork/dup
    // shares keep strong_count > 1).
    if Arc::strong_count(&v) == 1 {
        if let VNode::IoUring { slot } = vnode_kind {
            crate::syscalls::io_uring::release_ring(slot);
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
            // Last close of a DRM file: release its per-open-file syncobj
            // handle table (handles, alias entries, eventfd registrations,
            // parked waiters). dup/fork share this OpenFile, so the
            // strong_count guard gives exactly the OFD last-close semantics;
            // exported syncobj/sync_file fds keep their objects alive
            // independently through Arc.
            VNode::DrmDevice { file_id, .. } => {
                crate::drivers::drm::syncobj::release_file(*file_id);
            }
            // Last close of a bound AF_UNIX socket: release its address. The
            // dentry cache may pin the SockInner past the fd, so the
            // LISTENERS entry is removed here rather than waiting for
            // SockInner::drop.
            VNode::UnixSocket(s) => crate::syscalls::net::unix_socket_closed(s),
            _ => {}
        }
        // inotify: last close of a regular file is IN_CLOSE_WRITE when
        // opened writable (O_ACCMODE != O_RDONLY), else IN_CLOSE_NOWRITE.
        if let VNode::FsNode { node, .. } = &vnode_kind {
            let ev = if (oflags & 0o3) != 0 {
                inotify::IN_CLOSE_WRITE
            } else {
                inotify::IN_CLOSE_NOWRITE
            };
            inotify::notify_node_fallback(node, Some(&opath), ev, 0, &[]);
        }
        // OFD range locks + BSD flock locks die with the last reference
        // to this open file description (fork/dup shares keep count>1).
        let key = vnode_lock_key(&vnode_kind);
        release_ofd_flock(alloc::sync::Arc::as_ptr(&v) as *const () as usize, key);
    }
    if matches!(vnode_kind, VNode::DspAudioDevice) {
        let _ = crate::drivers::audio::vfs_node::dsp_flush();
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
    // mount open-count accounting for umount2 EBUSY.
    //
    // New-mount-API fds (fs_context / mount fd) never take part in
    // open_count accounting: they are control objects that keep their
    // target alive via Arc (Linux-like), and their remembered path is a
    // mountpoint, not an open file on that mount. Counting them would make
    // umount2 EBUSY while a mount fd exists, which the design forbids.
    if !matches!(vnode_kind, VNode::FsContext(_) | VNode::MountFd(_)) {
        crate::fs::mount::record_close(&opath);
    }
    // Pipe wake, ordered STRICTLY AFTER the last token drop.
    //
    // The peer of a closing pipe/FIFO end rechecks `strong_count` of our
    // token when it wakes. Waking while this close still held clones (the
    // `vnode_kind` copy and the `v` OpenFile Arc) let an SMP peer observe
    // the old count, re-park -- and no second wake follows the final drop,
    // so it slept forever. Dropping both first makes the count final
    // before the wake. `wake_pipe_waiters` takes SCHEDULER: do it with no
    // other lock held (AGENTS §1).
    drop(vnode_kind);
    drop(v);
    if is_pipe {
        wake_pipe_waiters();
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


/// `lseek(fd, offset, whence)`: seek the open file description behind `fd`.
///
/// fds 0-2 are ordinary descriptors: a redirected stdin seeks the file, a
/// closed one is EBADF, and a console fd gets its `TtyDevice` vnode's answer.
/// The old `fd > 2` gate made every `lseek(0)` on a redirected stdin fail.
pub(super) fn sys_lseek(fd: usize, offset: isize, whence: usize) -> u64 {
    let vnode_opt = {
        let proc = match crate::tasks::current_process() {
            Some(p) => p,
            None => return EBADF,
        };
        let p = proc.lock();
        p.files.lock().fd_table.get(fd).cloned().flatten()
    };

    match vnode_opt {
        Some(vnode_arc) => {
            let mut open_file = vnode_arc.lock();
            // O_PATH handles are not seekable (Linux lseek EBADF).
            if open_file.is_path_handle() {
                return EBADF;
            }
            open_file.vnode.lseek(offset, whence) as u64
        }
        None => EBADF,
    }
}

/// The open flags of `fd`, or `None` when it is not open.
///
/// Used to gate fds that Linux refuses on O_PATH handles (flock, ...). The
/// fd table is the only source; no fd-number special case.
fn fd_open_flags(fd: usize) -> Option<u64> {
    let thread = crate::tasks::current_thread()?;
    let file = {
        let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
        p.files.lock().fd_table.get(fd).cloned().flatten()
    };
    file.map(|f| f.lock().flags)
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
            token2: None,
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
            token2: None,
        },
        flags: 0,
        path: alloc::string::String::from("pipe:[write]"),
    }));

    let t = crate::tasks::current_thread().expect("sys_pipe2: no current thread");
    let (fd0, fd1) = {
        let proc_tmp = t.lock().process.clone(); let mut p = proc_tmp.lock();

        let mut fd0 = None;
        let mut fd1 = None;
        let fd_len = p.files.lock().fd_table.len();
        {
            let mut files = p.files.lock();
            for i in 0..fd_len {
                if files.fd_table[i].is_none() {
                    if fd0.is_none() {
                        fd0 = Some(i);
                        files.fd_table[i] = Some(read_arc.clone());
                        files.fd_cloexec[i] = cloexec;
                    } else {
                        fd1 = Some(i);
                        files.fd_table[i] = Some(write_arc.clone());
                        files.fd_cloexec[i] = cloexec;
                        break;
                    }
                }
            }
        }

        if fd0.is_none() {
            p.files.lock().fd_table.push(Some(read_arc.clone()));
            p.files.lock().fd_cloexec.push(cloexec);
            fd0 = Some(p.files.lock().fd_table.len() - 1);
        }
        if fd1.is_none() {
            p.files.lock().fd_table.push(Some(write_arc));
            p.files.lock().fd_cloexec.push(cloexec);
            fd1 = Some(p.files.lock().fd_table.len() - 1);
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

        if oldfd >= p.files.lock().fd_table.len() || p.files.lock().fd_table[oldfd].is_none() {
            EBADF
        } else {
            let vnode = p.files.lock().fd_table[oldfd].clone();
            let mut result = None;
            let fd_len = p.files.lock().fd_table.len();
            {
                let mut files = p.files.lock();
                for i in 0..fd_len {
                    if files.fd_table[i].is_none() {
                        files.fd_table[i] = vnode.clone();
                        // Linux dup(2): "the close-on-exec flag for the new
                        // descriptor is off". A reused slot may still carry the
                        // previous occupant's FD_CLOEXEC.
                        files.fd_cloexec[i] = false;
                        result = Some(i as u64);
                        break;
                    }
                }
            }
            if let Some(r) = result {
                r
            } else {
                p.files.lock().fd_table.push(vnode);
                p.files.lock().fd_cloexec.push(false);
                (p.files.lock().fd_table.len() - 1) as u64
            }
        }
    };
    crate::tasks::set_current_thread(Some(t));
    result
}

pub(super) fn sys_fcntl(fd: usize, cmd: u64, arg: u64) -> u64 {
    const O_NONBLOCK: u64 = 0x800;
    // The only file-status bits F_SETFL may change (Linux SETFL_MASK,
    // fcntl(2)): O_APPEND | O_ASYNC | O_DIRECT | O_NOATIME | O_NONBLOCK.
    const O_APPEND: u64 = 0o2000;
    const O_ASYNC: u64 = 0o20000;
    const O_DIRECT: u64 = 0o40000;
    const O_NOATIME: u64 = 0o1000000;
    const SETFL_MASK: u64 = O_APPEND | O_ASYNC | O_DIRECT | O_NOATIME | O_NONBLOCK;
    // TEMP-DIAG: which fcntl cmds hit sockets.
    if cfg!(feature = "dsp_verbose") { crate::dprintln!("[fcntl-tmp] pid={} fd={} cmd={} arg={:#x}", crate::tasks::current_thread().map(|t| crate::tasks::thread_process(&t).lock().pid).unwrap_or(0), fd, cmd, arg); }

    match cmd {
        0 | 1030 => {
            // F_DUPFD (0) / F_DUPFD_CLOEXEC (1030): lowest free fd >= arg.
            // Linux dup(2): F_DUPFD leaves FD_CLOEXEC off on the new fd;
            // F_DUPFD_CLOEXEC sets it. Both must overwrite whatever flag the
            // reused slot carried.
            if (arg as i64) < 0 {
                return EINVAL; // Linux: negative arg is EINVAL
            }
            let min_fd = arg as usize;
            let cloexec = cmd == 1030;
            let t = crate::tasks::current_thread().expect("sys_fcntl: no current thread");
            let result = {
                let proc_tmp = t.lock().process.clone(); let mut p = proc_tmp.lock();
                if fd >= p.files.lock().fd_table.len() || p.files.lock().fd_table[fd].is_none() {
                    EBADF
                } else {
                    let vnode = p.files.lock().fd_table[fd].clone();
                    let mut i = min_fd.max(3);
                    while i < p.files.lock().fd_table.len() {
                        if p.files.lock().fd_table[i].is_none() {
                            break;
                        }
                        i += 1;
                    }
                    if i >= p.files.lock().fd_table.len() {
                        p.files.lock().fd_table.push(vnode);
                        p.files.lock().fd_cloexec.push(cloexec);
                        (p.files.lock().fd_table.len() - 1) as u64
                    } else {
                        p.files.lock().fd_table[i] = vnode;
                        p.files.lock().fd_cloexec[i] = cloexec;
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
                if fd >= p.files.lock().fd_table.len() || p.files.lock().fd_table[fd].is_none() {
                    EBADF
                } else {
                    if p.files.lock().fd_cloexec.get(fd).copied().unwrap_or(false) {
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
                if fd >= p.files.lock().fd_table.len() || p.files.lock().fd_table[fd].is_none() {
                    EBADF
                } else {
                    if fd < p.files.lock().fd_cloexec.len() {
                        p.files.lock().fd_cloexec[fd] = (arg & 1) != 0;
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
            let fd0_slot_empty = fd == 0 && p.files.lock().fd_table.first().cloned().flatten().is_none();
            if fd0_slot_empty {
                let mut flags = 0o2; // O_RDWR
                if p.files.lock().stdin_nonblock {
                    flags |= O_NONBLOCK;
                }
                return flags;
            }
            if fd < p.files.lock().fd_table.len() {
                if let Some(v) = &p.files.lock().fd_table[fd] {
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
                let fd0_slot_empty = fd == 0 && p.files.lock().fd_table.first().cloned().flatten().is_none();
                if fd0_slot_empty {
                    p.files.lock().stdin_nonblock = nonblock;
                    0
                } else if fd < p.files.lock().fd_table.len() {
                    if let Some(v) = &p.files.lock().fd_table[fd] {
                        let mut of = v.lock();
                        // Linux fcntl(2) F_SETFL: only O_APPEND, O_ASYNC,
                        // O_DIRECT, O_NOATIME and O_NONBLOCK are changeable.
                        // The access mode and every other status bit are
                        // preserved -- a wholesale `of.flags = arg` rewrote
                        // O_RDWR to O_RDONLY and cleared O_APPEND.
                        of.flags = (of.flags & !SETFL_MASK) | (arg & SETFL_MASK);
                        if let VNode::Pipe { nonblock: nb, .. } = &mut of.vnode {
                            *nb = nonblock;
                        }
                        if let VNode::Inotify(state) = &of.vnode {
                            state.lock().nonblock = nonblock;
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
                if fd < p.files.lock().fd_table.len() && p.files.lock().fd_table[fd].is_some() {
                    0
                } else {
                    EBADF
                }
            };
            crate::tasks::set_current_thread(Some(t));
            result
        }
        // F_GETOWN (9): report the SIGIO recipient. No owner is tracked
        // (see F_SETOWN above), so 0 for a valid fd -- but a closed fd is
        // EBADF, exactly like F_SETOWN, never a fake 0.
        9 => {
            let t = crate::tasks::current_thread().expect("sys_fcntl: no current thread");
            let result = {
                let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
                if fd < p.files.lock().fd_table.len() && p.files.lock().fd_table[fd].is_some() {
                    0
                } else {
                    EBADF
                }
            };
            crate::tasks::set_current_thread(Some(t));
            result
        }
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
                if fd < p.files.lock().fd_table.len() {
                    p.files.lock().fd_table[fd].clone()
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
                if fd < p.files.lock().fd_table.len() {
                    p.files.lock().fd_table[fd].clone()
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
        // F_SETPIPE_SZ (1031) / F_GETPIPE_SZ (1032). Only pipe inodes have
        // these; any other fd is EBADF (Linux pipe_fcntl). Resolve the fd
        // under process.lock(), clone the OpenFile Arc out, drop the guards,
        // and only then take the pipe lock -- never hold process.lock()
        // across the PipeBuffer lock (AGENTS §1 innermost rule), and no
        // scrutinee-temporary guards (§16.12).
        1031 | 1032 => {
            let thread = match crate::tasks::current_thread() {
                Some(t) => t,
                None => return ESRCH,
            };
            let file = {
                let proc_tmp = thread.lock().process.clone();
                let p = proc_tmp.lock();
                if fd < p.files.lock().fd_table.len() {
                    p.files.lock().fd_table[fd].clone()
                } else {
                    None
                }
            };
            let Some(arc) = file else { return EBADF };
            let shared = {
                let of = arc.lock();
                match &of.vnode {
                    VNode::Pipe { shared, .. } => shared.clone(),
                    _ => return EBADF,
                }
            };
            if cmd == 1032 {
                let cap = shared.lock().capacity;
                cap as u64
            } else {
                // Bind the result FIRST: matching on `shared.lock().set_cap(..)`
                // would keep the PipeBuffer guard alive for the whole match
                // (scrutinee temporary, AGENTS §16.12) and the wake below
                // takes SCHEDULER while holding it.
                let r = shared.lock().set_cap(arg as usize);
                match r {
                    Ok(n) => {
                        // Growth may unblock writers parked on a full pipe;
                        // wake with the pipe lock dropped.
                        crate::tasks::wake_pipe_waiters();
                        n as u64
                    }
                    Err(e) => e,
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
    // TEMP-DIAG (FF profile-lock hunt): pid6 lock attempts.
    #[cfg(feature = "trace_syscalls")]
    if crate::tasks::get_current_pid() == 6 {
        static NLK: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
        if NLK.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 100 {
            crate::dprintln!(
                "[fflock] setlk fd={} ofd={} blocking={} type={} start={} end={}",
                fd, ofd, blocking, req.l_type, start, end
            );
        }
    }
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
    // O_PATH handles cannot be locked (Linux flock EBADF).
    if fd_open_flags(fd).map_or(false, crate::fs::vfs::is_path_flags) {
        return EBADF;
    }
    // The open file description is the lock owner (shared by dup/fork and
    // released at its last close); the vnode key is the underlying inode.
    // Both are required for a valid fd -- there is no non-regular no-op:
    // every VNode kind has an inode identity (see `vnode_lock_key`).
    let file_id = match ofd_id_of_fd(fd) {
        Some(id) => id,
        None => return EBADF,
    };
    let key = match vnode_key_of_fd(fd) {
        Some(k) => k,
        None => return EBADF,
    };
    if mode == LOCK_UN {
        flock_unlock(key, file_id);
        return 0;
    }
    do_flock_lock(key, file_id, mode == LOCK_EX, op & LOCK_NB != 0)
}

pub(super) fn sys_getcwd(buf: *mut u8, size: usize) -> u64 {
    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return ESRCH,
    };
    let (cwd, root) = {
        let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
        (p.cwd.clone(), p.root.clone())
    };
    // getcwd returns the path relative to the process root (chroot-aware),
    // exactly as Linux does (fs/d_path.c: `prepend_path(&pwd, &root, ..)`):
    // the root itself is "/", a descendant drops the root prefix and keeps
    // its own leading '/', and a cwd the root no longer reaches is ENOENT.
    // The old code sliced `&cwd[root.len()..]` verbatim, so a root with a
    // trailing slash (or any off-by-one) returned "home" for "/home" --
    // which is the "getcwd: cannot access parent directories" failure bash
    // reports inside a chroot.
    let rel = match cwd_relative_to_root(&cwd, &root) {
        Some(r) => r,
        None => return ENOENT,
    };
    let bytes = rel.as_bytes();
    let needed = bytes.len() + 1;
    // Linux order: ERANGE for a too-small buffer before touching it.
    if needed > size {
        return ERANGE;
    }
    // Only the path + NUL is copied, so only those bytes must be writable;
    // the old whole-`size` check EFAULTed on an unbacked tail page of a
    // large buffer that getcwd never writes.
    if writable_prefix(buf as u64, needed) != Some(needed) {
        return EFAULT;
    }
    unsafe {
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), buf, bytes.len());
        *buf.add(bytes.len()) = 0;
    }
    needed as u64
}

/// Render `cwd` (canonical absolute path) relative to the process root.
///
/// The root is itself canonical, but a trailing slash is tolerated:
/// `"/"` and `"/newroot/"` mean the same root as `"/newroot"`. Returns
/// `None` when the cwd is not under the root -- unreachable from it, which
/// is Linux getcwd's `ENOENT` (`prepend_path` reports the escape).
fn cwd_relative_to_root(cwd: &str, root: &str) -> Option<alloc::string::String> {
    // "/" trims to "", which makes the namespace root the empty prefix.
    let root = root.trim_end_matches('/');
    let cwd = cwd.trim_end_matches('/');
    if cwd == root {
        return Some(alloc::string::String::from("/"));
    }
    // Boundary-checked prefix: "/newrootX" is not under "/newroot".
    if cwd.starts_with(root) && cwd.as_bytes().get(root.len()) == Some(&b'/') {
        return Some(alloc::string::String::from(&cwd[root.len()..]));
    }
    None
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
    // `lookup`/`canonicalize_user` apply the process root to absolute paths,
    // like Linux: inside a chroot `chdir("/")` must land on the chroot root,
    // not on the host's "/". Snapshot-free: neither call holds a lock while
    // the other runs (AGENTS.md §1 makes process.lock() innermost).
    if let Some(vnode) = crate::fs::lookup(&path) {
        if vnode_is_dir(&vnode) {
            let new_cwd = crate::fs::canonicalize_user(&path);
            let proc_tmp = thread.lock().process.clone();
            let fs_parent = {
                let mut p = proc_tmp.lock();
                p.cwd = new_cwd.clone();
                p.fs_parent.clone()
            };
            if let Some(w) = fs_parent {
                if let Some(pp) = w.upgrade() {
                    pp.lock().cwd = new_cwd;
                }
            }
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
        match p.files.lock().fd_table.get(fd).and_then(|s| s.as_ref().cloned()) {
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
    // chroot requires CAP_SYS_CHROOT (Linux behavior).
    let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
    if p.cap_effective & crate::fs::perm::CAP_SYS_CHROOT == 0 {
        return EPERM;
    }
    drop(p);
    let canonical = crate::fs::canonicalize_path(&cwd, &path);
    let proc_tmp = thread.lock().process.clone();
    let fs_parent = {
        let mut p = proc_tmp.lock();
        p.root = canonical.clone();
        p.fs_parent.clone()
    };
    if let Some(w) = fs_parent {
        if let Some(pp) = w.upgrade() {
            pp.lock().root = canonical;
        }
    }
    0
}

/// 472: `fchroot(fd, flags)` -- chroot to the directory `fd` refers to.
///
/// Linux (`fs/open.c`, 7.x) checks in this order: EBADF (bad fd), EINVAL
/// (any nonzero `flags`), ENOTDIR (not a directory -- O_PATH is accepted,
/// the test is d_can_lookup), EPERM (no CAP_SYS_CHROOT), then changes the
/// root. Verified against a 7.3.6 host
/// (`artifacts/sys-wave3/probe/host_probe.c`).
pub(super) fn sys_fchroot(fd: i32, flags: u32) -> u64 {
    let (vnode, path) = match crate::fs::mount_api::fd_vnode_and_path(fd) {
        Ok(v) => v,
        Err(e) => return e,
    };
    if flags != 0 {
        return EINVAL;
    }
    if !vnode_is_dir(&vnode) {
        return ENOTDIR;
    }
    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return ESRCH,
    };
    // Same capability check as chroot(161) above: CAP_SYS_CHROOT.
    let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
    if p.cap_effective & crate::fs::perm::CAP_SYS_CHROOT == 0 {
        return EPERM;
    }
    drop(p);
    // Process.root is a path string, so the fd needs a remembered path;
    // anonymous/tmpfile descriptors have none (Linux would still succeed,
    // because it stores the path object -- documented divergence).
    if path.is_empty() {
        return ENOENT;
    }
    let canonical = crate::fs::canonicalize_user(&path);
    let proc_tmp = thread.lock().process.clone();
    let fs_parent = {
        let mut p = proc_tmp.lock();
        p.root = canonical.clone();
        p.fs_parent.clone()
    };
    if let Some(w) = fs_parent {
        if let Some(pp) = w.upgrade() {
            pp.lock().root = canonical;
        }
    }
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

/// `getdents(64)` on an initrd `Directory`: dispatch by archive format.
///
/// `dirent::list_dir_into` only understands the legacy 512-byte tar header
/// walk, so on cpio bytes it emits garbage/nothing -- `ls /` would break the
/// moment staging switches to cpio. This cpio walker lives in fsio.rs (the
/// file is owned by this unit) rather than dirent.rs.
fn list_dir_into_initrd(
    data: &[u8],
    dir_name: &str,
    cursor: usize,
    out: &mut [u8],
    is64: bool,
) -> (usize, usize) {
    if !crate::fs::tar::is_cpio(data) {
        return crate::fs::dirent::list_dir_into(data, dir_name, cursor, out, is64);
    }
    use crate::fs::dirent::{
        pack_dirent, pack_dirent64, DT_BLK, DT_CHR, DT_DIR, DT_FIFO, DT_LNK, DT_REG, DT_SOCK,
        DT_UNKNOWN,
    };
    use crate::fs::tar::TarKind;

    let prefix = if dir_name == "/" {
        alloc::string::String::new()
    } else {
        alloc::format!("{}/", dir_name.trim_end_matches('/'))
    };
    // Immediate children, deduped by name (first entry wins). Same cursor
    // contract as the tar walker: cursor indexes this child list.
    let mut children: alloc::vec::Vec<(alloc::string::String, u8)> = alloc::vec::Vec::new();
    for e in crate::fs::tar::parse_cpio(data) {
        let Some(rest) = e.name.strip_prefix(prefix.as_str()) else {
            continue;
        };
        if rest.is_empty() {
            continue;
        }
        let child = rest.split('/').next().unwrap_or(rest);
        if child.is_empty()
            || child == "."
            || child == ".."
            || children.iter().any(|(n, _)| n.as_str() == child)
        {
            continue;
        }
        let d_type = match e.kind {
            TarKind::Dir => DT_DIR,
            TarKind::Symlink => DT_LNK,
            TarKind::Fifo => DT_FIFO,
            TarKind::Chr => DT_CHR,
            TarKind::Blk => DT_BLK,
            TarKind::Sock => DT_SOCK,
            TarKind::Reg => DT_REG,
            TarKind::Other => DT_UNKNOWN,
        };
        children.push((alloc::string::String::from(child), d_type));
    }

    let mut written = 0usize;
    let mut new_cursor = children.len();
    for (i, (name, d_type)) in children.iter().enumerate().skip(cursor) {
        let rec = if is64 {
            pack_dirent64(&mut out[written..], i as u64, (i as i64) + 1, *d_type, name)
        } else {
            pack_dirent(&mut out[written..], i as u64, (i as i64) + 1, *d_type, name)
        };
        if rec == 0 {
            new_cursor = i;
            break;
        }
        written += rec;
    }
    (written, new_cursor)
}

fn sys_getdents_impl(fd: usize, dirp: *mut u8, count: usize, is64: bool) -> u64 {
    // Incremental fill (Linux filldir): only the writable prefix of the
    // caller's buffer is touched, so a tail page that is not backed stops the
    // walk at the last complete entry instead of EFAULTing the whole call.
    // glibc's DIR buffer is 32 KiB and its tail page is often unbacked -- the
    // old whole-range check made every readdir() fail with EFAULT.
    let prefix = match writable_prefix(dirp as u64, count) {
        Some(n) => n,
        None => return EFAULT,
    };
    // Empty slice for a zero-length prefix: dirp may be anything, and
    // from_raw_parts_mut requires a non-null aligned pointer even for len 0.
    let out: &mut [u8] = if prefix == 0 {
        &mut []
    } else {
        // SAFETY: writable_prefix validated [dirp, dirp+prefix).
        unsafe { core::slice::from_raw_parts_mut(dirp, prefix) }
    };

    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return EBADF,
    };
    let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
    let vnode = {
        let files_guard = p.files.lock();
        let slot = match files_guard.fd_table.get(fd) {
            Some(s) => s,
            None => return EBADF,
        };
        match slot.as_ref() {
            Some(v) => Arc::clone(v),
            None => return EBADF,
        }
    };
    drop(p);

    // O_PATH is a handle, not a data stream: getdents on one is EBADF
    // (Linux f_mode == 0; the fd may still be used as a *at() dirfd).
    if vnode.lock().is_path_handle() {
        return EBADF;
    }

    // ── initrd-backed Directory: extract name+cursor, drop lock, then run
    // list_dir_into_initrd (cpio or tar walker).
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
        let (written, new_cursor) =
            list_dir_into_initrd(data, &dir_name, dir_cursor, &mut *out, is64);
        if written > 0 {
            // Safe: previous lock was dropped above.
            let mut v2 = vnode.lock();
            if let crate::fs::vfs::VNode::Directory { cursor: c, .. } = &mut v2.vnode {
                *c = new_cursor;
            }
        } else if new_cursor == dir_cursor {
            // Nothing written: end-of-directory or the first record did not
            // fit. Re-walk into a probe buffer to tell them apart. Linux
            // filldir checks `reclen > count` first (EINVAL) and only then
            // faults in copy_to_user (EFAULT).
            let probe_len = if count == 0 { 512 } else { core::cmp::min(count, 8192) };
            let mut probe = alloc::vec![0u8; probe_len];
            let (n, _) = list_dir_into_initrd(data, &dir_name, dir_cursor, &mut probe, is64);
            if n > 0 {
                return if prefix < count { EFAULT } else { EINVAL };
            }
        }
        return written as u64;
    // tprintln!("getdents64: fd={} entries={} written={} new_cursor={}", fd, entries.len(), written, new_cursor);
    }

    // ── FsNode (ext2 / real filesystem / synthetic filesystems) ───────────────────
    // Clone the node and cursor out, then list with the OpenFile lock
    // dropped: the default `list_dir_types` resolves every entry, which can
    // read inodes from disk (ext4/ext2) and park on their mutexes. Holding
    // the spinlock (IRQs off) across that is the sleeping-while-atomic
    // class AGENTS §1 warns about. Cursor write-back stays brief, like
    // read_file's.
    let (node, cursor) = {
        let v = vnode.lock();
        match &v.vnode {
            crate::fs::vfs::VNode::FsNode { node, cursor } => (node.clone(), *cursor),
            _ => return ENOTDIR,
        }
    };
    let entries = match node.list_dir_types() {
        Ok(list) => list,
        Err(_) => return EIO,
    };
    #[cfg(feature = "trace_syscalls")]
    crate::dprintln!("sys_getdents64: fd={} cursor={} entries={:?}", fd, cursor, entries);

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
            if written == 0 {
                // Nothing written yet: distinguish EINVAL (record larger
                // than the buffer) from EFAULT (record fits `count` but the
                // page is not backed) by packing into a probe buffer of
                // min(count, 512) bytes -- enough for any 255-byte name.
                let probe_len = core::cmp::min(core::cmp::max(count, 1), 512);
                let mut probe = [0u8; 512];
                let fits = if is64 {
                    crate::fs::dirent::pack_dirent64(
                        &mut probe[..probe_len], i as u64, (i as i64) + 1, *d_type, name,
                    )
                } else {
                    crate::fs::dirent::pack_dirent(
                        &mut probe[..probe_len], i as u64, (i as i64) + 1, *d_type, name,
                    )
                };
                return if fits > 0 { EFAULT } else { EINVAL };
            }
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
    // IOV_MAX (Linux import_iovec): also keeps the byte-count multiplication
    // below overflow-free -- without it a wrapped length validates a tiny
    // array and the loop then dereferences iov entries past it.
    if iovcnt > 1024 {
        return EINVAL;
    }
    if !validate_user_read_range(iov as u64, (iovcnt as usize) * core::mem::size_of::<[u64; 2]>()) {
        return EFAULT;
    }

    let vnode_opt = {
        let thread = crate::tasks::current_thread().expect("sys_readv: no current thread");
        let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
        if fd < p.files.lock().fd_table.len() {
            p.files.lock().fd_table[fd].clone()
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
                // Linux iov_iter: copy what this iov can take and stop at the
                // first fault. A short prefix IS a fault, so stop after the
                // clamped copy even if it fully succeeded.
                let prefix = match writable_prefix(base as u64, len) {
                    Some(n) => n,
                    None => return if total == 0 { EFAULT } else { total },
                };
                let faulted = prefix < len;
                let len = prefix;
                let slice = unsafe { core::slice::from_raw_parts_mut(base, len) };
                match crate::fs::vfs::OpenFile::read_file(&vnode_arc, slice) {
                    Ok(n) => {
                        total += n as u64;
                        if n < len || faulted { break; } // Short read or fault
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
                let n = sys_read(fd, base, len);
                if (n as i64) < 0 {
                    return if total == 0 { n } else { total };
                }
                total += n;
                if (n as usize) < len { break; }
            }
        }
        return total;
    }
    EBADF
}

pub(super) fn sys_writev(fd: usize, iov: *const [u64; 2], iovcnt: u64) -> u64 {
    // IOV_MAX (Linux import_iovec): see sys_readv.
    if iovcnt > 1024 {
        return EINVAL;
    }
    if !validate_user_read_range(iov as u64, (iovcnt as usize) * core::mem::size_of::<[u64; 2]>()) {
        return EFAULT;
    }

    let vnode_opt = {
        let thread = crate::tasks::current_thread().expect("sys_writev: no current thread");
        let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
        if fd < p.files.lock().fd_table.len() {
            p.files.lock().fd_table[fd].clone()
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
                let prefix = match readable_prefix(base as u64, len) {
                    Some(n) => n,
                    None => return if total == 0 { EFAULT } else { total },
                };
                let faulted = prefix < len;
                let len = prefix;
                let slice = unsafe { core::slice::from_raw_parts(base, len) };
                match crate::fs::vfs::OpenFile::write_file(&vnode_arc, slice) {
                    Ok(n) => {
                        total += n as u64;
                        if n < len || faulted { break; } // Short write or fault
                    }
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
                let prefix = match readable_prefix(base as u64, len) {
                    Some(n) => n,
                    None => return if total == 0 { EFAULT } else { total },
                };
                let faulted = prefix < len;
                let slice = unsafe { core::slice::from_raw_parts(base, prefix) };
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
                total += prefix as u64;
                if faulted { break; }
            }
        }
        return total;
    }
    EBADF
}

pub(super) fn sys_dup2(oldfd: usize, newfd: usize) -> u64 {
    let t = crate::tasks::current_thread().expect("sys_dup2: no current thread");
    let (result, old_vnode) = {
        let proc_tmp = t.lock().process.clone(); let mut p = proc_tmp.lock();

        if oldfd >= p.files.lock().fd_table.len() || p.files.lock().fd_table[oldfd].is_none() {
            (EBADF, None)
        } else if oldfd == newfd {
            (newfd as u64, None)
        } else {
            let vnode = p.files.lock().fd_table[oldfd].clone();
            let mut old = None;
            if newfd >= p.files.lock().fd_table.len() {
                p.files.lock().fd_table.resize(newfd + 1, None);
                p.files.lock().fd_cloexec.resize(newfd + 1, false);
            } else {
                old = p.files.lock().fd_table[newfd].take();
            }
            p.files.lock().fd_table[newfd] = vnode;
            p.files.lock().fd_cloexec[newfd] = false;
            (newfd as u64, old)
        }
    };
    if crate::tasks::get_current_pid() == 4 {
        crate::dprintln!("[dup24] oldfd={} newfd={}", oldfd, newfd);
    }
    if let Some(v) = old_vnode {
        let vnode_kind = { v.lock().vnode.clone() };
        if matches!(vnode_kind, VNode::Pipe { .. }) {
            wake_pipe_waiters();
        }
        if matches!(vnode_kind, VNode::DspAudioDevice) {
            let _ = crate::drivers::audio::vfs_node::dsp_flush();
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
        if oldfd >= p.files.lock().fd_table.len() || p.files.lock().fd_table[oldfd].is_none() {
            (EBADF, None)
        } else {
            let vnode = p.files.lock().fd_table[oldfd].clone();
            let mut old = None;
            if newfd >= p.files.lock().fd_table.len() {
                p.files.lock().fd_table.resize(newfd + 1, None);
                p.files.lock().fd_cloexec.resize(newfd + 1, false);
            } else {
                old = p.files.lock().fd_table[newfd].take();
            }
            p.files.lock().fd_table[newfd] = vnode;
            p.files.lock().fd_cloexec[newfd] = cloexec;
            (newfd as u64, old)
        }
    };
    if crate::tasks::get_current_pid() == 4 {
        crate::dprintln!("[dup34] oldfd={} newfd={}", oldfd, newfd);
    }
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
    const AT_FDCWD_LOCAL: i32 = -100;
    const AT_SYMLINK_NOFOLLOW: u32 = 0x100;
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
        // an empty STRING requires AT_EMPTY_PATH. AT_FDCWD names the cwd
        // for both on current kernels (verified: utimensat(AT_FDCWD,
        // NULL, ...) returns 0 on a 7.x host).
        if !path_is_null && flags & AT_EMPTY_PATH == 0 {
            return ENOENT;
        }
        if dirfd == AT_FDCWD_LOCAL {
            match cwd_vnode() {
                Ok(VNode::FsNode { node, .. }) => node,
                Ok(_) => return EINVAL,
                Err(e) => return e,
            }
        } else if dirfd < 0 {
            return EBADF;
        } else {
            let thread = match crate::tasks::current_thread() {
                Some(t) => t,
                None => return EBADF,
            };
            let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
            match p.files.lock().fd_table.get(dirfd as usize).cloned().flatten() {
                Some(f) => {
                    let g = f.lock();
                    match &g.vnode {
                        VNode::FsNode { node, .. } => node.clone(),
                        _ => return EINVAL,
                    }
                }
                None => return EBADF,
            }
        }
    } else {
        let full = match resolve_dirfd_path(dirfd, &path) {
            Some(p) => p,
            None => return EBADF,
        };
        // AT_SYMLINK_NOFOLLOW updates the link's own times, not the
        // target's (utimensat(2)).
        let vnode_opt = if flags & AT_SYMLINK_NOFOLLOW != 0 {
            lookup_final_entry(&full)
        } else {
            None
        };
        match vnode_opt {
            Some(node) => node,
            None => match crate::fs::lookup_checked(&full) {
                Ok(VNode::FsNode { node, .. }) => node,
                Ok(_) => return EINVAL,
                Err(crate::fs::LookupError::Denied) => return EACCES,
                Err(crate::fs::LookupError::Loop) => return ELOOP,
                Err(_) => return ENOENT,
            },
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
        Ok(()) => {
            inotify::notify_node(&node, inotify::IN_ATTRIB, 0, &[]);
            0
        }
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

/// inotify wrapper around `renameat_full_inner`: pre-stats the source
/// for the ISDIR bit, then on success emits the cookie-paired
/// IN_MOVED_FROM/IN_MOVED_TO on both parents plus IN_MOVE_SELF on the
/// moved object. (Linux also reports IN_DELETE_SELF on an overwritten
/// destination; not emitted here.)
fn renameat_full(old_full: &str, new_full: &str, noreplace: bool) -> u64 {
    let pre_isdir = inotify::has_watches()
        && matches!(
            crate::fs::lookup_checked(old_full),
            Ok(VNode::FsNode { node, .. }) if node.is_dir()
        );
    let r = renameat_full_inner(old_full, new_full, noreplace);
    if r == 0 && old_full != new_full && inotify::has_watches() {
        let isdir_bit = if pre_isdir { inotify::IN_ISDIR } else { 0 };
        let cookie = inotify::next_cookie();
        inotify::notify_parent_of(old_full, inotify::IN_MOVED_FROM | isdir_bit, cookie);
        inotify::notify_parent_of(new_full, inotify::IN_MOVED_TO | isdir_bit, cookie);
        inotify::notify_self_path(new_full, inotify::IN_MOVE_SELF | isdir_bit, 0);
    }
    r
}

/// Shared core of renameat/renameat2 operating on already-resolved paths.
/// `noreplace` (RENAME_NOREPLACE) fails EEXIST when the destination
/// exists, checked against the same lookup the rename itself uses rather
/// than a separate pre-check that could race a create between check and
/// rename.
fn renameat_full_inner(old_full: &str, new_full: &str, noreplace: bool) -> u64 {
    let creds = match crate::fs::perm::current_creds() {
        Some(c) => c,
        None => return EPERM,
    };
    let old_vn = match crate::fs::lookup_checked(&old_full) {
        Ok(v) => v,
        Err(crate::fs::LookupError::Denied) => return EACCES,
        Err(crate::fs::LookupError::Loop) => return ELOOP,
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
    let old_is_dir = match &old_vn {
        crate::fs::vfs::VNode::FsNode { node, .. } => node.is_dir(),
        _ => false,
    };
    if let Err(e) = crate::syscalls::landlock::check_current_rename(old_full, new_full, old_is_dir) {
        return e;
    }
    // Renaming a path onto itself is a successful no-op on Linux (the
    // existence checks above already passed); without this the generic
    // link/unlink fallback would unlink the source as its own
    // destination.
    if old_full == new_full {
        return 0;
    }
    let r = match &old_vn {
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
    };
    if r == 0 {
        // A renamed/replaced entry keeps its pre-rename VNode in the dentry
        // cache, whose vfat size/first_cluster atomics still answer stat/read.
        // That is exactly the four vfat_probe failures (rename_old_gone,
        // rename_replace_size, truncate_down_data, truncate_up_zeros with
        // errno=0). Linux invalidates both paths on a successful rename.
        crate::fs::dentry_remove(old_full);
        crate::fs::dentry_remove(new_full);
    }
    r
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
            Err(crate::fs::LookupError::Loop) => Err(ELOOP),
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

    // Page-table mutation: take the per-process mm lock first (AGENTS §1
    // order mm_lock -> FRAME_ALLOCATOR; §16.14 lock discipline). Without
    // it a concurrent fault/fork could race this install (audit row 27).
    let mm_arc = crate::tasks::current_thread().map(|t| t.lock().mm_lock.clone());
    let _mm_guard = mm_arc.as_ref().map(|l| l.write());

    let info = unsafe { crate::graphics::FRAMEBUFFER_INFO };
    if let Some(fb) = info {
        let mut mapper = mapper_for(crate::arch::Current::root());
        let page_count = (fb.size as usize + PAGE_SIZE as usize - 1) / PAGE_SIZE as usize;
        // Repeat calls are idempotent: map_4k/map_2m/map_1g over an
        // already-present same-phys entry returns Ok (shared mapper), so
        // Err means a real conflict, level mismatch or OOM -- propagate
        // it instead of claiming success over a missing/stale identity
        // map (docs/thp-maprange-audit.md row 27 / sketch 3).
        let mapped = mapper.map_range(
            &mut crate::memory::LockedFrameAllocator,
            VirtAddr(fb.address.0),
            PhysAddr(fb.address.0),
            page_count * PAGE_SIZE as usize,
            PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::USER,
        );
        if mapped.is_err() {
            // A mid-range failure may leave a partial identity map; the
            // next call retries idempotently, so ENOMEM is honest.
            return ENOMEM;
        }
        // Reload of the running CR3 preserving its PCID tag; a
        // masked write_cr3(read_cr3()) would flush only PCID 0 (audit H2).
        crate::arch::Current::flush_all();
        // Address-space work is done: release mm-write before touching user
        // memory. The write below can still fault if a concurrent munmap
        // raced the validation above; faulting *while holding mm-write*
        // would take a nested mm read in the fault path and can invert
        // mm against fs locks on a file-backed page, so validate-under-guard
        // is deliberately not used here.
        drop(_mm_guard);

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
    const AT_FDCWD: i32 = -100;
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
        // AT_EMPTY_PATH: check dirfd itself; AT_FDCWD means the cwd
        // (Linux 6.11+, same rule as fstatat).
        if dirfd == AT_FDCWD {
            match cwd_vnode() {
                Ok(v) => stat_vnode(&v, &mut st),
                Err(e) => e,
            }
        } else if dirfd < 0 {
            return EBADF;
        } else {
            fstat_internal(dirfd as usize, &mut st)
        }
    } else {
        let full_path = match resolve_dirfd_path(dirfd, &path) {
            Some(p) => p,
            None => return EBADF,
        };
        if flags & AT_SYMLINK_NOFOLLOW != 0 {
            stat_internal_nofollow(&full_path, &mut st)
        } else if dirfd >= 0 && !path.starts_with('/') {
            stat_internal_no_root(&full_path, &mut st)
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
    let final_node = lookup_final_entry(&full_path);
    let target_vn = if final_node.is_some() {
        None
    } else {
        match crate::fs::lookup_checked(&full_path) {
            Ok(v) => Some(v),
            Err(crate::fs::LookupError::Denied) => return EACCES,
            Err(crate::fs::LookupError::Loop) => return ELOOP,
            Err(_) => return ENOENT,
        }
    };
    if let Some(ref fnode) = final_node {
        if must_be_dir && !fnode.is_dir() {
            return ENOTDIR;
        }
        if !must_be_dir && fnode.is_dir() {
            return EISDIR;
        }
    } else if let Some(ref tvn) = target_vn {
        match tvn {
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
    }
    // inotify: capture the target identity/ISDIR before removal -- after
    // a successful unlink the path no longer resolves, but the registry
    // key (captured now) still names the watch for IN_DELETE_SELF.
    let (self_key, self_isdir_bit) = if inotify::has_watches() {
        if let Some(ref fnode) = final_node {
            (
                inotify::key_of_node(fnode.as_ref(), Some(&full_path)),
                if fnode.is_dir() { inotify::IN_ISDIR } else { 0 },
            )
        } else {
            match &target_vn {
                Some(VNode::FsNode { node, .. }) => (
                    inotify::key_of_node(node.as_ref(), Some(&full_path)),
                    if node.is_dir() { inotify::IN_ISDIR } else { 0 },
                ),
                _ => (None, 0),
            }
        }
    } else {
        (None, 0)
    };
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
            let entry_owner = if let Some(ref fnode) = final_node {
                crate::fs::perm::perms_of(fnode.as_ref()).uid
            } else {
                match &target_vn {
                    Some(VNode::FsNode { node, .. }) => crate::fs::perm::perms_of(node.as_ref()).uid,
                    _ => return EPERM,
                }
            };
            if !crate::fs::perm::check_sticky(&parent_perms, entry_owner, &creds).is_allow() {
                return EPERM;
            }
            let parent_path = if parent_rel.is_empty() {
                alloc::string::String::from("/")
            } else {
                alloc::format!("/{}", parent_rel)
            };
            let entry_is_dir = must_be_dir
                || final_node.as_ref().map_or(false, |f| f.is_dir())
                || matches!(&target_vn, Some(VNode::FsNode { node, .. }) if node.is_dir());
            if let Err(e) = crate::syscalls::landlock::check_current_path_access(
                &parent_path,
                crate::syscalls::landlock::access_bits_for_unlink(entry_is_dir),
            ) {
                return e;
            }
            // The entry that unlink actually removes is the final one, not a
            // symlink's target: capture it before the removal for the xattr
            // cleanup below (which is keyed by inode identity). Skipped when
            // no inode carries xattrs.
            let removed_entry = if crate::fs::vfs::xattr_any() {
                lookup_final_entry(&full_path)
            } else {
                None
            };
            match node.unlink(name) {
                Ok(()) => {
                    crate::syscalls::net::remove_listener(&full_path);
                    crate::fs::dentry_remove(&full_path);
                    // In-memory xattrs are keyed by inode identity: drop
                    // them when the last directory entry goes away, so a
                    // reused inode number cannot inherit stale attributes
                    // (see the xattr section in fs/vfs.rs).
                    if let Some(removed) = &removed_entry {
                        if must_be_dir || removed.stat().st_nlink <= 1 {
                            crate::fs::vfs::xattr_forget(removed.as_ref());
                        }
                    }
                    if inotify::has_watches() {
                        inotify::notify_parent_of(
                            &full_path,
                            inotify::IN_DELETE | self_isdir_bit,
                            0,
                        );
                        if let Some(k) = self_key {
                            inotify::notify(
                                k,
                                inotify::IN_DELETE_SELF | self_isdir_bit,
                                0,
                                &[],
                            );
                        }
                    }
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

/// `close_range(first, last, flags)`: closes every fd in `first..=last`, or
/// with `CLOSE_RANGE_CLOEXEC` sets FD_CLOEXEC on them instead of closing.
///
/// Linux accepts any combination of CLOSE_RANGE_UNSHARE and
/// CLOSE_RANGE_CLOEXEC (including both together), and returns EINVAL for any
/// other bit or for `first > last` (close_range(2) ERRORS; `__close_range` in
/// fs/file.c). UNSHARE is a no-op here: this kernel has no shared file
/// descriptor table between processes (CLONE_FILES is not implemented), so
/// there is nothing to unshare. The CLOEXEC arm does not touch the fd table
/// or any open file: it only sets the per-descriptor flag.
pub(super) fn sys_close_range(first: u32, last: u32, flags: u32) -> u64 {
    const CLOSE_RANGE_UNSHARE: u32 = 0x2;
    const CLOSE_RANGE_CLOEXEC: u32 = 0x4;
    if flags & !(CLOSE_RANGE_UNSHARE | CLOSE_RANGE_CLOEXEC) != 0 || first > last {
        return EINVAL;
    }
    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return ESRCH,
    };
    if crate::tasks::get_current_pid() == 4 {
        crate::dprintln!("[cr4] first={} last={} flags={:#x}", first, last, flags);
    }
    if flags & CLOSE_RANGE_CLOEXEC != 0 {
        let proc_tmp = thread.lock().process.clone();
        let mut p = proc_tmp.lock();
        let max_fd = (last as usize).min(p.files.lock().fd_table.len().saturating_sub(1));
        if (first as usize) <= max_fd {
            for fd in (first as usize)..=max_fd {
                // Linux marks open descriptors only (fd_is_open).
                if p.files.lock().fd_table[fd].is_some() {
                    if let Some(ce) = p.files.lock().fd_cloexec.get_mut(fd) {
                        *ce = true;
                    }
                }
            }
        }
        return 0;
    }
    let mut to_close = alloc::vec::Vec::new();
    {
        let proc_tmp = thread.lock().process.clone(); let mut p = proc_tmp.lock();
        let max_fd = (last as usize).min(p.files.lock().fd_table.len().saturating_sub(1));
        if (first as usize) <= max_fd {
            for fd in (first as usize)..=max_fd {
                if let Some(v) = p.files.lock().fd_table[fd].take() {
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
    // Linux: an empty path is only meaningful with AT_EMPTY_PATH; without
    // it the call is ENOENT (fstatat(2)). It used to resolve to the cwd and
    // stat that instead.
    if path.is_empty() && (flags & AT_EMPTY_PATH) == 0 {
        return ENOENT;
    }
    let ret = if path.is_empty() {
        // AT_EMPTY_PATH: operate on dirfd itself. Since Linux 6.11
        // AT_FDCWD means the current working directory (verified on a
        // 7.x host: fstatat(AT_FDCWD, "", AT_EMPTY_PATH) succeeds).
        if dirfd == AT_FDCWD {
            match cwd_vnode() {
                Ok(v) => stat_vnode(&v, &mut st),
                Err(e) => e,
            }
        } else if dirfd < 0 {
            EBADF
        } else {
            fstat_internal(dirfd as usize, &mut st)
        }
    } else {
        let full_path = match resolve_dirfd_path(dirfd, &path) {
            Some(p) => p,
            None => {
                #[cfg(feature = "trace_syscalls")]
                crate::dprintln!("sys_fstatat: dirfd={} path='{}' -> EBADF", dirfd, path);
                return EBADF;
            }
        };
        if flags & AT_SYMLINK_NOFOLLOW != 0 {
            stat_internal_nofollow(&full_path, &mut st)
        } else if dirfd >= 0 && !path.starts_with('/') {
            stat_internal_no_root(&full_path, &mut st)
        } else {
            stat_internal(&full_path, &mut st)
        }
    };
    if ret == 0 {
        unsafe {
            core::ptr::write(statbuf, st);
        }
    }
    #[cfg(feature = "trace_syscalls")]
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
    if let Err(e) = crate::syscalls::landlock::check_current_path_access(
        &full_path,
        crate::syscalls::landlock::access_bits_for_mkdir(),
    ) {
        return e;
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
        Some(_) => {
            inotify::notify_parent_of(
                &full_path,
                inotify::IN_CREATE | inotify::IN_ISDIR,
                0,
            );
            0
        }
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
        let i = match p.files.lock().fd_table.get(in_fd).cloned().flatten() {
            Some(f) => f,
            None => return EBADF,
        };
        let o = match p.files.lock().fd_table.get(out_fd).cloned().flatten() {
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
    file: &alloc::sync::Arc<crate::sync::spinlock::SpinLock<crate::fs::vfs::OpenFile>>,
    offset: usize,
    buf: &mut [u8],
) -> Result<usize, u64> {
    let mut f = file.lock();
    // O_PATH handles have no data access (sendfile source with an explicit
    // offset reaches here directly, bypassing read_file).
    if f.is_path_handle() {
        return Err(EBADF);
    }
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
    file: &alloc::sync::Arc<crate::sync::spinlock::SpinLock<crate::fs::vfs::OpenFile>>,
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

/// VNode kinds Linux treats as streams: `stream_open()` clears
/// FMODE_PREAD/FMODE_PWRITE, so a *positioned* read/write on them is
/// ESPIPE. Pipes, sockets, ptys and ttys are exactly the stream files here
/// (host-Linux oracle: pread on each returns ESPIPE); regular files, block
/// devices and the other char devices keep FMODE_PREAD/PWRITE and are
/// handled by the vnode arms below.
fn positioned_io_unsupported(v: &crate::fs::vfs::VNode) -> bool {
    use crate::fs::vfs::VNode;
    matches!(
        v,
        VNode::Pipe { .. }
            | VNode::UnixSocket(_)
            | VNode::InetSocket(_)
            | VNode::UdpSocket(_)
            | VNode::PtyMaster(_)
            | VNode::PtySlave(_)
            | VNode::TtyDevice { .. }
            | VNode::SerialDevice
    )
}

/// Linux's fd prologue for the positional readv/writev forms
/// (`do_preadv`/`do_pwritev` -> `vfs_readv`/`vfs_writev`), run before any
/// iovec is imported: EBADF for an unknown fd or an O_PATH handle, ESPIPE
/// when the file lacks `FMODE_PREAD`/`FMODE_PWRITE` (stream files: pipes,
/// sockets, ptys, ttys), then EBADF for the wrong access mode. The
/// cursor-based forms (`pos == -1`) are deliberately NOT modelled: this
/// kernel shares one OpenFile with `flags == 0` across fds 0/1/2
/// (`tasks::Process::new`), so an access-mode check there would reject
/// stdout writes Linux accepts. Order verified on host Linux 7.3.6
/// (`artifacts/ltp-kfix2/*_oracle.c`).
fn io_fd_precheck(fd: usize, write: bool) -> u64 {
    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return EBADF,
    };
    let file = {
        let proc_tmp = thread.lock().process.clone();
        let p = proc_tmp.lock();
        p.files.lock().fd_table.get(fd).cloned().flatten()
    };
    let Some(file) = file else { return EBADF };
    let f = file.lock();
    // O_PATH is a location handle, not a data stream: EBADF for pread,
    // preadv2 (both offset shapes) and their write variants on host Linux.
    if f.is_path_handle() {
        return EBADF;
    }
    if positioned_io_unsupported(&f.vnode) {
        return ESPIPE;
    }
    const O_ACCMODE: u64 = 0o3;
    if write {
        if f.flags & O_ACCMODE == 0 {
            return EBADF; // O_RDONLY
        }
    } else if f.flags & O_ACCMODE == 1 {
        return EBADF; // O_WRONLY
    }
    0
}

pub(super) fn sys_pread64(fd: usize, buf_ptr: u64, count: usize, offset: u64) -> u64 {
    // Linux's check order is ksys_pread64 then vfs_read: fd (EBADF),
    // stream (ESPIPE), access mode (EBADF), buffer (EFAULT), then the
    // file's read -- which for a directory is EISDIR. The buffer is
    // validated only after the fd checks so a pipe with a bad pointer
    // reports ESPIPE, not EFAULT (host oracle order3). The fd checks use
    // a short lock and the buffer validation never runs under it:
    // validate_user_range may demand-fault and park (AGENTS.md 16.16).
    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return EBADF,
    };
    let file = {
        let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
        let fd_entry = {
        let files_guard = p.files.lock();
        files_guard.fd_table.get(fd).cloned().flatten()
    };
    match fd_entry {
            Some(f) => f,
            None => return EBADF,
        }
    };
    {
        let f = file.lock();
        // O_PATH handles have no data access (Linux f_mode == 0): EBADF,
        // not a read through the underlying vnode.
        if f.is_path_handle() {
            return EBADF;
        }
        // ksys_pread64: FMODE_PREAD is clear for stream files, so a
        // positioned read on a pipe/socket/pty/tty is ESPIPE before
        // vfs_read's checks.
        if positioned_io_unsupported(&f.vnode) {
            return ESPIPE;
        }
        // vfs_read's FMODE_READ check: an O_WRONLY fd is EBADF.
        const O_ACCMODE: u64 = 0o3;
        if f.flags & O_ACCMODE == 1 {
            return EBADF;
        }
        // generic_read_dir(): a read on a directory is EISDIR. Linux reaches
        // it through access_ok(), which is a RANGE check only -- an in-range
        // but unmapped buffer still gets EISDIR (host 7.3.6, even count 0),
        // while a pointer outside the user range is EFAULT. The mapping
        // validation below is for real files and must not run first.
        if vnode_is_dir(&f.vnode) {
            if !crate::memory::space::is_user_range(buf_ptr, count) {
                return EFAULT;
            }
            return EISDIR;
        }
    }
    // Short-read semantics (Linux): copy only the writable prefix and return
    // that count; EFAULT only when the first byte cannot be copied.
    let count = match writable_prefix(buf_ptr, count) {
        Some(n) => n,
        None => return EFAULT,
    };
    // The Arc keeps the OpenFile (and its immutable vnode/flags) alive, so
    // re-locking after the unlocked validation sees the same file.
    // Clone the node / snapshot the immutable variant under the file lock and
    // drop it BEFORE calling `node.read_at`: `read_at` may take preemptible
    // `RawSpinLock`s (`DSO_CACHE`, `tmpfs::inner`) or sleep on disk I/O, and
    // holding a `cli()`-masking `SpinLock` across a `RawSpinLock` acquire
    // deadlocks the CPU when another thread on the same CPU was preempted
    // holding it (seen live in Fedora Chromium `fprobe_mp2`).
    enum PreadTarget {
        Initrd(&'static [u8]),
        Fs(alloc::sync::Arc<dyn crate::fs::vfs::FileNode>),
        Block(u64),
        Unsupported,
    }
    let target = {
        let file_guard = file.lock();
        match &file_guard.vnode {
            VNode::InitrdFile { data, .. } => PreadTarget::Initrd(*data),
            VNode::FsNode { node, .. } => PreadTarget::Fs(node.clone()),
            VNode::BlockDevice { disk_id, .. } => PreadTarget::Block(*disk_id),
            _ => PreadTarget::Unsupported,
        }
    };
    // Empty slice for count 0: buf_ptr may be anything then, and
    // from_raw_parts_mut requires a non-null aligned pointer even for len 0.
    let user_buf: &mut [u8] = if count == 0 {
        &mut []
    } else {
        // SAFETY: writable_prefix validated [buf_ptr, buf_ptr+count).
        unsafe { core::slice::from_raw_parts_mut(buf_ptr as *mut u8, count) }
    };
    match target {
        PreadTarget::Initrd(data) => {
            let off = offset as usize;
            if off >= data.len() {
                return 0;
            }
            let avail = data.len() - off;
            let n = core::cmp::min(avail, count);
            user_buf[..n].copy_from_slice(&data[off..off + n]);
            n as u64
        }
        PreadTarget::Fs(node) => match node.read_at(offset as usize, user_buf) {
            Ok(bytes) => bytes as u64,
            Err(_) => EIO,
        },
        PreadTarget::Block(disk_id) => {
            match crate::drivers::block::read_disk_bytes(disk_id, offset, user_buf) {
                Ok(bytes) => bytes as u64,
                Err(_) => EIO,
            }
        }
        PreadTarget::Unsupported => EINVAL,
    }
}

pub(super) fn sys_pwrite64(fd: usize, buf_ptr: u64, count: usize, offset: u64) -> u64 {
    // Same order as sys_pread64: fd/stream/access-mode first, then the
    // buffer (EFAULT) -- a pipe ignores the pointer entirely (ESPIPE).
    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return EBADF,
    };
    let file = {
        let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
        let fd_entry = {
        let files_guard = p.files.lock();
        files_guard.fd_table.get(fd).cloned().flatten()
    };
    match fd_entry {
            Some(f) => f,
            None => return EBADF,
        }
    };
    {
        let f = file.lock();
        // O_PATH: no data access (Linux f_mode == 0).
        if f.is_path_handle() {
            return EBADF;
        }
        // ksys_pwrite64: stream files lack FMODE_PWRITE -> ESPIPE.
        if positioned_io_unsupported(&f.vnode) {
            return ESPIPE;
        }
        // vfs_write's FMODE_WRITE check: an O_RDONLY fd is EBADF.
        const O_ACCMODE: u64 = 0o3;
        if f.flags & O_ACCMODE == 0 {
            return EBADF;
        }
    }
    // Short-write semantics (Linux): copy only the readable prefix and
    // return that count; EFAULT only when the first byte cannot be read.
    // Validated without the file lock (it may demand-fault and park).
    let count = match readable_prefix(buf_ptr, count) {
        Some(n) => n,
        None => return EFAULT,
    };
    // Empty slice for count 0: buf_ptr may be anything then.
    let user_buf: &[u8] = if count == 0 {
        &[]
    } else {
        // SAFETY: readable_prefix validated [buf_ptr, buf_ptr+count).
        unsafe { core::slice::from_raw_parts(buf_ptr as *const u8, count) }
    };
    // Drop `file.lock()` BEFORE calling `node.write_at` / USB I/O (same
    // SpinLock -> RawSpinLock/sleeping deadlock fix as `sys_pread64` above).
    enum PwriteTarget {
        Fs(alloc::sync::Arc<dyn crate::fs::vfs::FileNode>),
        Block(u64),
        Unsupported,
    }
    let target = {
        let file_guard = file.lock();
        match &file_guard.vnode {
            VNode::FsNode { node, .. } => PwriteTarget::Fs(node.clone()),
            VNode::BlockDevice { disk_id, .. } => PwriteTarget::Block(*disk_id),
            _ => PwriteTarget::Unsupported,
        }
    };
    let (result, node_opt) = match target {
        PwriteTarget::Fs(node) => {
            let r = match node.write_at(offset as usize, user_buf) {
                Ok(bytes) => bytes as u64,
                Err(_) => EIO,
            };
            (r, Some(node))
        }
        PwriteTarget::Block(disk_id) => {
            let r = match crate::drivers::block::write_disk_bytes(disk_id, offset, user_buf) {
                Ok(bytes) => bytes as u64,
                Err(_) => EIO,
            };
            (r, None)
        }
        PwriteTarget::Unsupported => (EINVAL, None),
    };
    // inotify: pwrite64 bypasses OpenFile::write_file, so emit IN_MODIFY
    // here (after dropping the OpenFile guard).
    if let Some(node) = node_opt {
        if (result as i64) > 0 {
            inotify::notify_node(&node, inotify::IN_MODIFY, 0, &[]);
        }
    }
    result
}

/// `creat(2)`: legacy open(path, O_WRONLY|O_CREAT|O_TRUNC, mode).
pub(super) fn sys_creat(path_ptr: u64, mode: u64) -> u64 {
    sys_open(path_ptr, 0x241, mode) // O_WRONLY(01) | O_CREAT(0100) | O_TRUNC(01000) octal
}

/// `mknod(2)`: legacy form of mknodat(AT_FDCWD, ...).
pub(super) fn sys_mknod(path_ptr: u64, mode: u32, dev: u64) -> u64 {
    const AT_FDCWD: i32 = -100;
    // inotify IN_CREATE is emitted by sys_mknodat itself (fsio/
    // mount.rs, gated on `created.is_some()`); a wrapper notify here
    // double-reported every mknod creation. The old IN_ISDIR case
    // was dead: mknodat ENOTSUPs non-regular modes (dirs included)
    // before creating anything.
    sys_mknodat(AT_FDCWD, path_ptr, mode, dev)
}

// NOTE: there is deliberately no `sys_mkfifo` here. x86-64 has no
// `__NR_mkfifo` (asm/unistd_64.h: only mknod 133 / mknodat 259; 300 is
// fanotify_init), and libc `mkfifo(3)` is `mknodat(AT_FDCWD, path,
// S_IFIFO|mode, 0)` -- which `sys_mknodat` already serves. Adding a
// `300 => mkfifo` dispatch arm (as an older design sketch suggested)
// would silently hijack fanotify_init: the AGENTS §0 wrong-handler bug.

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
    match p.files.lock().fd_table.get(fd) {
        Some(Some(_)) => 0,
        _ => EBADF,
    }
}

/// Shared engine for preadv/pwritev(295/296) and preadv2/pwritev2(327/328).
/// `offset == -1` means "use (and advance) the file cursor", as with readv;
/// any other negative offset is EINVAL like Linux's do_preadv/do_pwritev.
/// `flags` is the RWF_* word of preadv2/pwritev2 (0 for the plain forms):
/// HIPRI is a polled-I/O hint, DSYNC/SYNC ask for durability and this
/// memory-backed fs is durable as soon as a write returns (the same reason
/// tmpfs accepts them), APPEND makes a write positional at EOF (i_size)
/// without touching f_pos and has no read semantics (Linux accepts and
/// ignores it there too), NOWAIT is refused with EOPNOTSUPP because
/// pipe/socket waits here can block.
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
    // Linux vfs_writev(): with IOCB_APPEND (RWF_APPEND on a write) the
    // position is set to i_size before the iov loop and the offset
    // argument is ignored -- it is a positional write, so f_pos is not
    // touched; ki_pos advances, so the remaining iovs continue
    // sequentially. A bad fd is EBADF, exactly as if the write itself
    // had failed. Otherwise only pos == -1 selects the cursor-based
    // do_readv/do_writev path; any other negative offset is EINVAL
    // (do_preadv/do_pwritev).
    // Any offset below -1 is EINVAL in do_preadv/do_pwritev -- checked even
    // for RWF_APPEND, whose i_size position only replaces the offset after
    // the syscall has accepted it (pos == -1 or pos >= 0).
    if offset < -1 {
        return EINVAL;
    }
    let effective_offset = if write && flags & RWF_APPEND != 0 {
        let mut st = Stat::default();
        let ret = stat::fstat_internal(fd, &mut st);
        if ret != 0 {
            return ret;
        }
        st.st_size
    } else {
        offset
    };
    // Positioned forms run Linux's fd prologue (EBADF/ESPIPE/EBADF) before
    // the iovec import; pos == -1 selects the cursor-based do_readv/
    // do_writev, whose prologue is not modelled (see io_fd_precheck).
    if offset >= 0 {
        let e = io_fd_precheck(fd, write);
        if e != 0 {
            return e;
        }
    }
    if iovcnt > 1024 {
        return EINVAL; // IOV_MAX
    }
    if !validate_user_read_range(iov as u64, (iovcnt as usize) * core::mem::size_of::<[u64; 2]>()) {
        return EFAULT;
    }
    // Linux rw_copy_check_uvector() while importing: a length that is
    // negative as ssize_t is EINVAL for every iovec, checked before any I/O.
    for i in 0..iovcnt {
        if unsafe { (*iov.add(i as usize))[1] } > isize::MAX as u64 {
            return EINVAL;
        }
    }
    // Linux kiocb_set_rw_flags() runs after the iovec import: a bit outside
    // RWF_SUPPORTED is EOPNOTSUPP -- never EINVAL, never silently dropped.
    // NOAPPEND, ATOMIC, DONTCACHE and NOSIGNAL are not supported here.
    if flags & !(RWF_HIPRI | RWF_DSYNC | RWF_SYNC | RWF_NOWAIT | RWF_APPEND) != 0 {
        return EOPNOTSUPP;
    }
    // RWF_NOWAIT requires FMODE_NOWAIT; our pipe/socket waits can block, so
    // refuse it (Linux returns EOPNOTSUPP when the file lacks NOWAIT)
    // instead of silently blocking.
    if flags & RWF_NOWAIT != 0 {
        return EOPNOTSUPP;
    }
    let mut total: u64 = 0;
    let mut pos = effective_offset;
    for i in 0..iovcnt {
        let ptr = unsafe { iov.add(i as usize) };
        let base = unsafe { (*ptr)[0] };
        // Linux iov_iter caps each segment at MAX_RW_COUNT (INT_MAX &
        // PAGE_MASK) after the negative-length check above.
        const MAX_RW_COUNT: usize = (i32::MAX as usize) & !((PAGE_SIZE as usize) - 1);
        let full_len = (unsafe { (*ptr)[1] } as usize).min(MAX_RW_COUNT);
        if full_len == 0 {
            continue;
        }
        // Linux iov_iter: each iov is copied up to its readable/writable
        // prefix. A short prefix IS a fault, so stop after the clamped copy
        // even if it fully succeeded.
        let len = match if write {
            readable_prefix(base, full_len)
        } else {
            writable_prefix(base, full_len)
        } {
            Some(n) => n,
            None => {
                // A read on a directory reaches generic_read_dir only
                // after the iovec import, and Linux's access_ok is a
                // RANGE check: an in-range unmapped buffer still gets
                // EISDIR. sys_pread64 implements that split (EISDIR in
                // range, EFAULT outside); probe it with a zero-length
                // read and keep EFAULT for every non-directory vnode.
                if !write
                    && pos >= 0
                    && crate::memory::space::is_user_range(base, full_len)
                {
                    let r = sys_pread64(fd, base, 0, pos as u64);
                    if r == EISDIR {
                        return EISDIR;
                    }
                }
                return if total == 0 { EFAULT } else { total };
            }
        };
        let faulted = len < full_len;
        let n = if write {
            if pos < 0 {
                // Sequential write through the cursor.
                match crate::tasks::current_thread() {
                    Some(t) => {
                        let vnode_arc = {
                            let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
                            p.files.lock().fd_table.get(fd).cloned().flatten()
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
            if pos < 0 {
                match crate::tasks::current_thread() {
                    Some(t) => {
                        let vnode_arc = {
                            let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
                            p.files.lock().fd_table.get(fd).cloned().flatten()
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
        if n < len as u64 || faulted {
            break; // short transfer or fault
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

/// `preadv2(2)`: `flags` is the RWF_* word from arg6 of
/// `preadv2(fd, vec, vlen, pos_l, pos_h, flags)`. RWF_APPEND has no read
/// semantics in Linux (it only feeds `generic_write_checks`), so it is
/// accepted and ignored here exactly as upstream does.
pub(super) fn sys_preadv2(fd: usize, iov: *const [u64; 2], iovcnt: u64, offset: i64, flags: i32) -> u64 {
    sys_preadv_impl(fd, iov, iovcnt, offset, flags as u32, false)
}

/// `pwritev2(2)`: see `sys_preadv2`. RWF_APPEND makes the write positional
/// at EOF (i_size); the offset argument is ignored and f_pos is not moved,
/// as in Linux.
pub(super) fn sys_pwritev2(fd: usize, iov: *const [u64; 2], iovcnt: u64, offset: i64, flags: i32) -> u64 {
    sys_preadv_impl(fd, iov, iovcnt, offset, flags as u32, true)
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
        let get = |fd: usize| p.files.lock().fd_table.get(fd).cloned().flatten();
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
        // O_PATH handles have no data access (Linux copy_file_range EBADF).
        if g.is_path_handle() {
            return EBADF;
        }
        match &g.vnode {
            VNode::FsNode { node, cursor } => (node.clone(), *cursor as i64),
            _ => return EXDEV,
        }
    };
    let (out_node, out_cursor) = {
        let g = out_arc.lock();
        if g.is_path_handle() {
            return EBADF;
        }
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
    File(alloc::sync::Arc<crate::sync::spinlock::SpinLock<crate::fs::vfs::OpenFile>>),
    Node(
        alloc::sync::Arc<crate::sync::spinlock::SpinLock<crate::fs::vfs::OpenFile>>,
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
        p.files.lock().fd_table.get(fd as usize).cloned().flatten().ok_or(EBADF)?
    };
    let node = {
        let g = file.lock();
        // O_PATH handles have no data access: splice on one is EBADF.
        if g.is_path_handle() {
            return Err(EBADF);
        }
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
                return Err(crate::syscalls::ESPIPE);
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
                return Err(crate::syscalls::ESPIPE);
            }
            crate::fs::vfs::OpenFile::write_file(f, buf)
        }
    }
}

fn splice_file_arc(end: &SpliceEnd) -> &alloc::sync::Arc<crate::sync::spinlock::SpinLock<crate::fs::vfs::OpenFile>> {
    match end {
        SpliceEnd::Node(f, _) => f,
        SpliceEnd::File(f) => f,
    }
}

/// Buffered byte count if `end` is a pipe read end, else None.
fn splice_pipe_len(end: &SpliceEnd) -> Option<usize> {
    let g = splice_file_arc(end).lock();
    match &g.vnode {
        VNode::Pipe { shared, end: crate::fs::vfs::PipeEnd::Read | crate::fs::vfs::PipeEnd::ReadWrite, .. } => Some(shared.lock().buffer.len()),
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
            VNode::Pipe { shared, end: crate::fs::vfs::PipeEnd::Read | crate::fs::vfs::PipeEnd::ReadWrite, .. } => shared.clone(),
            _ => return EINVAL,
        }
    };
    if len == 0 {
        return 0;
    }
    // Peek (blocking like read until data or writer-close).
    let peeked: alloc::vec::Vec<u8> = loop {
        let buf = in_shared.lock();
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
            VNode::Pipe { end: crate::fs::vfs::PipeEnd::Write | crate::fs::vfs::PipeEnd::ReadWrite, .. } => {}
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
        // Linux iov_iter: copy this iov's readable prefix and stop at the
        // first fault (a short prefix IS a fault).
        let prefix = match readable_prefix(base, len) {
            Some(n) => n,
            None => return if total == 0 { EFAULT } else { total as u64 },
        };
        let faulted = prefix < len;
        let len = prefix;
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
        if faulted {
            break;
        }
    }
    total as u64
}

pub(super) fn sys_readlink(pathname_ptr: u64, buf_ptr: *mut u8, bufsiz: usize) -> u64 {
    let _path = match read_user_cstring(pathname_ptr) {
        Some(path) => path,
        None => return EFAULT,
    };
    sys_readlinkat(AT_FDCWD, pathname_ptr, buf_ptr, bufsiz)
}

pub(super) fn sys_readlinkat(dirfd: i32, pathname_ptr: u64, buf_ptr: *mut u8, bufsiz: usize) -> u64 {
    if bufsiz == 0 {
        return EINVAL;
    }
    // No up-front whole-range check: Linux validates only the bytes it
    // actually copies (min(target_len, bufsiz)) -- an unbacked tail page of a
    // larger buffer is not an error. A fault in that copy is EFAULT.
    let path = match read_user_cstring(pathname_ptr) {
        Some(p) => p,
        None => return EFAULT,
    };
    if path.is_empty() {
        // Linux 2.6.39+: readlinkat(fd, "") reads the link behind the fd --
        // the O_PATH|O_NOFOLLOW idiom. A non-symlink fd is ENOENT (verified
        // on Linux for a regular-file fd). AT_FDCWD names the cwd, which is
        // not a link, so it is ENOENT too (verified); any other negative
        // value is not a descriptor.
        if dirfd < 0 {
            return if dirfd == -100 { ENOENT } else { EBADF };
        }
        let thread = match crate::tasks::current_thread() {
            Some(t) => t,
            None => return EBADF,
        };
        let fd_arc = {
            let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
            p.files.lock().fd_table.get(dirfd as usize).cloned().flatten()
        };
        let target = match fd_arc {
            Some(f) => match f.lock().vnode.read_link() {
                Ok(t) => t,
                Err(_) => return ENOENT,
            },
            None => return EBADF,
        };
        let bytes = target.as_bytes();
        let len = bytes.len().min(bufsiz);
        if copy_to_user_prefix(buf_ptr as u64, bytes, bufsiz) < len {
            return EFAULT;
        }
        return len as u64;
    }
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
                if copy_to_user_prefix(buf_ptr as u64, bytes, bufsiz) < len {
                    return EFAULT;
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
            Err(crate::fs::LookupError::Loop) => return ELOOP,
            Err(crate::fs::LookupError::NotFound) => None,
        }
    };

    let read_res = match entry {
        Some(node) => node.read_link(),
        None => match crate::fs::lookup_checked(&full_path) {
            Ok(vnode) => vnode.read_link(),
            Err(crate::fs::LookupError::Denied) => return EACCES,
            Err(crate::fs::LookupError::Loop) => return ELOOP,
            Err(crate::fs::LookupError::NotFound) => return ENOENT,
        },
    };

    match read_res {
        Ok(target) => {
            let bytes = target.as_bytes();
            let len = bytes.len().min(bufsiz);
            if copy_to_user_prefix(buf_ptr as u64, bytes, bufsiz) < len {
                return EFAULT;
            }
            #[cfg(feature = "trace_syscalls")]
            crate::dprintln!("sys_readlinkat: '{}' -> '{}'", full_path, target);
            len as u64
        }
        Err(err) => {
            #[cfg(feature = "trace_syscalls")]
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
        Err(crate::fs::LookupError::Loop) => return ELOOP,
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
        Ok(()) => {
            if let VNode::FsNode { node, .. } = &vnode {
                let n = node.clone();
                inotify::notify_node(&n, inotify::IN_ATTRIB, 0, &[]);
            }
            0
        }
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
        return crate::syscalls::ERANGE;
    }
    // Linux copy_to_user: any fault is EFAULT.
    if copy_to_user_prefix(buf, path.as_bytes(), path.len()) < path.len() {
        return EFAULT;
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

/// chmod one already-resolved vnode, with the inotify notification.
///
/// A symlink inode has no setattr in any filesystem: Linux answers
/// EOPNOTSUPP for `chmod(link)` / `AT_SYMLINK_NOFOLLOW`, while this VFS's
/// default `FileNode::chmod` is ENOSYS (`fs/vfs.rs:264`).
fn chmod_vnode(vnode: &VNode, mode: u32) -> u64 {
    if vnode.read_link().is_ok() {
        return EOPNOTSUPP;
    }
    match vnode.chmod(mode) {
        Ok(()) => {
            if let VNode::FsNode { node, .. } = vnode {
                let n = node.clone();
                inotify::notify_node(&n, inotify::IN_ATTRIB, 0, &[]);
            }
            0
        }
        Err(e) => e,
    }
}

/// Body of `fchmodat(2)`/`fchmodat2(2)` once the path string is read.
fn do_fchmodat(dirfd: i32, path: &str, mode: u32) -> u64 {
    const AT_FDCWD_LOCAL: i32 = -100;
    let full_path = if dirfd == AT_FDCWD_LOCAL {
        alloc::string::String::from(path)
    } else {
        match resolve_dirfd_path(dirfd, path) {
            Some(p) => p,
            None => return EBADF,
        }
    };
    match crate::fs::lookup(&full_path) {
        Some(vnode) => chmod_vnode(&vnode, mode),
        None => ENOENT,
    }
}

pub(super) fn sys_fchmodat(dirfd: i32, path_ptr: u64, mode: u32) -> u64 {
    let path = match read_user_cstring(path_ptr) {
        Some(p) => p,
        None => return EFAULT,
    };
    do_fchmodat(dirfd, &path, mode)
}

/// `fchmodat2(2)` (452): `fchmodat` with a flags word.
///
/// Linux (`fs/stat.c`): `flags` may hold `AT_SYMLINK_NOFOLLOW` and/or
/// `AT_EMPTY_PATH`, anything else is EINVAL. An empty path without
/// `AT_EMPTY_PATH` is ENOENT; with it the file behind `dirfd` is meant
/// (O_PATH included, `AT_FDCWD` = the cwd). `AT_SYMLINK_NOFOLLOW` chmods the
/// link itself, which no filesystem implements -> EOPNOTSUPP. Flags and
/// errno order checked against a 7.3.6 host
/// (`artifacts/sys-wave3/probe/fchmodat2_probe.c`).
pub(super) fn sys_fchmodat2(dirfd: i32, path_ptr: u64, mode: u32, flags: u32) -> u64 {
    const AT_FDCWD_LOCAL: i32 = -100;
    const AT_SYMLINK_NOFOLLOW: u32 = 0x100;
    const AT_EMPTY_PATH: u32 = 0x1000;
    if flags & !(AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH) != 0 {
        return EINVAL;
    }
    let path = match read_user_cstring(path_ptr) {
        Some(p) => p,
        None => return EFAULT,
    };
    if path.is_empty() {
        if flags & AT_EMPTY_PATH == 0 {
            return ENOENT;
        }
        let vnode = if dirfd == AT_FDCWD_LOCAL {
            match cwd_vnode() {
                Ok(v) => v,
                Err(e) => return e,
            }
        } else if dirfd < 0 {
            return EBADF;
        } else {
            let thread = match crate::tasks::current_thread() {
                Some(t) => t,
                None => return EBADF,
            };
            let fd_arc = {
                let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
                p.files.lock().fd_table.get(dirfd as usize).cloned().flatten()
            };
            match fd_arc {
                Some(f) => f.lock().vnode.clone(),
                None => return EBADF,
            }
        };
        return chmod_vnode(&vnode, mode);
    }
    if flags & AT_SYMLINK_NOFOLLOW != 0 {
        // Earlier components always follow; only the final component's
        // being a real symlink changes the answer.
        let full_path = if dirfd == AT_FDCWD_LOCAL {
            path.clone()
        } else {
            match resolve_dirfd_path(dirfd, &path) {
                Some(p) => p,
                None => return EBADF,
            }
        };
        let is_link = match lookup_final_entry(&full_path) {
            Some(node) => is_symlink_node(&node),
            None => match crate::fs::lookup_checked(&full_path) {
                Ok(v) => v.read_link().is_ok(),
                Err(crate::fs::LookupError::Denied) => return EACCES,
                Err(_) => false, // do_fchmodat reports the ENOENT
            },
        };
        if is_link {
            return EOPNOTSUPP;
        }
    }
    do_fchmodat(dirfd, &path, mode)
}

/// `fchownat(2)` — what glibc's `chown(2)` actually calls.
///
/// Without it `chown` fell through to the dispatcher's ENOSYS default, so no
/// program could give a file a group of its own. `(uid, gid)` of `u32::MAX`
/// means "leave unchanged", as in Linux.
pub(super) fn sys_fchownat(dirfd: i32, path_ptr: u64, uid: u32, gid: u32, flags: u32) -> u64 {
    const AT_FDCWD_LOCAL: i32 = -100;
    const AT_SYMLINK_NOFOLLOW: u32 = 0x100;
    const AT_EMPTY_PATH: u32 = 0x1000;
    if flags & !(AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH) != 0 {
        return EINVAL;
    }
    let path = match read_user_cstring(path_ptr) {
        Some(p) => p,
        None => return EFAULT,
    };
    let vnode = if path.is_empty() {
        // Linux: empty path needs AT_EMPTY_PATH; AT_FDCWD then means the
        // cwd, otherwise the file behind dirfd (O_PATH fds included).
        if flags & AT_EMPTY_PATH == 0 {
            return ENOENT;
        }
        if dirfd == AT_FDCWD_LOCAL {
            match cwd_vnode() {
                Ok(v) => v,
                Err(e) => return e,
            }
        } else if dirfd < 0 {
            return EBADF;
        } else {
            let thread = match crate::tasks::current_thread() {
                Some(t) => t,
                None => return EBADF,
            };
            let fd_arc = {
                let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
                p.files.lock().fd_table.get(dirfd as usize).cloned().flatten()
            };
            match fd_arc {
                Some(f) => f.lock().vnode.clone(),
                None => return EBADF,
            }
        }
    } else {
        let full_path = if dirfd == AT_FDCWD_LOCAL {
            path
        } else {
            match resolve_dirfd_path(dirfd, &path) {
                Some(p) => p,
                None => return EBADF,
            }
        };
        if flags & AT_SYMLINK_NOFOLLOW != 0 {
            // lchown: operate on the final entry itself, not its target.
            match lookup_final_entry(&full_path) {
                Some(node) => VNode::FsNode { node, cursor: 0 },
                None => match crate::fs::lookup_checked(&full_path) {
                    Ok(v) => v,
                    Err(crate::fs::LookupError::Denied) => return EACCES,
                    Err(crate::fs::LookupError::Loop) => return ELOOP,
                    Err(_) => return ENOENT,
                },
            }
        } else {
            match crate::fs::lookup_checked(&full_path) {
                Ok(v) => v,
                Err(crate::fs::LookupError::Denied) => return EACCES,
                Err(crate::fs::LookupError::Loop) => return ELOOP,
                Err(_) => return ENOENT,
            }
        }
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
        Ok(()) => {
            if let VNode::FsNode { node, .. } = &vnode {
                let n = node.clone();
                inotify::notify_node(&n, inotify::IN_ATTRIB, 0, &[]);
            }
            0
        }
        Err(e) => e,
    }
}

pub(super) fn sys_fchmod(fd: usize, mode: u32) -> u64 {
    let t = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return EBADF,
    };
    // Clone the vnode out and drop the process/OpenFile guards before
    // chmod (and the inotify notify, which wakes waiters).
    let (vnode_opt, is_path) = {
        let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
        match p.files.lock().fd_table.get(fd).and_then(|s| s.as_ref()) {
            Some(a) => {
                let g = a.lock();
                (Some(g.vnode.clone()), g.is_path_handle())
            }
            None => (None, false),
        }
    };
    // O_PATH handles cannot change file state (Linux fchmod EBADF).
    if is_path {
        return EBADF;
    }
    match vnode_opt {
        Some(vnode) => {
            let r = vnode.chmod(mode);
            if r.is_ok() {
                if let VNode::FsNode { node, .. } = &vnode {
                    let n = node.clone();
                    inotify::notify_node(&n, inotify::IN_ATTRIB, 0, &[]);
                }
            }
            match r {
                Ok(_) => 0,
                Err(e) => e,
            }
        }
        None => EBADF,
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
        Err(crate::fs::LookupError::Loop) => return ELOOP,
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
        Ok(()) => {
            if let VNode::FsNode { node, .. } = &vnode {
                let n = node.clone();
                inotify::notify_node(&n, inotify::IN_ATTRIB, 0, &[]);
            }
            0
        }
        Err(e) => e,
    }
}

pub(super) fn sys_fchown(fd: usize, uid: u32, gid: u32) -> u64 {
    let t = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return EBADF,
    };
    let (vnode_opt, is_path) = {
        let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
        match p.files.lock().fd_table.get(fd).and_then(|s| s.as_ref()) {
            Some(a) => {
                let g = a.lock();
                (Some(g.vnode.clone()), g.is_path_handle())
            }
            None => (None, false),
        }
    };
    // O_PATH handles cannot change file state (Linux fchown EBADF).
    if is_path {
        return EBADF;
    }
    match vnode_opt {
        Some(vnode) => {
            let r = vnode.chown(uid, gid);
            if r.is_ok() {
                if let VNode::FsNode { node, .. } = &vnode {
                    let n = node.clone();
                    inotify::notify_node(&n, inotify::IN_ATTRIB, 0, &[]);
                }
            }
            match r {
                Ok(_) => 0,
                Err(e) => e,
            }
        }
        None => EBADF,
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
    if newpath.is_empty() {
        return ENOENT;
    }
    // link(2) is linkat(AT_FDCWD, ..., 0): the final symlink is linked as
    // itself, not followed (Linux link(2)).
    if let Some(link) = lookup_final_entry(&oldpath).filter(is_symlink_node) {
        return link_target_to_path(link, &newpath);
    }
    link_paths(&oldpath, &newpath)
}

/// linkat(2): dirfd-relative hardlink (io_uring LINKAT + syscall 265).
///
/// Flags (Linux linkat(2)): `AT_SYMLINK_FOLLOW` makes the source follow a
/// final symlink (the default links the link itself); `AT_EMPTY_PATH`
/// links the file behind `olddfd` when `oldpath` is empty (requires
/// `CAP_DAC_READ_SEARCH`).
pub(super) fn sys_linkat(
    olddfd: i32,
    oldpath_ptr: u64,
    newdfd: i32,
    newpath_ptr: u64,
    flags: u32,
) -> u64 {
    const AT_SYMLINK_FOLLOW: u32 = 0x400;
    const AT_EMPTY_PATH: u32 = 0x1000;
    if flags & !(AT_SYMLINK_FOLLOW | AT_EMPTY_PATH) != 0 {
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
    if newpath.is_empty() {
        return ENOENT;
    }
    let new_full = match resolve_dirfd_path(newdfd, &newpath) {
        Some(p) => p,
        None => return EBADF,
    };
    if oldpath.is_empty() {
        // Linux: an empty oldpath needs AT_EMPTY_PATH, and then the source
        // is olddfd's open file rather than a path.
        if flags & AT_EMPTY_PATH == 0 {
            return ENOENT;
        }
        return link_fd_to_path(olddfd, &new_full);
    }
    let old_full = match resolve_dirfd_path(olddfd, &oldpath) {
        Some(p) => p,
        None => return EBADF,
    };
    // Without AT_SYMLINK_FOLLOW the final component is linked as itself
    // when it is a symlink (Linux linkat(2) default; link(2) too).
    if flags & AT_SYMLINK_FOLLOW == 0 {
        if let Some(link) = lookup_final_entry(&old_full).filter(is_symlink_node) {
            return link_target_to_path(link, &new_full);
        }
    }
    link_paths(&old_full, &new_full)
}

fn link_paths(oldpath: &str, newpath: &str) -> u64 {
    // Source must exist (traversal is enforced by lookup). link() itself does
    // not read the source, so no read check on it — only its existence.
    let target_node = match crate::fs::lookup(oldpath) {
        Some(crate::fs::vfs::VNode::FsNode { node, .. }) => node,
        _ => return ENOENT,
    };
    link_target_to_path(target_node, newpath)
}

/// `linkat(olddfd, "", ..., AT_EMPTY_PATH)`: link the open file behind a fd.
fn link_fd_to_path(olddfd: i32, newpath: &str) -> u64 {
    let creds = match crate::fs::perm::current_creds() {
        Some(c) => c,
        None => return EPERM,
    };
    // Linux checks the capability before it even looks at the fd.
    if creds.cap_effective & crate::fs::perm::CAP_DAC_READ_SEARCH == 0 {
        return EPERM;
    }
    if olddfd < 0 {
        return EBADF; // AT_FDCWD is not a file
    }
    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return EBADF,
    };
    let fd_arc = {
        let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
        p.files.lock().fd_table.get(olddfd as usize).cloned().flatten()
    };
    let target_node = match fd_arc {
        Some(f) => match &f.lock().vnode {
            crate::fs::vfs::VNode::FsNode { node, .. } => node.clone(),
            _ => return ENOENT,
        },
        None => return EBADF,
    };
    link_target_to_path(target_node, newpath)
}

/// Create the link `newpath` -> `target_node`. The directory getting the new
/// link needs w+x on it.
fn link_target_to_path(
    target_node: alloc::sync::Arc<dyn crate::fs::vfs::FileNode>,
    newpath: &str,
) -> u64 {
    let creds = match crate::fs::perm::current_creds() {
        Some(c) => c,
        None => return EPERM,
    };
    // Resolve the parent like every other path consumer: relative newpath
    // against the cwd, then the process root once (via lookup_checked).
    let cwd = match crate::tasks::current_thread() {
        Some(t) => crate::tasks::thread_process(&t).lock().cwd.clone(),
        None => alloc::string::String::from("/"),
    };
    let full = crate::fs::canonicalize_path(&cwd, newpath);
    let last_slash = full.rfind('/');
    let (parent_path, name) = if let Some(idx) = last_slash {
        let parent = if idx == 0 { "/" } else { &full[..idx] };
        (parent, &full[idx + 1..])
    } else {
        ("/", full.as_str())
    };
    if name.is_empty() {
        return ENOENT;
    }
    let parent_node = match crate::fs::lookup_checked(parent_path) {
        Ok(crate::fs::vfs::VNode::FsNode { node, .. }) => node,
        Err(crate::fs::LookupError::Denied) => return EACCES,
        Err(crate::fs::LookupError::Loop) => return ELOOP,
        Err(_) => return ENOENT,
        _ => return ENOTDIR,
    };
    let perms = crate::fs::perm::perms_of(&*parent_node);
    if !crate::fs::perm::check(&perms, &creds, crate::fs::perm::Access::Create).is_allow() {
        return EACCES;
    }
    match parent_node.link(name, target_node) {
        Ok(_) => {
            inotify::notify_parent_of(&full, inotify::IN_CREATE, 0);
            0
        }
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
        Err(crate::fs::LookupError::Loop) => return ELOOP,
        Err(_) => return ENOENT,
        _ => return ENOTDIR,
    };
    let perms = crate::fs::perm::perms_of(&*parent_node);
    if !crate::fs::perm::check(&perms, &creds, crate::fs::perm::Access::Create).is_allow() {
        return EACCES;
    }
    match parent_node.symlink(name, target) {
        Ok(_) => {
            inotify::notify_parent_of(linkpath, inotify::IN_CREATE, 0);
            0
        }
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
    let vnode_arc = {
        let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
        p.files.lock().fd_table.get(fd).cloned().flatten()
    };
    match vnode_arc {
        Some(vnode_arc) => {
            let (r, node_opt) = {
                let f = vnode_arc.lock();
                // O_PATH handles cannot be truncated (Linux ftruncate EBADF).
                if f.is_path_handle() {
                    return EBADF;
                }
                let r = f.vnode.truncate(length as usize);
                let n = match &f.vnode {
                    VNode::FsNode { node, .. } => Some(node.clone()),
                    _ => None,
                };
                (r, n)
            };
            if r.is_ok() {
                if let Some(n) = node_opt {
                    inotify::notify_node(&n, inotify::IN_MODIFY, 0, &[]);
                }
            }
            match r {
                Ok(_) => 0,
                Err(e) => e,
            }
        }
        None => EBADF,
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
        p.files.lock().fd_table.get(fd).cloned().flatten()
    };
    let Some(vnode_arc) = vnode_arc else {
        return EBADF;
    };
    // O_PATH handles cannot be written or resized (Linux fallocate EBADF).
    if vnode_arc.lock().is_path_handle() {
        return EBADF;
    }
    let cur_size = vnode_arc.lock().vnode.size() as u64;
    if end > cur_size && (mode & FALLOC_FL_KEEP_SIZE) == 0 {
        // Extend the file to cover the requested range.
        let (r, node_opt) = {
            let g = vnode_arc.lock();
            let r = g.vnode.truncate(end as usize);
            let n = match &g.vnode {
                VNode::FsNode { node, .. } => Some(node.clone()),
                _ => None,
            };
            (r, n)
        };
        if r.is_ok() {
            if let Some(n) = node_opt {
                inotify::notify_node(&n, inotify::IN_MODIFY, 0, &[]);
            }
        }
        match r {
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
            Ok(_) => {
                if let VNode::FsNode { node, .. } = &vnode {
                    let n = node.clone();
                    inotify::notify_node_fallback(&n, Some(&path), inotify::IN_MODIFY, 0, &[]);
                }
                0
            }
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

/// `fsync(fd)` / `fdatasync(fd)`: validate the fd, then flush the file's
/// dirty state. Filesystems with per-file tracking (ext4) flush only that
/// file's blocks + metadata; every other kind keeps the coarse global
/// flush (a superset of Linux's per-file semantics, never less).
///
/// fdatasync (75) and fsync (74) share this path: the per-file flush is
/// already at fdatasync granularity (the file's data plus the inode image
/// that carries it); distinguishing the two would need per-field dirty
/// tracking the block layer does not have, and the shared answer is a
/// conservative superset of both.
pub(super) fn sys_fsync(fd: usize) -> u64 {
    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return EBADF,
    };
    let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
    let fd_entry = {
        let files_guard = p.files.lock();
        files_guard.fd_table.get(fd).cloned().flatten()
    };
    match fd_entry {
        Some(f) => {
            // Clone the vnode out under the fd lock (the flush parks on
            // block I/O; the OpenFile lock must not be held across it),
            // then drop the process lock before flushing.
            let (is_path, vnode) = {
                let g = f.lock();
                (g.is_path_handle(), g.vnode.clone())
            };
            drop(p);
            // O_PATH handles cannot be synced (Linux fsync EBADF).
            if is_path {
                return EBADF;
            }
            match vnode.sync_file() {
                Ok(()) => 0,
                Err(e) => e,
            }
        }
        None => EBADF,
    }
}

/// `syncfs(2)` (306): flush the filesystem holding `fd`.
///
/// O_PATH descriptors are accepted (Linux only needs the file's
/// superblock). ponytail: `fs::sync_all()` is global -- there is no
/// per-superblock flush in the VFS -- so this flushes every filesystem, a
/// superset of Linux's per-fs sync, never less.
pub(super) fn sys_syncfs(fd: i32) -> u64 {
    if fd < 0 {
        return EBADF;
    }
    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return EBADF,
    };
    let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
    let open = p.files.lock().fd_table.get(fd as usize).cloned().flatten().is_some();
    drop(p);
    if !open {
        return EBADF;
    }
    crate::fs::sync_all();
    0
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
        {
            let mut files = p.files.lock();
            for i in 0..files.fd_table.len() {
                if files.fd_table[i].is_none() {
                    files.fd_table[i] = Some(arc_vnode.clone());
                    // A reused slot may carry a stale FD_CLOEXEC from its
                    // previous occupant; MFD_CLOEXEC is applied below.
                    files.fd_cloexec[i] = false;
                    found = Some(i as u64);
                    break;
                }
            }
        }
        match found {
            Some(i) => i,
            None => {
                p.files.lock().fd_table.push(Some(arc_vnode));
                p.files.lock().fd_cloexec.push(false);
                (p.files.lock().fd_table.len() - 1) as u64
            }
        }
    };
    if flags & 0x1 != 0 {
        // MFD_CLOEXEC
        let proc_tmp = thread.lock().process.clone(); let mut p = proc_tmp.lock();
        if (fd as usize) < p.files.lock().fd_cloexec.len() {
            p.files.lock().fd_cloexec[fd as usize] = true;
        }
    }
    crate::dprintln!("sys_memfd_create: '{}' -> fd={}", name, fd);
    fd
}

// ── Extended attributes (188-199, 463-466) ─────────────────────────────────
//
// The VFS store is the in-memory per-inode table in `fs/vfs.rs`; these
// handlers are the Linux ABI around it. Path forms resolve like stat
// (following the final symlink), `l*` forms keep the final symlink itself,
// `f*` forms use the fd, and the size conventions are Linux's (size 0
// queries the needed length, a short buffer is ERANGE). See
// `artifacts/abi/XATTR.md`.

/// `AT_SYMLINK_NOFOLLOW` / `AT_EMPTY_PATH`: the only flags the xattrat
/// family accepts (Linux `path_setxattrat`).
const XATTR_AT_SYMLINK_NOFOLLOW: u32 = 0x100;
const XATTR_AT_EMPTY_PATH: u32 = 0x1000;

/// `struct xattr_args` (Linux uapi `<linux/xattr.h>`; 16 bytes,
/// `XATTR_ARGS_SIZE_VER0` == `XATTR_ARGS_SIZE_LATEST`).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct XattrArgs {
    pub value: u64,
    pub size: u32,
    pub flags: u32,
}

const _: () = assert!(core::mem::size_of::<XattrArgs>() == 16);

fn xattr_lookup_errno(e: crate::fs::LookupError) -> u64 {
    match e {
        crate::fs::LookupError::Denied => EACCES,
        crate::fs::LookupError::Loop => ELOOP,
        crate::fs::LookupError::NotFound => ENOENT,
    }
}

/// The inode behind an xattr operation on an fd.
fn xattr_fd_target(fd: usize) -> Result<Arc<dyn crate::fs::vfs::FileNode>, u64> {
    let t = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return Err(EBADF),
    };
    let fd_arc = {
        let proc_tmp = t.lock().process.clone();
        let p = proc_tmp.lock();
        p.files.lock().fd_table.get(fd).cloned().flatten()
    };
    let of = match fd_arc {
        Some(f) => f,
        None => return Err(EBADF),
    };
    // Clone the node out and drop every guard before returning: the xattr
    // store's own lock is taken by the caller and must not nest inside the
    // OpenFile lock.
    let (node, is_path) = {
        let g = of.lock();
        let node = match &g.vnode {
            VNode::FsNode { node, .. } => Some(node.clone()),
            _ => None,
        };
        (node, g.is_path_handle())
    };
    // O_PATH is a location handle, not a data stream: Linux answers EBADF
    // for every f*xattr on one (verified on a 7.x host).
    if is_path {
        return Err(EBADF);
    }
    // Every other vnode kind is a synthetic device/socket/pipe with no
    // inode to carry attributes (Linux answers EOPNOTSUPP for a pipe too).
    node.ok_or(EOPNOTSUPP)
}

/// The inode behind an xattr operation on a path. `path_ptr == 0` means a
/// NULL pathname: with `AT_EMPTY_PATH` it names `dirfd` itself, otherwise
/// EFAULT (`getname_maybe_null`). An empty *string* is a normal
/// (failing) path, ENOENT.
fn xattr_path_target(
    dirfd: i32,
    path_ptr: u64,
    nofollow: bool,
    empty_path_ok: bool,
) -> Result<Arc<dyn crate::fs::vfs::FileNode>, u64> {
    if path_ptr == 0 {
        if !empty_path_ok {
            return Err(EFAULT);
        }
        if dirfd < 0 {
            return Err(EBADF);
        }
        return xattr_fd_target(dirfd as usize);
    }
    let path = match read_user_cstring(path_ptr) {
        Some(p) => p,
        None => return Err(EFAULT),
    };
    if path.is_empty() {
        return Err(ENOENT);
    }
    let full_path = match resolve_dirfd_path(dirfd, &path) {
        Some(p) => p,
        None => return Err(EBADF),
    };
    if nofollow {
        // Resolve the final component as a directory entry: that yields the
        // link inode itself rather than its target (the readlinkat trick).
        // Synthetic paths whose parent is not a plain FsNode fall through
        // to the whole-path lookup below.
        if let Some(node) = lookup_final_entry(&full_path) {
            return Ok(node);
        }
    }
    match crate::fs::lookup_checked(&full_path) {
        Ok(VNode::FsNode { node, .. }) => Ok(node),
        Ok(_) => Err(EOPNOTSUPP),
        Err(e) => Err(xattr_lookup_errno(e)),
    }
}

/// One attribute name from user memory; Linux's `import_xattr_name`
/// (ERANGE) applies to every op that takes a name.
fn xattr_read_name(name_ptr: u64) -> Result<alloc::string::String, u64> {
    let name = match read_user_cstring(name_ptr) {
        Some(n) => n,
        None => return Err(EFAULT),
    };
    if name.is_empty() || name.len() > crate::fs::vfs::XATTR_NAME_MAX {
        return Err(ERANGE);
    }
    Ok(name)
}

fn xattr_set_entry<F>(target: F, name_ptr: u64, value_ptr: u64, size: usize, flags: u32) -> u64
where
    F: FnOnce() -> Result<Arc<dyn crate::fs::vfs::FileNode>, u64>,
{
    use crate::fs::vfs::{XATTR_CREATE, XATTR_REPLACE, XATTR_SIZE_MAX};
    if flags & !(XATTR_CREATE | XATTR_REPLACE) != 0 {
        return EINVAL;
    }
    let name = match xattr_read_name(name_ptr) {
        Ok(n) => n,
        Err(e) => return e,
    };
    if size > XATTR_SIZE_MAX {
        return E2BIG;
    }
    let mut value = alloc::vec![0u8; size];
    if size > 0 && crate::memory::uaccess::copy_from_user(&mut value, value_ptr).is_err() {
        return EFAULT;
    }
    let node = match target() {
        Ok(n) => n,
        Err(e) => return e,
    };
    match crate::fs::vfs::xattr_set(&*node, &name, &value, flags) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

fn xattr_get_entry<F>(target: F, name_ptr: u64, value_ptr: u64, size: usize) -> u64
where
    F: FnOnce() -> Result<Arc<dyn crate::fs::vfs::FileNode>, u64>,
{
    let name = match xattr_read_name(name_ptr) {
        Ok(n) => n,
        Err(e) => return e,
    };
    let node = match target() {
        Ok(n) => n,
        Err(e) => return e,
    };
    let value = match crate::fs::vfs::xattr_get(&*node, &name) {
        Ok(v) => v,
        Err(e) => return e,
    };
    if size == 0 {
        // Query form: the needed length only, no user pointer touched.
        return value.len() as u64;
    }
    if size < value.len() {
        return ERANGE;
    }
    if !value.is_empty() && crate::memory::uaccess::copy_to_user(value_ptr, &value).is_err() {
        return EFAULT;
    }
    value.len() as u64
}

fn xattr_list_entry<F>(target: F, list_ptr: u64, size: usize) -> u64
where
    F: FnOnce() -> Result<Arc<dyn crate::fs::vfs::FileNode>, u64>,
{
    /// Linux `XATTR_LIST_MAX`: larger buffers are capped, and a list that
    /// does not fit the cap is E2BIG rather than ERANGE.
    const XATTR_LIST_MAX: usize = 65536;
    let node = match target() {
        Ok(n) => n,
        Err(e) => return e,
    };
    let names = crate::fs::vfs::xattr_list(&*node);
    let total: usize = names.iter().map(|n| n.len() + 1).sum();
    if size == 0 {
        return total as u64;
    }
    let cap = size.min(XATTR_LIST_MAX);
    if cap < total {
        return if size >= XATTR_LIST_MAX { E2BIG } else { ERANGE };
    }
    if total > 0 {
        let mut buf = alloc::vec::Vec::with_capacity(total);
        for n in &names {
            buf.extend_from_slice(n.as_bytes());
            buf.push(0);
        }
        if crate::memory::uaccess::copy_to_user(list_ptr, &buf).is_err() {
            return EFAULT;
        }
    }
    total as u64
}

fn xattr_remove_entry<F>(target: F, name_ptr: u64) -> u64
where
    F: FnOnce() -> Result<Arc<dyn crate::fs::vfs::FileNode>, u64>,
{
    let name = match xattr_read_name(name_ptr) {
        Ok(n) => n,
        Err(e) => return e,
    };
    let node = match target() {
        Ok(n) => n,
        Err(e) => return e,
    };
    match crate::fs::vfs::xattr_remove(&*node, &name) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

// Path forms: follow the final symlink.

pub(super) fn sys_setxattr(path_ptr: u64, name_ptr: u64, value_ptr: u64, size: usize, flags: u32) -> u64 {
    xattr_set_entry(|| xattr_path_target(AT_FDCWD, path_ptr, false, false), name_ptr, value_ptr, size, flags)
}

pub(super) fn sys_getxattr(path_ptr: u64, name_ptr: u64, value_ptr: u64, size: usize) -> u64 {
    xattr_get_entry(|| xattr_path_target(AT_FDCWD, path_ptr, false, false), name_ptr, value_ptr, size)
}

pub(super) fn sys_listxattr(path_ptr: u64, list_ptr: u64, size: usize) -> u64 {
    xattr_list_entry(|| xattr_path_target(AT_FDCWD, path_ptr, false, false), list_ptr, size)
}

pub(super) fn sys_removexattr(path_ptr: u64, name_ptr: u64) -> u64 {
    xattr_remove_entry(|| xattr_path_target(AT_FDCWD, path_ptr, false, false), name_ptr)
}

// l* forms: operate on the final entry itself, never its symlink target.

pub(super) fn sys_lsetxattr(path_ptr: u64, name_ptr: u64, value_ptr: u64, size: usize, flags: u32) -> u64 {
    xattr_set_entry(|| xattr_path_target(AT_FDCWD, path_ptr, true, false), name_ptr, value_ptr, size, flags)
}

pub(super) fn sys_lgetxattr(path_ptr: u64, name_ptr: u64, value_ptr: u64, size: usize) -> u64 {
    xattr_get_entry(|| xattr_path_target(AT_FDCWD, path_ptr, true, false), name_ptr, value_ptr, size)
}

pub(super) fn sys_llistxattr(path_ptr: u64, list_ptr: u64, size: usize) -> u64 {
    xattr_list_entry(|| xattr_path_target(AT_FDCWD, path_ptr, true, false), list_ptr, size)
}

pub(super) fn sys_lremovexattr(path_ptr: u64, name_ptr: u64) -> u64 {
    xattr_remove_entry(|| xattr_path_target(AT_FDCWD, path_ptr, true, false), name_ptr)
}

// f* forms: the fd names the inode.

pub(super) fn sys_fsetxattr(fd: usize, name_ptr: u64, value_ptr: u64, size: usize, flags: u32) -> u64 {
    xattr_set_entry(|| xattr_fd_target(fd), name_ptr, value_ptr, size, flags)
}

pub(super) fn sys_fgetxattr(fd: usize, name_ptr: u64, value_ptr: u64, size: usize) -> u64 {
    xattr_get_entry(|| xattr_fd_target(fd), name_ptr, value_ptr, size)
}

pub(super) fn sys_flistxattr(fd: usize, list_ptr: u64, size: usize) -> u64 {
    xattr_list_entry(|| xattr_fd_target(fd), list_ptr, size)
}

pub(super) fn sys_fremovexattr(fd: usize, name_ptr: u64) -> u64 {
    xattr_remove_entry(|| xattr_fd_target(fd), name_ptr)
}

// xattrat family (Linux 6.13): *at-style path/dfd forms. setxattrat and
// getxattrat take `struct xattr_args`; listxattrat and removexattrat do not
// (Linux SYSCALL_DEFINE5/4).

/// `struct xattr_args` from user memory with Linux's
/// `copy_struct_from_user` discipline: at least the VER0 struct, at most a
/// page, and trailing bytes past the known struct must be zero.
fn read_xattr_args(args_ptr: u64, argsize: usize) -> Result<XattrArgs, u64> {
    const ARGS_SIZE: usize = core::mem::size_of::<XattrArgs>();
    if argsize < ARGS_SIZE {
        return Err(EINVAL);
    }
    if argsize > 4096 {
        return Err(E2BIG);
    }
    if args_ptr == 0 || !validate_user_read_range(args_ptr, ARGS_SIZE) {
        return Err(EFAULT);
    }
    // SAFETY: the 16-byte range was validated readable above and
    // XattrArgs is repr(C) with exactly that layout.
    let args = unsafe { core::ptr::read_unaligned(args_ptr as *const XattrArgs) };
    if argsize > ARGS_SIZE {
        let mut extra = alloc::vec![0u8; argsize - ARGS_SIZE];
        if crate::memory::uaccess::copy_from_user(&mut extra, args_ptr + ARGS_SIZE as u64).is_err() {
            return Err(EFAULT);
        }
        if extra.iter().any(|&b| b != 0) {
            return Err(E2BIG);
        }
    }
    Ok(args)
}

pub(super) fn sys_setxattrat(
    dfd: i32,
    path_ptr: u64,
    at_flags: u32,
    name_ptr: u64,
    args_ptr: u64,
    argsize: usize,
) -> u64 {
    if at_flags & !(XATTR_AT_SYMLINK_NOFOLLOW | XATTR_AT_EMPTY_PATH) != 0 {
        return EINVAL;
    }
    let args = match read_xattr_args(args_ptr, argsize) {
        Ok(a) => a,
        Err(e) => return e,
    };
    let nofollow = at_flags & XATTR_AT_SYMLINK_NOFOLLOW != 0;
    let empty_ok = at_flags & XATTR_AT_EMPTY_PATH != 0;
    xattr_set_entry(
        || xattr_path_target(dfd, path_ptr, nofollow, empty_ok),
        name_ptr,
        args.value,
        args.size as usize,
        args.flags,
    )
}

pub(super) fn sys_getxattrat(
    dfd: i32,
    path_ptr: u64,
    at_flags: u32,
    name_ptr: u64,
    args_ptr: u64,
    argsize: usize,
) -> u64 {
    if at_flags & !(XATTR_AT_SYMLINK_NOFOLLOW | XATTR_AT_EMPTY_PATH) != 0 {
        return EINVAL;
    }
    let args = match read_xattr_args(args_ptr, argsize) {
        Ok(a) => a,
        Err(e) => return e,
    };
    // getxattrat carries no set flags (Linux rejects any).
    if args.flags != 0 {
        return EINVAL;
    }
    let nofollow = at_flags & XATTR_AT_SYMLINK_NOFOLLOW != 0;
    let empty_ok = at_flags & XATTR_AT_EMPTY_PATH != 0;
    xattr_get_entry(
        || xattr_path_target(dfd, path_ptr, nofollow, empty_ok),
        name_ptr,
        args.value,
        args.size as usize,
    )
}

pub(super) fn sys_listxattrat(
    dfd: i32,
    path_ptr: u64,
    at_flags: u32,
    list_ptr: u64,
    size: usize,
) -> u64 {
    if at_flags & !(XATTR_AT_SYMLINK_NOFOLLOW | XATTR_AT_EMPTY_PATH) != 0 {
        return EINVAL;
    }
    let nofollow = at_flags & XATTR_AT_SYMLINK_NOFOLLOW != 0;
    let empty_ok = at_flags & XATTR_AT_EMPTY_PATH != 0;
    xattr_list_entry(|| xattr_path_target(dfd, path_ptr, nofollow, empty_ok), list_ptr, size)
}

pub(super) fn sys_removexattrat(dfd: i32, path_ptr: u64, at_flags: u32, name_ptr: u64) -> u64 {
    if at_flags & !(XATTR_AT_SYMLINK_NOFOLLOW | XATTR_AT_EMPTY_PATH) != 0 {
        return EINVAL;
    }
    let nofollow = at_flags & XATTR_AT_SYMLINK_NOFOLLOW != 0;
    let empty_ok = at_flags & XATTR_AT_EMPTY_PATH != 0;
    xattr_remove_entry(|| xattr_path_target(dfd, path_ptr, nofollow, empty_ok), name_ptr)
}


// ── mount(2) / umount2(2) ────────────────────────────────────────────────────
