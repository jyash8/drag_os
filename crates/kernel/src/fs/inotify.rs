//! Linux `inotify` event generation.
//!
//! Shape adapted from the Ferrite reference (`fs/inotify.rs`): a global
//! `(dev, ino) -> [watch]` registry with a zero-overhead fast path
//! (`ACTIVE_WATCHES == 0` skips every VFS hook), per-instance event queues,
//! and `Weak` back-references from the registry entries to the owning
//! inotify instance so a closed fd never receives events.
//!
//! DragOS differences from Ferrite:
//! - The instance state lives in `crate::fs::vfs::InotifyState` inside
//!   `Arc<SpinLock<..>>` (the existing `VNode::Inotify` payload), and the
//!   registry holds `Weak<SpinLock<InotifyState>>`. Last-close cleanup
//!   is `InotifyState::drop` below (removes this instance's registry
//!   entries and decrements `ACTIVE_WATCHES`).
//! - Identity key is `(st_dev, ino)` where the ino component prefers
//!   `FileNode::cache_id()` when non-zero: for tmpfs that equals
//!   `st_ino` (cache_id-as-ino, stable); for ext4/ext2 it is
//!   `(fs_id << 32) | ino`, which disambiguates two mounted filesystems
//!   whose `st_dev` is uniformly 0. When both are 0 (vfat/sysfs/procfs
//!   style nodes) the key falls back to `(0, fnv1a(canonical path))`.
//!   Limitation of the fallback: a rename of such a file breaks the
//!   identity (the hash names the path, not the inode); filesystems
//!   with real inode identity are unaffected.
//! - Blocking reads park on `PendingBlock::PipeWait` (the broad pipe
//!   wake queue, woken by `push_event` via `wake_pipe_waiters`) with an
//!   unmasked-signal EINTR probe, mirroring the fsio byte-range-lock
//!   wait pattern.
//!
//! Lock order (AGENTS.md section 1): `REGISTRY` is never held across a
//! `Weak::upgrade` result's drop (upgraded `Arc`s are collected into a
//! vector that outlives the guard; dropping the last one re-enters
//! `REGISTRY` from `InotifyState::drop`), never held across
//! `wake_pipe_waiters`, and never nested with the per-instance state
//! lock, the process lock, or `mm_lock`/`FRAME_ALLOCATOR`. Producers
//! push under the state lock, drop it, then wake (the section-1
//! data-queue discipline).

use alloc::{
    collections::BTreeMap,
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};

use crate::{
    sync::spinlock::SpinLock,
    errno::sys::{EACCES, EAGAIN, EEXIST, EINTR, EINVAL, ELOOP, ENOENT, ENOTDIR},
    fs::{
        canonicalize_path, canonicalize_user,
        vfs::{FileNode, InotifyState, VNode},
        LookupError,
    },
    tasks::{block_current_thread, wake_pipe_waiters, PendingBlock},
};

pub const IN_ACCESS: u32 = 0x0000_0001;
pub const IN_MODIFY: u32 = 0x0000_0002;
pub const IN_ATTRIB: u32 = 0x0000_0004;
pub const IN_CLOSE_WRITE: u32 = 0x0000_0008;
pub const IN_CLOSE_NOWRITE: u32 = 0x0000_0010;
pub const IN_OPEN: u32 = 0x0000_0020;
pub const IN_MOVED_FROM: u32 = 0x0000_0040;
pub const IN_MOVED_TO: u32 = 0x0000_0080;
pub const IN_CREATE: u32 = 0x0000_0100;
pub const IN_DELETE: u32 = 0x0000_0200;
pub const IN_DELETE_SELF: u32 = 0x0000_0400;
pub const IN_MOVE_SELF: u32 = 0x0000_0800;
pub const IN_Q_OVERFLOW: u32 = 0x0000_4000;
pub const IN_IGNORED: u32 = 0x0000_8000;
pub const IN_ONLYDIR: u32 = 0x0100_0000;
pub const IN_DONT_FOLLOW: u32 = 0x0200_0000;
pub const IN_EXCL_UNLINK: u32 = 0x0400_0000;
pub const IN_MASK_CREATE: u32 = 0x1000_0000;
pub const IN_MASK_ADD: u32 = 0x2000_0000;
pub const IN_ISDIR: u32 = 0x4000_0000;
pub const IN_ONESHOT: u32 = 0x8000_0000;

/// Events a watch mask can subscribe to (Linux `IN_ALL_EVENTS`).
pub const IN_ALL_EVENTS: u32 = 0x0000_0fff;

/// Per-instance queue cap (Linux `max_queued_events` default).
pub const MAX_QUEUED_EVENTS: usize = 16384;

/// Watch identity: `(st_dev, ino)` as derived by `key_of_node`.
pub type WatchKey = (u64, u64);

static ACTIVE_WATCHES: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static NEXT_COOKIE: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(1);

#[inline]
pub fn has_watches() -> bool {
    ACTIVE_WATCHES.load(core::sync::atomic::Ordering::Relaxed) != 0
}

#[inline]
pub fn next_cookie() -> u32 {
    let c = NEXT_COOKIE.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    if c == 0 {
        NEXT_COOKIE.fetch_add(1, core::sync::atomic::Ordering::Relaxed)
    } else {
        c
    }
}

type StateArc = Arc<SpinLock<InotifyState>>;

struct WatchEntry {
    fd: Weak<SpinLock<InotifyState>>,
    wd: i32,
    mask: u32,
}

static REGISTRY: SpinLock<BTreeMap<WatchKey, Vec<WatchEntry>>> =
    SpinLock::new(BTreeMap::new());

/// One queued `struct inotify_event`. `name` is the leaf name without a
/// trailing NUL (empty for events on the watched object itself).
#[derive(Clone)]
pub struct InotifyEvent {
    pub wd: i32,
    pub mask: u32,
    pub cookie: u32,
    pub name: Vec<u8>,
}

impl InotifyEvent {
    pub fn padded_name_len(&self) -> usize {
        if self.name.is_empty() {
            0
        } else {
            (self.name.len() + 1 + 15) & !15
        }
    }

    pub fn wire_len(&self) -> usize {
        16 + self.padded_name_len()
    }

    /// Serialize into `out`, whose length must be exactly `wire_len()`.
    pub fn encode_to(&self, out: &mut [u8]) {
        debug_assert_eq!(out.len(), self.wire_len());
        out[0..4].copy_from_slice(&self.wd.to_le_bytes());
        out[4..8].copy_from_slice(&self.mask.to_le_bytes());
        out[8..12].copy_from_slice(&self.cookie.to_le_bytes());
        out[12..16].copy_from_slice(&(self.padded_name_len() as u32).to_le_bytes());
        if !self.name.is_empty() {
            out[16..16 + self.name.len()].copy_from_slice(&self.name);
            out[16 + self.name.len()..].fill(0);
        }
    }
}

impl Drop for InotifyState {
    /// Last `Arc` dying: scrub this instance's registry entries.
    ///
    /// SAFETY (locking): `&mut self` here proves no other thread holds
    /// the enclosing `SpinLock<InotifyState>` guard -- a live guard
    /// borrows through an `Arc` clone, so the strong count cannot be
    /// zero while one exists. Reading `self.watches` directly (instead
    /// of locking) is therefore race-free. `REGISTRY` is taken alone:
    /// no path holds `REGISTRY` and then takes the state lock, the
    /// process lock, or `SCHEDULER`, so this cannot invert section 1.
    /// `strong_count() > 0` entries belonging to *other* instances
    /// sharing a key (and a coincidental wd value) are retained.
    fn drop(&mut self) {
        if self.watches.is_empty() {
            return;
        }
        let keys: Vec<(WatchKey, i32)> = self
            .watches
            .iter()
            .map(|(&wd, &(k, _))| (k, wd))
            .collect();
        let mut removed = 0u64;
        {
            let mut reg = REGISTRY.lock();
            for (k, wd) in keys {
                if let Some(list) = reg.get_mut(&k) {
                    let before = list.len();
                    list.retain(|e| e.wd != wd || e.fd.strong_count() > 0);
                    removed += (before - list.len()) as u64;
                    if list.is_empty() {
                        reg.remove(&k);
                    }
                }
            }
        }
        if removed > 0 {
            ACTIVE_WATCHES.fetch_sub(removed, core::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// Append `ev` to an instance queue (overflow-coalesced at the cap),
/// bump the EPOLLET producer generation on an actual enqueue, then
/// wake pipe-waiters *after* dropping the state lock (section 1).
fn push_event(state: &StateArc, ev: InotifyEvent) {
    let enqueued = {
        let mut s = state.lock();
        if s.queue.len() >= MAX_QUEUED_EVENTS {
            if s.queue.back().map_or(true, |e| e.mask != IN_Q_OVERFLOW) {
                let ov = InotifyEvent {
                    wd: -1,
                    mask: IN_Q_OVERFLOW,
                    cookie: 0,
                    name: Vec::new(),
                };
                s.queued_bytes += ov.wire_len();
                s.queue.push_back(ov);
                s.in_gen += 1;
                true
            } else {
                false
            }
        } else {
            s.queued_bytes += ev.wire_len();
            s.queue.push_back(ev);
            s.in_gen += 1;
            true
        }
    };
    let _ = enqueued;
    wake_pipe_waiters();
}

/// Emit an event on the inode identified by `key`, filtered by each
/// watch's mask. `IN_ONESHOT` watches are removed from the registry
/// and receive a trailing `IN_IGNORED`.
pub fn notify(key: WatchKey, mask: u32, cookie: u32, name: &[u8]) {
    if !has_watches() {
        return;
    }
    // Collect targets under the registry lock. Upgraded `Arc`s live in
    // `targets`, which outlives the guard: dropping the final `Arc`
    // later re-enters `REGISTRY` via `InotifyState::drop`, so the Arc
    // must never be dropped while the guard is held (Ferrite pattern).
    let targets: Vec<(StateArc, i32, bool)> = {
        let mut reg = REGISTRY.lock();
        let Some(list) = reg.get_mut(&key) else {
            return;
        };
        let mut out: Vec<(StateArc, i32, bool)> = Vec::new();
        let mut removed = 0u64;
        list.retain(|w| {
            if w.fd.strong_count() == 0 {
                removed += 1;
                return false;
            }
            if (w.mask & mask & IN_ALL_EVENTS) != 0 {
                let Some(fd) = w.fd.upgrade() else {
                    removed += 1;
                    return false;
                };
                let oneshot = (w.mask & IN_ONESHOT) != 0;
                out.push((fd, w.wd, oneshot));
                if oneshot {
                    removed += 1;
                    return false;
                }
            }
            true
        });
        if list.is_empty() {
            reg.remove(&key);
        }
        if removed > 0 {
            ACTIVE_WATCHES.fetch_sub(removed, core::sync::atomic::Ordering::Relaxed);
        }
        out
    };
    for (fd, wd, oneshot) in targets {
        push_event(
            &fd,
            InotifyEvent {
                wd,
                mask,
                cookie,
                name: name.to_vec(),
            },
        );
        if oneshot {
            {
                let mut s = fd.lock();
                if let Some((k, _)) = s.watches.remove(&wd) {
                    s.key_to_wd.remove(&k);
                }
            }
            push_event(
                &fd,
                InotifyEvent {
                    wd,
                    mask: IN_IGNORED,
                    cookie: 0,
                    name: Vec::new(),
                },
            );
        }
    }
}

fn hash_path(p: &str) -> u64 {
    // FNV-1a 64; `| 1` keeps the ino component off the 0 sentinel.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in p.as_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h | 1
}

/// Identity key for a node: `(st_dev, ino)` with the ino component
/// preferring the stable `cache_id()` (see module doc), then `st_ino`,
/// then a hash of the canonicalized `fallback_path`.
pub fn key_of_node(node: &dyn FileNode, fallback_path: Option<&str>) -> Option<WatchKey> {
    let cid = node.cache_id();
    if cid != 0 {
        return Some((0, cid));
    }
    let st = node.stat();
    if st.st_ino != 0 {
        return Some((st.st_dev, st.st_ino));
    }
    fallback_path.map(|p| (0, hash_path(&canonicalize_user(p))))
}

pub fn notify_node(node: &Arc<dyn FileNode>, mask: u32, cookie: u32, name: &[u8]) {
    notify_node_fallback(node, None, mask, cookie, name);
}

pub fn notify_node_fallback(
    node: &Arc<dyn FileNode>,
    fallback_path: Option<&str>,
    mask: u32,
    cookie: u32,
    name: &[u8],
) {
    if !has_watches() {
        return;
    }
    if let Some(k) = key_of_node(node.as_ref(), fallback_path) {
        notify(k, mask, cookie, name);
    }
}

/// Split `path` into `(parent, leaf)`, tolerating a trailing slash.
/// `"/"` yields `("/", "")`.
fn split_parent_leaf(path: &str) -> (&str, &str) {
    let p = if path.len() > 1 {
        path.trim_end_matches('/')
    } else {
        path
    };
    if p == "/" || p.is_empty() {
        return ("/", "");
    }
    match p.rfind('/') {
        Some(0) => ("/", &p[1..]),
        Some(idx) => (&p[..idx], &p[idx + 1..]),
        None => ("/", p),
    }
}

fn canonical_parent(parent: &str) -> String {
    if parent.starts_with('/') {
        canonicalize_path("/", parent)
    } else {
        canonicalize_user(parent)
    }
}

/// Emit `mask` on the *parent* directory of `path`, with the leaf name
/// (the shape for CREATE/DELETE/MOVED_FROM/MOVED_TO on a directory
/// watch). `path` is whatever form the syscall layer already resolved
/// (dirfd-joined or cwd-relative); the split is on that string and the
/// parent is looked up through the same `lookup_checked` the syscalls
/// use, so root/cwd handling matches the operation just performed.
pub fn notify_parent_of(path: &str, mask: u32, cookie: u32) {
    if !has_watches() {
        return;
    }
    let (parent, leaf) = split_parent_leaf(path);
    if leaf.is_empty() {
        return;
    }
    let parent_canon = canonical_parent(parent);
    match crate::fs::lookup_checked(&parent_canon) {
        Ok(VNode::FsNode { node, .. }) => {
            if let Some(k) = key_of_node(node.as_ref(), Some(&parent_canon)) {
                notify(k, mask, cookie, leaf.as_bytes());
            }
        }
        Ok(_) => {
            notify((0, hash_path(&parent_canon)), mask, cookie, leaf.as_bytes());
        }
        Err(_) => {}
    }
}

/// Emit `mask` on the object at `path` itself (MOVE_SELF; attrib-style
/// self events use `notify_node` when the node is already in hand).
pub fn notify_self_path(path: &str, mask: u32, cookie: u32) {
    if !has_watches() {
        return;
    }
    let canon = if path.starts_with('/') {
        canonicalize_path("/", path)
    } else {
        canonicalize_user(path)
    };
    match crate::fs::lookup_checked(path) {
        Ok(VNode::FsNode { node, .. }) => {
            if let Some(k) = key_of_node(node.as_ref(), Some(&canon)) {
                notify(k, mask, cookie, &[]);
            }
        }
        Ok(_) => {
            notify((0, hash_path(&canon)), mask, cookie, &[]);
        }
        Err(_) => {}
    }
}

fn signal_pending_unmasked() -> bool {
    let Some(t) = crate::tasks::current_thread() else {
        return false;
    };
    // Each lock taken in its own statement: two `t.lock()` temporaries
    // in one expression would live until the statement ends and the
    // second would same-CPU-reenter the Thread lock (AGENTS.md 16.12).
    let proc = {
        let g = t.lock();
        g.process.clone()
    };
    let (pending, sigmask) = {
        let g = t.lock();
        (g.pending, g.sigmask)
    };
    let proc_pending = proc.lock().pending;
    ((pending | proc_pending) & !sigmask) != 0
}

/// `read(2)` on an inotify fd: pack whole events into `buf`.
///
/// Whole-event rule: if the front event does not fit in `buf` the read
/// fails `EINVAL` and consumes nothing (Linux `inotify_read`). An
/// empty queue yields `EAGAIN` when nonblocking, else parks on
/// `PipeWait` until `push_event` wakes it or an unmasked signal makes
/// it `EINTR`.
pub fn read_events(state: &StateArc, buf: &mut [u8], nonblock: bool) -> Result<usize, u64> {
    loop {
        {
            let mut s = state.lock();
            if let Some(front) = s.queue.front() {
                if front.wire_len() > buf.len() {
                    return Err(EINVAL);
                }
                let mut n = 0usize;
                while let Some(ev) = s.queue.front() {
                    let wl = ev.wire_len();
                    if n + wl > buf.len() {
                        break;
                    }
                    let ev = s.queue.pop_front().expect("front checked above");
                    ev.encode_to(&mut buf[n..n + wl]);
                    n += wl;
                    s.queued_bytes = s.queued_bytes.saturating_sub(wl);
                }
                return Ok(n);
            }
            if nonblock {
                return Err(EAGAIN);
            }
        }
        if signal_pending_unmasked() {
            return Err(EINTR);
        }
        block_current_thread(PendingBlock::PipeWait);
    }
}

/// Bytes currently queued (for `ioctl(FIONREAD)`).
pub fn queued_bytes(state: &StateArc) -> usize {
    state.lock().queued_bytes
}

/// Producer generation for EPOLLET (see `fd_edge_gens`).
pub fn in_gen(state: &StateArc) -> u64 {
    state.lock().in_gen
}

/// `inotify_add_watch` core. `path` is the user string; resolution and
/// `IN_DONT_FOLLOW` handling mirror `stat_internal_nofollow` (parent
/// lookup + leaf) for the nofollow case.
pub fn add_watch(state: &StateArc, path: &str, mask: u32) -> Result<i32, u64> {
    if (mask & IN_ALL_EVENTS) == 0 {
        return Err(EINVAL);
    }
    if (mask & IN_MASK_ADD) != 0 && (mask & IN_MASK_CREATE) != 0 {
        return Err(EINVAL);
    }
    let canon = canonicalize_user(path);
    let follow = (mask & IN_DONT_FOLLOW) == 0;

    // Resolve the target node (or a hash key for non-FsNode vnodes).
    let (key, is_dir): (Option<WatchKey>, bool) = if !follow {
        let (parent, leaf) = split_parent_leaf(&canon);
        let mut resolved = None;
        if !leaf.is_empty() && leaf != "." && leaf != ".." {
            if let Ok(VNode::FsNode { node: pnode, .. }) = crate::fs::lookup_checked(parent) {
                if let Ok(child) = pnode.lookup(leaf) {
                    resolved = Some((
                        key_of_node(child.as_ref(), Some(&canon)),
                        child.is_dir(),
                    ));
                }
            }
        }
        match resolved {
            Some(r) => r,
            None => match crate::fs::lookup_checked(path) {
                Ok(VNode::FsNode { node, .. }) => {
                    (key_of_node(node.as_ref(), Some(&canon)), node.is_dir())
                }
                Ok(VNode::Directory { .. }) => (Some((0, hash_path(&canon))), true),
                Ok(_) => (Some((0, hash_path(&canon))), false),
                Err(LookupError::Denied) => return Err(EACCES),
                Err(LookupError::Loop) => return Err(ELOOP),
                Err(_) => return Err(ENOENT),
            },
        }
    } else {
        match crate::fs::lookup_checked(path) {
            Ok(VNode::FsNode { node, .. }) => {
                (key_of_node(node.as_ref(), Some(&canon)), node.is_dir())
            }
            Ok(VNode::Directory { .. }) => (Some((0, hash_path(&canon))), true),
            Ok(_) => (Some((0, hash_path(&canon))), false),
            Err(LookupError::Denied) => return Err(EACCES),
            Err(LookupError::Loop) => return Err(ELOOP),
            Err(_) => return Err(ENOENT),
        }
    };
    let key = key.ok_or(ENOENT)?;
    if (mask & IN_ONLYDIR) != 0 && !is_dir {
        return Err(ENOTDIR);
    }

    let weak_self: Weak<SpinLock<InotifyState>> = Arc::downgrade(state);
    let (wd, new_mask, is_new) = {
        let mut s = state.lock();
        if let Some(&existing_wd) = s.key_to_wd.get(&key) {
            if (mask & IN_MASK_CREATE) != 0 {
                return Err(EEXIST);
            }
            let entry = s.watches.get_mut(&existing_wd).ok_or(ENOENT)?;
            let m = if (mask & IN_MASK_ADD) != 0 {
                entry.1 | mask
            } else {
                mask
            };
            entry.1 = m;
            (existing_wd, m, false)
        } else {
            let wd = s.next_wd;
            s.next_wd = wd.checked_add(1).unwrap_or(1);
            s.watches.insert(wd, (key, mask));
            s.key_to_wd.insert(key, wd);
            (wd, mask, true)
        }
    };

    // Registry update after dropping the state lock (never nested).
    {
        let mut reg = REGISTRY.lock();
        let list = reg.entry(key).or_default();
        if is_new {
            list.push(WatchEntry {
                fd: weak_self,
                wd,
                mask: new_mask,
            });
            ACTIVE_WATCHES.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        } else {
            for e in list.iter_mut() {
                if e.wd == wd && Weak::ptr_eq(&e.fd, &weak_self) {
                    e.mask = new_mask;
                }
            }
        }
    }
    Ok(wd)
}

/// `inotify_rm_watch` core: remove the watch, then queue `IN_IGNORED`.
pub fn rm_watch(state: &StateArc, wd: i32) -> Result<(), u64> {
    let key = {
        let mut s = state.lock();
        let Some((k, _)) = s.watches.remove(&wd) else {
            return Err(EINVAL);
        };
        s.key_to_wd.remove(&k);
        k
    };
    {
        let weak_self: Weak<SpinLock<InotifyState>> = Arc::downgrade(state);
        let mut reg = REGISTRY.lock();
        if let Some(list) = reg.get_mut(&key) {
            let before = list.len();
            list.retain(|e| !(e.wd == wd && Weak::ptr_eq(&e.fd, &weak_self)));
            let removed = (before - list.len()) as u64;
            if removed > 0 {
                ACTIVE_WATCHES.fetch_sub(removed, core::sync::atomic::Ordering::Relaxed);
            }
            if list.is_empty() {
                reg.remove(&key);
            }
        }
    }
    push_event(
        state,
        InotifyEvent {
            wd,
            mask: IN_IGNORED,
            cookie: 0,
            name: Vec::new(),
        },
    );
    Ok(())
}
