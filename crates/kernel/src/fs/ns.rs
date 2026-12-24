//! Namespace objects: user, mount, pid, uts, ipc, net, cgroup.
//!
//! Each `Process` carries one of each. `clone(CLONE_NEW*)` and `unshare(flags)`
//! create or replace them. Honest semantics: a flag that names a namespace
//! always creates a real isolation object; it never reports success while
//! doing nothing.
//!
//! Lock rule (AGENTS.md §1): namespace locks are innermost. They are taken
//! only after `process.lock()` has been dropped, and never take
//! `process.lock()` while held.

use crate::sync::spinlock::{RawSpinLock, SpinLock};
use crate::fs::mount::Mount;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use smoltcp::iface::{Interface, SocketSet};

// ────────────────────────────────────────────────────────────────────────────
// Id mapping extents (user namespace)
// ────────────────────────────────────────────────────────────────────────────

/// A contiguous id mapping extent: `len` ids starting at `inside` map to ids
/// starting at `outside`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IdExtent {
    pub inside: u32,
    pub outside: u32,
    pub len: u32,
}

/// Overflow id returned when a kernel id has no mapping into a user namespace.
pub const OVERFLOW_ID: u32 = 65534;

// ────────────────────────────────────────────────────────────────────────────
// User namespace
// ────────────────────────────────────────────────────────────────────────────

/// User namespace: uid/gid maps + capability ownership.
///
/// `owner_kuid` is the kernel uid of the process that created this userns; it
/// receives full capabilities inside this namespace (Linux semantics).
pub struct UserNamespace {
    pub id: u64,
    pub uid_map: SpinLock<Vec<IdExtent>>,
    pub gid_map: SpinLock<Vec<IdExtent>>,
    pub setgroups_allowed: AtomicBool,
    pub owner_kuid: u32,
    /// True only for the initial (root) user namespace, whose empty map is
    /// the identity mapping. A child namespace with an empty map has no
    /// mapped ids: everything resolves to OVERFLOW_ID (Linux semantics).
    pub is_root: bool,
    /// Parent namespace (None for root). Extent `outside` ids are in the
    /// parent's id space, so kuid conversion recurses through here
    /// (nested userns — bwrap creates two levels).
    pub parent: Option<Arc<UserNamespace>>,
}

/// Monotonic source of unique user-namespace IDs, in Linux's nsfs inode
/// range `0xF0000000+` so `/proc/*/ns/user` readlink yields `user:[<id>]`.
static NEXT_USRNS_ID: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0xF000_0101);

impl UserNamespace {
    /// Initial root user namespace: identity mapping (empty maps = identity),
    /// setgroups allowed, owner = root (0).
    pub fn new_root() -> Arc<Self> {
        Arc::new(Self {
            id: NEXT_USRNS_ID.fetch_add(1, core::sync::atomic::Ordering::Relaxed),
            uid_map: SpinLock::new(Vec::new()),
            gid_map: SpinLock::new(Vec::new()),
            setgroups_allowed: AtomicBool::new(true),
            owner_kuid: 0,
            is_root: true,
            parent: None,
        })
    }

    /// New child user namespace: empty maps (all ids overflow until written),
    /// setgroups denied until `/proc/self/setgroups` is written.
    pub fn new_child(owner_kuid: u32, parent: Option<Arc<UserNamespace>>) -> Arc<Self> {
        Arc::new(Self {
            id: NEXT_USRNS_ID.fetch_add(1, core::sync::atomic::Ordering::Relaxed),
            uid_map: SpinLock::new(Vec::new()),
            gid_map: SpinLock::new(Vec::new()),
            setgroups_allowed: AtomicBool::new(false),
            owner_kuid,
            is_root: false,
            parent,
        })
    }

    /// Map a kernel uid to a namespace-visible uid. Extents' `outside`
    /// ids are in the PARENT namespace's id space: convert kuid to a
    /// parent-ns id first (recursively), then apply own extents.
    /// Returns `OVERFLOW_ID` when no extent matches. An empty map is
    /// the identity mapping only for the root namespace; a child
    /// namespace with no written map has no mapped ids (all overflow).
    pub fn map_uid(&self, kuid: u32) -> u32 {
        let parent_id = match &self.parent {
            Some(p) => p.map_uid(kuid),
            None => kuid,
        };
        if parent_id == OVERFLOW_ID && self.parent.is_some() {
            return OVERFLOW_ID;
        }
        let map = self.uid_map.lock();
        if map.is_empty() {
            return if self.is_root { kuid } else { OVERFLOW_ID };
        }
        for e in map.iter() {
            if parent_id >= e.outside && parent_id < e.outside + e.len {
                return e.inside + (parent_id - e.outside);
            }
        }
        OVERFLOW_ID
    }

    /// Map a namespace-visible uid back to a kernel uid (inverse of
    /// `map_uid`, recursing through the parent chain).
    pub fn unmap_uid(&self, uid: u32) -> u32 {
        let parent_id = {
            let map = self.uid_map.lock();
            if map.is_empty() {
                return if self.is_root { uid } else { OVERFLOW_ID };
            }
            let mut found = OVERFLOW_ID;
            for e in map.iter() {
                if uid >= e.inside && uid < e.inside + e.len {
                    found = e.outside + (uid - e.inside);
                    break;
                }
            }
            found
        };
        if parent_id == OVERFLOW_ID {
            return OVERFLOW_ID;
        }
        match &self.parent {
            Some(p) => p.unmap_uid(parent_id),
            None => parent_id,
        }
    }

    /// Same for gids.
    pub fn map_gid(&self, kgid: u32) -> u32 {
        let parent_id = match &self.parent {
            Some(p) => p.map_gid(kgid),
            None => kgid,
        };
        if parent_id == OVERFLOW_ID && self.parent.is_some() {
            return OVERFLOW_ID;
        }
        let map = self.gid_map.lock();
        if map.is_empty() {
            return if self.is_root { kgid } else { OVERFLOW_ID };
        }
        for e in map.iter() {
            if parent_id >= e.outside && parent_id < e.outside + e.len {
                return e.inside + (parent_id - e.outside);
            }
        }
        OVERFLOW_ID
    }

    pub fn unmap_gid(&self, gid: u32) -> u32 {
        let parent_id = {
            let map = self.gid_map.lock();
            if map.is_empty() {
                return if self.is_root { gid } else { OVERFLOW_ID };
            }
            let mut found = OVERFLOW_ID;
            for e in map.iter() {
                if gid >= e.inside && gid < e.inside + e.len {
                    found = e.outside + (gid - e.inside);
                    break;
                }
            }
            found
        };
        if parent_id == OVERFLOW_ID {
            return OVERFLOW_ID;
        }
        match &self.parent {
            Some(p) => p.unmap_gid(parent_id),
            None => parent_id,
        }
    }
}

// ────────────────────────────────────────────────────────────────────────────
// Mount namespace
// ────────────────────────────────────────────────────────────────────────────

/// Mount namespace: a vector of mounts keyed by physical path, plus the
/// user namespace that owns it (for capability checks on mount).
/// Monotonic source of unique mount-namespace IDs, in Linux's nsfs inode
/// range `0xF0000000+` so `/proc/*/ns/mnt` readlink yields `mnt:[<id>]`.
static NEXT_MNTNS_ID: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0xF000_0001);

pub struct MountNamespace {
    pub id: u64,
    pub mounts: SpinLock<Vec<Arc<Mount>>>,
    pub owner: Arc<UserNamespace>,
}

impl MountNamespace {
    pub fn new_root(owner: Arc<UserNamespace>) -> Arc<Self> {
        Arc::new(Self {
            id: NEXT_MNTNS_ID.fetch_add(1, core::sync::atomic::Ordering::Relaxed),
            mounts: SpinLock::new(Vec::new()),
            owner,
        })
    }

    pub fn clone_from(src: &Arc<Self>, owner: Arc<UserNamespace>) -> Arc<Self> {
        let mounts = {
            let s = src.mounts.lock();
            s.iter().map(|m| Arc::clone(m)).collect()
        };
        let ns = Arc::new(Self {
            id: NEXT_MNTNS_ID.fetch_add(1, core::sync::atomic::Ordering::Relaxed),
            mounts: SpinLock::new(mounts),
            owner,
        });
        // Inherit peer groups / masters and join the shared peer lists.
        crate::fs::mount::clone_namespace_propagation(src, &ns);
        ns
    }

    /// Build a root namespace whose mount table is pre-populated (used by
    /// `ensure_root_namespace` to inherit the boot-time global mount list).
    pub fn new_root_with_mounts(mounts: Vec<Arc<Mount>>, owner: Arc<UserNamespace>) -> Arc<Self> {
        Arc::new(Self {
            id: NEXT_MNTNS_ID.fetch_add(1, core::sync::atomic::Ordering::Relaxed),
            mounts: SpinLock::new(mounts),
            owner,
        })
    }
}

/// A namespace object referenced by a `/proc/[pid]/ns/*` file descriptor.
/// `setns(2)` switches the calling process into the namespace carried here.
#[derive(Clone)]
pub enum NamespaceKind {
    Mount(Arc<MountNamespace>),
    User(Arc<UserNamespace>),
    Pid(Arc<PidNamespace>),
    Net(Arc<NetNamespace>),
}

// ────────────────────────────────────────────────────────────────────────────
// UTS namespace
// ────────────────────────────────────────────────────────────────────────────

/// UTS namespace: hostname + domainname.
pub struct UtsNamespace {
    pub hostname: SpinLock<String>,
    pub domainname: SpinLock<String>,
}

impl UtsNamespace {
    pub fn new_root() -> Arc<Self> {
        Arc::new(Self {
            hostname: SpinLock::new(String::from("dragos")),
            domainname: SpinLock::new(String::new()),
        })
    }
}

// ────────────────────────────────────────────────────────────────────────────
// PID namespace
// ────────────────────────────────────────────────────────────────────────────

/// PID namespace: maps global pids/tids to namespace-local pids.
///
/// The first process in a new pid namespace is local pid 1. Internal kernel
/// scheduling keeps global pids; translation happens only at syscall and
/// procfs boundaries.
///
/// Membership follows Linux: an entity created in namespace `N` is a member
/// of `N` and of **every ancestor** of `N`, so a reader in an ancestor sees
/// descendants while a reader in a descendant never sees ancestors. The root
/// namespace is the identity view (`to_local`/`to_global` short-circuit) and
/// stores no members.
///
/// Processes and threads share this one id space per namespace (Linux: a
/// thread's tid is a pid of the namespace). Process pids and thread tids come
/// from two independent kernel counters (`tasks::next_tid`,
/// `tasks/wait::next_pid`), so the same number can name both a process and a
/// thread; thread entries are therefore stored under a tagged key
/// (`tid_key`) so the two identity spaces can never collide in `members`.
pub struct PidNamespace {
    pub id: u64,
    pub parent: Option<Arc<PidNamespace>>,
    /// Identity key (pid, or `tid_key(tid)`) -> local pid. Never holds
    /// duplicate keys: registration is idempotent per key.
    pub members: SpinLock<BTreeMap<u64, u32>>,
    pub next: AtomicU32,
}

/// Tag separating thread tids from process pids in `members` (see
/// `PidNamespace`). Kernel pids/tids are small, so the top bit is free.
const TID_KEY: u64 = 1 << 63;

fn tid_key(global_tid: u64) -> u64 {
    global_tid | TID_KEY
}

/// Monotonic source of unique pid-namespace IDs, in Linux's nsfs inode
/// range `0xF0000000+` so `/proc/*/ns/pid` readlink yields `pid:[<id>]`.
static NEXT_PIDNS_ID: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0xF000_0201);

impl PidNamespace {
    pub fn new_root() -> Arc<Self> {
        Arc::new(Self {
            id: NEXT_PIDNS_ID.fetch_add(1, core::sync::atomic::Ordering::Relaxed),
            parent: None,
            members: SpinLock::new(BTreeMap::new()),
            next: AtomicU32::new(1),
        })
    }

    pub fn new_child(parent: Arc<PidNamespace>) -> Arc<Self> {
        Arc::new(Self {
            id: NEXT_PIDNS_ID.fetch_add(1, core::sync::atomic::Ordering::Relaxed),
            parent: Some(parent),
            members: SpinLock::new(BTreeMap::new()),
            next: AtomicU32::new(1),
        })
    }

    /// Register a process's global pid in this namespace and every ancestor.
    /// Returns the local pid in *this* namespace. Idempotent: a pid already
    /// registered returns its existing local pid (no duplicate member, no
    /// counter advance). Root is the identity view, so it stores nothing.
    pub fn register(&self, global_pid: u64) -> u32 {
        self.register_key(global_pid, None)
    }

    /// Register a thread's global tid in every namespace where `global_pid`
    /// (its process) is a member. A thread is never a member of a namespace
    /// its process is not in (a process that unshared a pid namespace stays
    /// in its old namespace until it forks). Returns the local tid in this
    /// namespace, or the global tid when this namespace has no membership.
    pub fn register_thread(&self, global_tid: u64, global_pid: u64) -> u32 {
        self.register_key(tid_key(global_tid), Some(global_pid))
    }

    fn register_key(&self, key: u64, owner_pid: Option<u64>) -> u32 {
        let local = self.register_one(key, owner_pid);
        let mut cur = self;
        loop {
            match &cur.parent {
                Some(parent) => {
                    parent.register_one(key, owner_pid);
                    cur = parent;
                }
                None => break,
            }
        }
        local
    }

    /// One namespace's share of `register_key`: allocate a local pid (once
    /// per key) unless this namespace is root or a thread's process is not a
    /// member here.
    fn register_one(&self, key: u64, owner_pid: Option<u64>) -> u32 {
        let identity = (key & !TID_KEY) as u32;
        if self.parent.is_none() {
            return identity;
        }
        let mut members = self.members.lock();
        if let Some(pid) = owner_pid {
            if !members.contains_key(&pid) {
                return identity;
            }
        }
        if let Some(&local) = members.get(&key) {
            return local;
        }
        let local = self.next.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        members.insert(key, local);
        local
    }

    /// Remove a process's registration from this namespace and every
    /// ancestor (called when the process is reaped, by every reap site).
    /// Without this, `to_local`/`to_global` keep resolving dead pids in child
    /// namespaces forever. Idempotent and never panics on a missing entry.
    pub fn unregister(&self, global_pid: u64) {
        self.unregister_key(global_pid);
    }

    /// Remove a thread's tid registration from this namespace and every
    /// ancestor (thread exit, exec sibling purge). Idempotent.
    pub fn unregister_tid(&self, global_tid: u64) {
        self.unregister_key(tid_key(global_tid));
    }

    fn unregister_key(&self, key: u64) {
        let mut cur = self;
        loop {
            if cur.parent.is_some() {
                cur.members.lock().remove(&key);
            }
            match &cur.parent {
                Some(parent) => cur = parent,
                None => break,
            }
        }
    }

    /// Translate a global pid to a namespace-local pid. Returns None if not a member.
    ///
    /// Falls back to thread identities so a caller holding a tid (procfs
    /// `/proc/<pid>/task` readdir) resolves it through the same id space. A
    /// process identity always wins over a numerically equal tid.
    pub fn to_local(&self, global_pid: u64) -> Option<u32> {
        // Root namespace (parent chain terminated): local pid == global pid,
        // exactly as Linux. The members map assigns sequential locals, which
        // lag the global pid sequence whenever an identity was allocated
        // without a registration (kernel-thread dummy processes, or a process
        // that unshared a pid namespace and has not forked yet) — so root
        // translation must NOT consult it, or getpid() disagrees with fork()'s
        // return value and kill(leaf_local) resolves to an unrelated global
        // pid (observed: leaf reported local 5, kill(5) hit the probe itself,
        // global pid 5, in pid1_reap_probe case 2).
        if self.parent.is_none() {
            return Some(global_pid as u32);
        }
        let members = self.members.lock();
        if let Some(&local) = members.get(&global_pid) {
            return Some(local);
        }
        members.get(&tid_key(global_pid)).copied()
    }

    /// Process-only translation (no thread fallback). Kernel predicates that
    /// ask "is this process a member?" must not be satisfied by a thread
    /// identity that happens to share the number.
    pub fn to_local_pid(&self, global_pid: u64) -> Option<u32> {
        if self.parent.is_none() {
            return Some(global_pid as u32);
        }
        self.members.lock().get(&global_pid).copied()
    }

    /// Translate a global thread id to a namespace-local tid. Unlike
    /// `to_local` this never falls back to a process identity: `gettid`
    /// must report the thread's own number.
    pub fn to_local_tid(&self, global_tid: u64) -> Option<u32> {
        if self.parent.is_none() {
            return Some(global_tid as u32);
        }
        self.members.lock().get(&tid_key(global_tid)).copied()
    }

    /// Translate a namespace-local pid to a global pid. Returns None if not found.
    ///
    /// Process identities only: a local that belongs to a thread must never
    /// resolve to a global tid, because callers (procfs `/proc/<n>`) look the
    /// result up in `PROCESS_TABLE`, where a tid could alias an unrelated
    /// process and fabricate a successful lookup.
    pub fn to_global(&self, local_pid: u32) -> Option<u64> {
        if self.parent.is_none() {
            return Some(local_pid as u64);
        }
        self.members.lock().iter().find_map(|(g, l)| {
            if *l == local_pid && (*g & TID_KEY) == 0 {
                Some(*g)
            } else {
                None
            }
        })
    }
}

// ────────────────────────────────────────────────────────────────────────────
// IPC namespace (placeholder — SysV IPC API not yet implemented)
// ────────────────────────────────────────────────────────────────────────────

/// IPC namespace: owns the (empty) SysV IPC tables. Isolation point for when
/// SysV IPC is added; vacuous but honest today.
pub struct IpcNamespace;

impl IpcNamespace {
    pub fn new() -> Arc<Self> {
        Arc::new(Self)
    }
}

// ────────────────────────────────────────────────────────────────────────────
// Network namespace
// ────────────────────────────────────────────────────────────────────────────

/// Network namespace: its own smoltcp interface and socket set.
///
/// The initial namespace owns the virtio-net device and the 10.0.2.15/24
/// config. A new namespace owns a loopback stack (127.0.0.1/8, ::1/128) and
/// no external interface; `net::ensure_netns_stack` builds it lazily when
/// the namespace's first socket is created.
///
/// Storage split (N10): the *initial* namespace's interface/socket set is
/// the global `net::NET`/`net::SOCKETS` statics - that is what the boot
/// path and `net::poll()` use. The fields here are the per-namespace
/// storage for every *other* namespace; `net::iface_for`/`net::sockets_for`
/// select between the two by `is_root`. They are `RawSpinLock` (not the
/// IRQ-masking `SpinLock`) so both arms hand back the same guard type and
/// so a holder stays preemptible, exactly like the global statics.
pub struct NetNamespace {
    pub id: u64,
    /// True only for the initial namespace (owns the virtio-net device).
    pub is_root: bool,
    /// IFF_* flags word for the loopback interface (SIOCSIFFLAGS target;
    /// fresh netns lo starts down: IFF_LOOPBACK only).
    pub lo_flags: core::sync::atomic::AtomicU32,
    pub iface: RawSpinLock<Option<Interface>>,
    pub sockets: RawSpinLock<Option<SocketSet<'static>>>,
}

/// Monotonic source of unique net-namespace IDs, in Linux's nsfs inode
/// range `0xF0000000+` so `/proc/*/ns/net` readlink yields `net:[<id>]`.
static NEXT_NETNS_ID: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0xF000_0301);

impl NetNamespace {
    pub fn new_root() -> Arc<Self> {
        Arc::new(Self {
            id: NEXT_NETNS_ID.fetch_add(1, core::sync::atomic::Ordering::Relaxed),
            is_root: true,
            lo_flags: core::sync::atomic::AtomicU32::new(0x8), // IFF_LOOPBACK
            iface: RawSpinLock::new(None),
            sockets: RawSpinLock::new(None),
        })
    }

    pub fn new_child() -> Arc<Self> {
        Arc::new(Self {
            id: NEXT_NETNS_ID.fetch_add(1, core::sync::atomic::Ordering::Relaxed),
            is_root: false,
            lo_flags: core::sync::atomic::AtomicU32::new(0x8), // IFF_LOOPBACK
            iface: RawSpinLock::new(None),
            sockets: RawSpinLock::new(None),
        })
    }
}

// ────────────────────────────────────────────────────────────────────────────
// Unit tests
// ────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_userns_is_identity() {
        let ns = UserNamespace::new_root();
        // Empty maps => identity mapping.
        assert_eq!(ns.map_uid(0), 0);
        assert_eq!(ns.map_uid(1000), 1000);
        assert_eq!(ns.map_gid(0), 0);
        assert_eq!(ns.unmap_uid(5), 5);
        assert_eq!(ns.unmap_gid(5), 5);
    }

    #[test]
    fn child_userns_maps_unmapped_to_overflow() {
        let ns = UserNamespace::new_child(0, None);
        // Empty child map => unmapped ids overflow.
        assert_eq!(ns.map_uid(0), OVERFLOW_ID);
        assert_eq!(ns.map_gid(0), OVERFLOW_ID);
        assert_eq!(ns.unmap_uid(0), OVERFLOW_ID);
    }

    #[test]
    fn userns_extent_mapping() {
        let ns = UserNamespace::new_child(0, None);
        // Manually insert one extent: inside 1000..2000 maps from outside 0..1000.
        ns.uid_map.lock().push(IdExtent {
            inside: 1000,
            outside: 0,
            len: 1000,
        });
        assert_eq!(ns.map_uid(0), 1000);
        assert_eq!(ns.map_uid(999), 1999);
        assert_eq!(ns.map_uid(1000), OVERFLOW_ID); // outside range
        assert_eq!(ns.unmap_uid(1000), 0);
        assert_eq!(ns.unmap_uid(1999), 999);
        assert_eq!(ns.unmap_uid(2000), OVERFLOW_ID);
    }

    #[test]
    fn root_mntns_has_owner() {
        let userns = UserNamespace::new_root();
        let mntns = MountNamespace::new_root(Arc::clone(&userns));
        assert_eq!(mntns.owner.owner_kuid, userns.owner_kuid);
        assert!(mntns.mounts.lock().is_empty());
    }

    #[test]
    fn mntns_ids_are_unique() {
        let userns = UserNamespace::new_root();
        let a = MountNamespace::new_root(Arc::clone(&userns));
        let b = MountNamespace::new_root(Arc::clone(&userns));
        assert_ne!(a.id, b.id);
    }

    #[test]
    fn mntns_clone_from_gets_unique_id() {
        let userns = UserNamespace::new_root();
        let src = MountNamespace::new_root(Arc::clone(&userns));
        let clone = MountNamespace::clone_from(&src, userns.clone());
        assert_ne!(clone.id, src.id);
    }

    #[test]
    fn new_pidns_child_is_pid1() {
        let parent = PidNamespace::new_root();
        let child = PidNamespace::new_child(Arc::clone(&parent));
        assert_eq!(child.next.load(core::sync::atomic::Ordering::Relaxed), 1);
        assert!(child.parent.is_some());
    }

    #[test]
    fn pidns_registration_chains_to_ancestors_and_dedupes() {
        let root = PidNamespace::new_root();
        let child = PidNamespace::new_child(Arc::clone(&root));
        let leaf = PidNamespace::new_child(Arc::clone(&child));
        assert_eq!(leaf.register(42), 1);
        // A process is a member of its own namespace and every ancestor.
        assert_eq!(leaf.to_local(42), Some(1));
        assert_eq!(child.to_local(42), Some(1));
        // Root stays the identity view: no member is stored there.
        assert_eq!(root.to_local(42), Some(42));
        assert!(root.members.lock().is_empty());
        // Idempotent: no second local, no counter advance, one member.
        assert_eq!(leaf.register(42), 1);
        assert_eq!(leaf.members.lock().len(), 1);
        assert_eq!(leaf.next.load(core::sync::atomic::Ordering::Relaxed), 2);
        // Unregistration walks the same chain and is safe to repeat.
        leaf.unregister(42);
        assert_eq!(leaf.to_local(42), None);
        assert_eq!(child.to_local(42), None);
        leaf.unregister(42);
    }

    #[test]
    fn pidns_tid_entries_are_tagged_and_process_lookup_stays_clean() {
        let root = PidNamespace::new_root();
        let ns = PidNamespace::new_child(Arc::clone(&root));
        assert_eq!(ns.register(7), 1);
        // tid 7 numerically equals process pid 7: a distinct identity.
        assert_eq!(ns.register_thread(7, 7), 2);
        assert_eq!(ns.to_local_tid(7), Some(2));
        assert_eq!(ns.to_local(7), Some(1)); // process identity wins
        assert_eq!(ns.to_global(1), Some(7));
        assert_eq!(ns.to_global(2), None); // a tid-local is never a process pid
        ns.unregister_tid(7);
        assert_eq!(ns.to_local_tid(7), None);
        assert_eq!(ns.to_local(7), Some(1)); // process entry untouched
    }

    #[test]
    fn pidns_thread_registers_only_where_process_is_member() {
        let root = PidNamespace::new_root();
        let a = PidNamespace::new_child(Arc::clone(&root));
        let b = PidNamespace::new_child(Arc::clone(&a));
        assert_eq!(a.register(5), 1);
        // b does not hold process 5 (it lives in a): the thread gets no
        // identity in b, but is registered in a alongside its process.
        assert_eq!(b.register_thread(9, 5), 9);
        assert_eq!(b.to_local_tid(9), None);
        assert_eq!(a.to_local_tid(9), Some(2));
        b.unregister_tid(9);
        a.unregister_tid(9);
        assert_eq!(a.to_local_tid(9), None);
    }

    #[test]
    fn pidns_descendant_is_invisible_from_child_namespace() {
        let root = PidNamespace::new_root();
        let a = PidNamespace::new_child(Arc::clone(&root));
        let b = PidNamespace::new_child(Arc::clone(&a));
        assert_eq!(a.register(10), 1);
        assert_eq!(a.to_local(10), Some(1));
        // b is a child of a: a process created in a is not visible from b.
        assert_eq!(b.to_local(10), None);
        assert_eq!(b.to_global(1), None);
    }
}

// ────────────────────────────────────────────────────────────────────────────
// Cgroup namespace: a rooted view of the one global cgroup hierarchy.
// The initial namespace roots at the hierarchy root; CLONE_NEWCGROUP
// roots the new namespace at the caller's current cgroup (Linux
// semantics). Mounting cgroup2 exposes this namespace's root.
// ────────────────────────────────────────────────────────────────────────────

pub struct CgroupNamespace {
    pub root: Arc<crate::fs::cgroup::Cgroup>,
}

impl CgroupNamespace {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            root: crate::fs::cgroup::global_root(),
        })
    }

    pub fn for_cgroup(cg: Arc<crate::fs::cgroup::Cgroup>) -> Arc<Self> {
        Arc::new(Self { root: cg })
    }
}

// ────────────────────────────────────────────────────────────────────────────
// Namespace set: one of each, carried by `Process`.
// ────────────────────────────────────────────────────────────────────────────

/// A complete set of namespaces for a process.
#[derive(Clone)]
pub struct NamespaceSet {
    pub userns: Arc<UserNamespace>,
    pub mntns: Arc<MountNamespace>,
    pub utsns: Arc<UtsNamespace>,
    pub pidns: Arc<PidNamespace>,
    pub ipcns: Arc<IpcNamespace>,
    pub netns: Arc<NetNamespace>,
    pub cgroupns: Arc<CgroupNamespace>,
}

impl NamespaceSet {
    pub fn new_root() -> Self {
        let userns = UserNamespace::new_root();
        // The root mount namespace inherits the boot-time pseudo-mounts
        // (/proc, /sys, /dev, /tmp) registered by register_pseudo_mounts.
        let mntns = crate::fs::mount::ensure_root_namespace();
        Self {
            userns: Arc::clone(&userns),
            mntns,
            utsns: UtsNamespace::new_root(),
            pidns: PidNamespace::new_root(),
            ipcns: IpcNamespace::new(),
            netns: NetNamespace::new_root(),
            cgroupns: CgroupNamespace::new(),
        }
    }

    /// Clone the root namespaces for `fork` (shared `Arc`s, copy-on-unshare).
    /// Fork inherits all namespaces from the parent; only `clone(CLONE_NEW*)`
    /// or `unshare()` replaces them.
    pub fn fork_from(src: &Self) -> Self {
        Self {
            userns: Arc::clone(&src.userns),
            mntns: MountNamespace::clone_from(&src.mntns, Arc::clone(&src.userns)),
            utsns: Arc::clone(&src.utsns),
            pidns: Arc::clone(&src.pidns),
            ipcns: Arc::clone(&src.ipcns),
            netns: Arc::clone(&src.netns),
            cgroupns: Arc::clone(&src.cgroupns),
        }
    }
}
