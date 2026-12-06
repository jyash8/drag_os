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

use crate::arch::sync::spinlock::SpinLock;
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
        Arc::new(Self {
            id: NEXT_MNTNS_ID.fetch_add(1, core::sync::atomic::Ordering::Relaxed),
            mounts: SpinLock::new(mounts),
            owner,
        })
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

/// PID namespace: maps global pids to namespace-local pids.
///
/// The first process in a new pid namespace is local pid 1. Internal kernel
/// scheduling keeps global pids; translation happens only at syscall and
/// procfs boundaries.
pub struct PidNamespace {
    pub id: u64,
    pub parent: Option<Arc<PidNamespace>>,
    pub members: SpinLock<BTreeMap<u64, u32>>, // global pid -> local pid
    pub next: AtomicU32,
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

    /// Register a global pid → local pid mapping. Returns the local pid.
    /// Root namespace: translation is the identity (see `to_local`), so
    /// registration is a no-op — recording sequential locals there would
    /// create dead, divergent state that nothing may read.
    pub fn register(&self, global_pid: u64) -> u32 {
        if self.parent.is_none() {
            return global_pid as u32;
        }
        let mut members = self.members.lock();
        if let Some(&local) = members.get(&global_pid) {
            return local;
        }
        let local = self.next.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        members.insert(global_pid, local);
        local
    }

    /// Remove a global pid's registration (called when the process is
    /// reaped, by every reap site). Without this, `to_local`/`to_global`
    /// keep resolving dead pids in child namespaces forever.
    pub fn unregister(&self, global_pid: u64) {
        if self.parent.is_none() {
            return;
        }
        self.members.lock().remove(&global_pid);
    }

    /// Translate a global pid to a namespace-local pid. Returns None if not a member.
    pub fn to_local(&self, global_pid: u64) -> Option<u32> {
        // Root namespace (parent chain terminated): local pid == global pid,
        // exactly as Linux. The members map assigns sequential locals, which
        // lag the global pid sequence whenever a pid was allocated without a
        // registration (e.g. sys_fork never registers) — so root translation
        // must NOT consult it, or getpid() disagrees with fork()'s return
        // value and kill(leaf_local) resolves to an unrelated global pid
        // (observed: leaf reported local 5, kill(5) hit the probe itself,
        // global pid 5, in pid1_reap_probe case 2).
        if self.parent.is_none() {
            return Some(global_pid as u32);
        }
        self.members.lock().get(&global_pid).copied()
    }

    /// Translate a namespace-local pid to a global pid. Returns None if not found.
    pub fn to_global(&self, local_pid: u32) -> Option<u64> {
        if self.parent.is_none() {
            return Some(local_pid as u64);
        }
        self.members.lock().iter().find_map(|(g, l)| if *l == local_pid { Some(*g) } else { None })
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
/// config. A new namespace owns a loopback stack and no external interface.
pub struct NetNamespace {
    pub id: u64,
    /// True only for the initial namespace (owns the virtio-net device).
    pub is_root: bool,
    /// IFF_* flags word for the loopback interface (SIOCSIFFLAGS target;
    /// fresh netns lo starts down: IFF_LOOPBACK only).
    pub lo_flags: core::sync::atomic::AtomicU32,
    pub iface: SpinLock<Option<Interface>>,
    pub sockets: SpinLock<Option<SocketSet<'static>>>,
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
            iface: SpinLock::new(None),
            sockets: SpinLock::new(None),
        })
    }

    pub fn new_child() -> Arc<Self> {
        Arc::new(Self {
            id: NEXT_NETNS_ID.fetch_add(1, core::sync::atomic::Ordering::Relaxed),
            is_root: false,
            lo_flags: core::sync::atomic::AtomicU32::new(0x8), // IFF_LOOPBACK
            iface: SpinLock::new(None),
            sockets: SpinLock::new(None),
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
