//! Mount table and mount/unmount primitives.
//!
//! `MOUNTS` is consulted by path resolution (`fs::mod::lookup_relative_to`)
//! before the legacy hardcoded arms. Every filesystem is a table entry.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::string::ToString;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use crate::sync::spinlock::SpinLock;
use crate::fs::tmpfs::TmpFsNode;
use crate::fs::vfs::{FileNode, FsStats, VNode, DEV_ANON, DEV_DEVTMPFS, DEV_PROC};
use crate::fs::ns::NamespaceKind;
use crate::syscalls::fsio::{
    CGROUP2_SUPER_MAGIC, EXT4_SUPER_MAGIC, MSDOS_SUPER_MAGIC, PROC_SUPER_MAGIC, SYSFS_MAGIC,
    TMPFS_MAGIC,
};
use crate::tasks::PROCESS_TABLE;

// Mount flags (Linux values, from <sys/mount.h>).
//
// These are ABI: a caller passes the number it compiled against, and a wrong
// constant does not fail — it silently selects a different branch. `MS_REC`
// and `MS_REMOUNT` in particular both decode as 16384 if either is wrong, so
// every `MS_BIND|MS_REC` mount would take the remount path.
pub const MS_RDONLY: u64 = 1;
pub const MS_NOSUID: u64 = 2;
pub const MS_NODEV: u64 = 4;
pub const MS_NOEXEC: u64 = 8;
pub const MS_SYNCHRONOUS: u64 = 16;
pub const MS_REMOUNT: u64 = 32;
pub const MS_MANDLOCK: u64 = 64;
pub const MS_DIRSYNC: u64 = 128;
pub const MS_NOSYMFOLLOW: u64 = 256;
pub const MS_NOATIME: u64 = 1 << 10;
pub const MS_NODIRATIME: u64 = 1 << 11;
pub const MS_BIND: u64 = 1 << 12;
pub const MS_MOVE: u64 = 1 << 13;
pub const MS_REC: u64 = 1 << 14;
pub const MS_SILENT: u64 = 1 << 15;
pub const MS_POSIXACL: u64 = 1 << 16;
pub const MS_UNBINDABLE: u64 = 1 << 17;
pub const MS_PRIVATE: u64 = 1 << 18;
pub const MS_SLAVE: u64 = 1 << 19;
pub const MS_SHARED: u64 = 1 << 20;
pub const MS_RELATIME: u64 = 1 << 21;
pub const MS_STRICTATIME: u64 = 1 << 24;
pub const MS_LAZYTIME: u64 = 1 << 25;
pub const MS_MGC_VAL: u64 = 0xC0ED0000;
pub const MNT_FORCE: u64 = 1;
pub const MNT_DETACH: u64 = 2;
pub const MNT_EXPIRE: u64 = 4;

/// `statfs(2)` magic for a mount's `fstype`, as Linux reports it.
///
/// The mount table is the authority -- no path-prefix guessing. This is the
/// same table `sys_statfs`/`sys_fstatfs` carry locally
/// (`syscalls/fsio/stat.rs:498`) and `fs::mount_api` mirrors
/// (`mount_api.rs:421`); the constants come from their single definition in
/// `syscalls/fsio/stat.rs`, so only the `fstype` match can drift. Keep all
/// three tables in sync (see `artifacts/abi/FS-MOUNT-ABI-FIXES.md`).
pub fn magic_for_fstype(fstype: &str) -> u64 {
    match fstype {
        "tmpfs" | "devtmpfs" => TMPFS_MAGIC,
        "sysfs" => SYSFS_MAGIC,
        "proc" => PROC_SUPER_MAGIC,
        "cgroup2" => CGROUP2_SUPER_MAGIC,
        "vfat" => MSDOS_SUPER_MAGIC,
        _ => EXT4_SUPER_MAGIC,
    }
}

/// What a mount entry's root points at.
///
/// `Fs` is a full filesystem tree (ext4, tmpfs, ...).
/// `VNode` is a single pre-resolved vnode (file bind mount, e.g. /dev/null).
/// `Proc` / `Dev` are pseudo-filesystem dispatchers resolved on demand.
#[derive(Clone)]
pub enum MountRoot {
    Fs(Arc<dyn FileNode>),
    VNode(VNode),
    Proc,
    Dev,
}

pub struct Mount {
    pub mountpoint: String,
    pub root: MountRoot,
    pub fstype: &'static str,
    pub source: Option<String>,
    /// Stored mount flags (nosuid/nodev/noexec/readonly).
    pub flags: u64,
    pub open_count: AtomicUsize,
    /// Stack layer this mount belongs to (0 = the live root layer).
    ///
    /// `pivot_root(".", ".")` does not move the old tree to a *path*; it stacks
    /// the whole old tree on top of the new root at `/`, and the following
    /// `umount2(".", MNT_DETACH)` detaches that entire layer in one call. Since
    /// this table stores each mount separately, the layer id is what lets one
    /// `umount2("/")` remove every entry the old tree contributed instead of
    /// only the topmost `/`.
    pub layer: u32,
    /// Stable mount identity (Linux's `mnt_id`).
    ///
    /// Assigned by `mount_add` (or explicitly by constructors that bypass it)
    /// from a monotonic global counter and **never reused**. It is preserved
    /// across every rebuild of a mount entry (`set_mount_flags`,
    /// `pivot_mounts`) and across `move_mount`, because statmount/listmount and
    /// a client's remembered id must keep naming the same mount object even
    /// when the flat table entry is replaced. `0` means "unassigned"; a mount
    /// reaching the table with 0 gets a fresh id.
    pub id: u64,
}

/// Source of `Mount::id` values: monotonic and global, never reused.
static NEXT_MNT_ID: AtomicU64 = AtomicU64::new(1);

/// Allocate a fresh mount id (see `Mount::id`).
pub fn alloc_mount_id() -> u64 {
    NEXT_MNT_ID.fetch_add(1, Ordering::Relaxed)
}

// ── Mount propagation (Linux shared subtrees) ─────────────────────────────
//
// Linux gives a mount three independent propagation properties
// (`fs/pnode.h`): a peer group (`mnt_group_id`), a master peer group
// (`mnt_master`) and an unbindable flag (`MNT_UNBINDABLE`). Copies of one
// mount in different namespaces are peers; a slave receives events from its
// master group without sending any back.
//
// The state lives in two global side tables keyed by mount id rather than in
// a `Mount` field, because `Mount` is built by struct literals in five other
// files (`fs/mod.rs`, `syscalls/fsio/mount.rs`) outside this file's ownership:
// a new field would not compile until every literal site is touched. Mount
// ids are stable across every rebuild of a table entry (`rebuilt_mount`,
// `pivot_mounts`, `move_mount` keep `Mount::id`), so an id-keyed table
// survives exactly the operations a field would.
//
// Locking (AGENTS.md §1): `PROPAGATION` and `PEER_GROUPS` are leaf spinlocks,
// taken in that order, and are *never* held together with a namespace's
// `mounts` lock: every operation below copies the ids it needs out of the
// mount table, drops that lock, then updates the propagation tables (and
// re-locks the table to insert). `PROPAGATION` is always taken before
// `PEER_GROUPS` when both are needed.

/// One mount's propagation state (Linux `mnt_group_id`, `mnt_master`,
/// `MNT_UNBINDABLE`).
///
/// `Default` is a private mount: no peer group, no master, bindable.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Propagation {
    /// Peer group id this mount is a member of (Linux `mnt_group_id`).
    /// `0` = the mount is not shared.
    pub peer_group: u64,
    /// Peer group this mount receives mount/umount events from (Linux
    /// `mnt_master`). `0` = the mount is not a slave.
    pub master: u64,
    /// Linux `MNT_UNBINDABLE`: the mount is excluded from bind mounts and
    /// from propagation.
    pub unbindable: bool,
}

impl Propagation {
    /// The `MS_*` propagation word `statmount(2)` reports in
    /// `mnt_propagation` (Linux `mnt_to_propagation_flags`): every relation
    /// that is set, or `MS_PRIVATE` when there is none.
    pub fn type_mask(&self) -> u64 {
        let mut mask = 0;
        if self.peer_group != 0 {
            mask |= MS_SHARED;
        }
        if self.master != 0 {
            mask |= MS_SLAVE;
        }
        if self.unbindable {
            mask |= MS_UNBINDABLE;
        }
        if mask == 0 {
            MS_PRIVATE
        } else {
            mask
        }
    }

    /// True when the mount is a member of a peer group.
    pub fn is_shared(&self) -> bool {
        self.peer_group != 0
    }

    /// True when the mount receives events from a master group.
    pub fn is_slave(&self) -> bool {
        self.master != 0
    }
}

/// Per-(namespace, mount) propagation state.
///
/// Keyed by the pair, not by mount id alone: `MountNamespace::clone_from`
/// shares `Arc<Mount>` entries between a namespace and its child (same mount
/// id), while Linux gives each namespace its own mount copies. A propagation
/// change made in the child must not leak into the parent, and the mount id
/// alone cannot tell the two views apart.
static PROPAGATION: SpinLock<BTreeMap<(u64, u64), Propagation>> =
    SpinLock::new(BTreeMap::new());

/// One member of a shared peer group: the namespace holding the mount and the
/// mount id in that namespace's table.
#[derive(Clone)]
struct Peer {
    /// Weak so the registry never keeps a namespace -- nor a cycle
    /// (namespace -> mounts -> registry -> namespace) -- alive.
    ns: Weak<MountNamespace>,
    /// Namespace id, cached so membership tests never upgrade (and drop) an
    /// `Arc<MountNamespace>` while the propagation tables are held.
    ns_id: u64,
    mount_id: u64,
}

/// Peer-group membership (Linux's `mnt_share` lists), keyed by group id.
/// Dead namespace entries are pruned lazily by [`peer_locations`].
static PEER_GROUPS: SpinLock<BTreeMap<u64, Vec<Peer>>> = SpinLock::new(BTreeMap::new());

/// Source of peer-group ids (Linux `mnt_group_id`): monotonic, never reused.
static NEXT_PEER_GROUP: AtomicU64 = AtomicU64::new(1);

fn alloc_peer_group() -> u64 {
    NEXT_PEER_GROUP.fetch_add(1, Ordering::Relaxed)
}

/// Propagation state of `mount_id` as seen from namespace `ns_id`.
/// An unknown mount is private (`Propagation::default`).
pub fn propagation_of(ns_id: u64, mount_id: u64) -> Propagation {
    PROPAGATION
        .lock()
        .get(&(ns_id, mount_id))
        .copied()
        .unwrap_or_default()
}

/// Store `p` for `(ns_id, mount_id)`; the private default is stored as an
/// absent entry so the table only ever holds real relations.
fn store_propagation(ns_id: u64, mount_id: u64, p: Propagation) {
    let mut table = PROPAGATION.lock();
    if p == Propagation::default() {
        table.remove(&(ns_id, mount_id));
    } else {
        table.insert((ns_id, mount_id), p);
    }
}

/// `(mnt_propagation, mnt_peer_group, mnt_master, propagate_from)` for
/// `statmount(2)` (Linux `mnt_to_propagation_flags` and friends).
/// `propagate_from` stays 0: the flat table has no mount tree to walk up.
pub fn propagation_fields(ns_id: u64, mount_id: u64) -> (u64, u64, u64, u64) {
    let p = propagation_of(ns_id, mount_id);
    (p.type_mask(), p.peer_group, p.master, 0)
}

/// Register `(ns, mount_id)` as a member of `group` (idempotent).
fn peer_add(group: u64, ns: &Arc<MountNamespace>, mount_id: u64) {
    let mut groups = PEER_GROUPS.lock();
    let peers = groups.entry(group).or_insert_with(Vec::new);
    let dup = peers
        .iter()
        .any(|p| p.mount_id == mount_id && p.ns_id == ns.id);
    if !dup {
        peers.push(Peer {
            ns: Arc::downgrade(ns),
            ns_id: ns.id,
            mount_id,
        });
    }
}

/// Live peers of `group` as `(namespace, mount id)`, pruning entries whose
/// namespace has died.
fn peer_locations(group: u64) -> Vec<(Arc<MountNamespace>, u64)> {
    let mut groups = PEER_GROUPS.lock();
    let mut out: Vec<(Arc<MountNamespace>, u64)> = Vec::new();
    if let Some(peers) = groups.get_mut(&group) {
        peers.retain(|p| match p.ns.upgrade() {
            Some(n) => {
                out.push((n, p.mount_id));
                true
            }
            None => false,
        });
    }
    out
}

/// Remove `(ns_id, mount_id)` from every peer group.
///
/// A group that loses its last member is destroyed and mounts that were
/// slaves of it become private: Linux's `change_mnt_propagation` transfers
/// the slave list to the next peer, and with no peer left there is nothing to
/// transfer to.
fn peer_leave(ns_id: u64, mount_id: u64) {
    let mut prop = PROPAGATION.lock();
    let mut groups = PEER_GROUPS.lock();
    let mut emptied: Vec<u64> = Vec::new();
    for (gid, peers) in groups.iter_mut() {
        peers.retain(|p| !(p.mount_id == mount_id && p.ns_id == ns_id));
        if peers.is_empty() {
            emptied.push(*gid);
        }
    }
    for gid in emptied {
        groups.remove(&gid);
        for p in prop.values_mut() {
            if p.master == gid {
                p.master = 0;
            }
        }
    }
}

/// The propagation matrix: `cur` after a request for `kind` (exactly one of
/// `MS_SHARED`/`MS_PRIVATE`/`MS_SLAVE`/`MS_UNBINDABLE`), plus whether a fresh
/// peer group id must be allocated and registered.
///
/// Mirrors Linux `change_mnt_propagation` (`fs/pnode.c`):
/// - `MS_SHARED` keeps an existing group (and any master: a mount can be
///   shared *and* slave) and clears unbindable (`set_mnt_shared`);
/// - any other request first leaves the peer group -- the group becomes the
///   master for `MS_SLAVE`, and `MS_PRIVATE`/`MS_UNBINDABLE` clear it;
/// - `MS_SLAVE` on a mount that is neither shared nor slave is a no-op
///   (there is no group to become a slave of);
/// - `MS_PRIVATE` clears unbindable too; `MS_UNBINDABLE` sets it.
pub fn propagation_matrix(cur: Propagation, kind: u64) -> (Propagation, bool) {
    match kind {
        MS_SHARED => (
            Propagation {
                peer_group: cur.peer_group,
                master: cur.master,
                unbindable: false,
            },
            cur.peer_group == 0,
        ),
        MS_SLAVE => {
            if cur.peer_group != 0 {
                (
                    Propagation {
                        peer_group: 0,
                        master: cur.peer_group,
                        unbindable: cur.unbindable,
                    },
                    false,
                )
            } else {
                (cur, false)
            }
        }
        MS_PRIVATE => (Propagation::default(), false),
        MS_UNBINDABLE => (
            Propagation {
                peer_group: 0,
                master: 0,
                unbindable: true,
            },
            false,
        ),
        _ => (cur, false),
    }
}

/// Apply one propagation request to one mount in `ns`.
fn apply_propagation(ns: &Arc<MountNamespace>, mount_id: u64, kind: u64) {
    let cur = propagation_of(ns.id, mount_id);
    let (mut next, need_group) = propagation_matrix(cur, kind);
    if cur.peer_group != 0 && next.peer_group != cur.peer_group {
        peer_leave(ns.id, mount_id);
        // Linux keeps the old master when the peer group had no other
        // member to transfer the slave relation to (`mnt_release_group_id`
        // leaves `m` as it was); otherwise the group just left becomes the
        // master (MS_SLAVE).
        if kind == MS_SLAVE && !PEER_GROUPS.lock().contains_key(&cur.peer_group) {
            next.master = cur.master;
        }
    }
    if need_group {
        next.peer_group = alloc_peer_group();
    }
    store_propagation(ns.id, mount_id, next);
    if next.peer_group != 0 {
        peer_add(next.peer_group, ns, mount_id);
    }
}

/// Apply `mount(2)`/`mount_setattr(2)` propagation flags to the mount subtree
/// rooted at `canonical` in `ns` (Linux `do_change_type`).
///
/// Exactly one of `MS_SHARED`/`MS_PRIVATE`/`MS_SLAVE`/`MS_UNBINDABLE` is
/// required; `MS_REC` applies the change to the whole subtree; `MS_SILENT` is
/// accepted and ignored. The target must be a mountpoint (Linux
/// `path_mounted`), i.e. resolve to a mount with no remaining path.
///
/// AGENTS.md §12 is preserved: the target is found with `resolve_mount_in`'s
/// longest-match/last-on-tie rule, and nothing here reorders the mount table.
pub fn set_propagation_in(
    ns: &Arc<MountNamespace>,
    canonical: &str,
    flags: u64,
) -> Result<(), u64> {
    // Old glibc ORs the mount magic into mount(2) flags; Linux strips it
    // before do_mount (`MS_MGC_MSK`), so a MS_SHARED|MS_MGC_VAL call must not
    // be rejected as carrying an unknown bit.
    let flags = if (flags & 0xffff_0000) == MS_MGC_VAL {
        flags & !0xffff_0000
    } else {
        flags
    };
    let kind = flags & (MS_SHARED | MS_PRIVATE | MS_SLAVE | MS_UNBINDABLE);
    // Linux `flags_to_propagation_type`: no other bits, exactly one type.
    if kind.count_ones() != 1 {
        return Err(crate::errno::sys::EINVAL);
    }
    if flags & !(MS_REC | MS_SILENT | kind) != 0 {
        return Err(crate::errno::sys::EINVAL);
    }
    let (target, rel) = match resolve_mount_in(ns, canonical) {
        Some(x) => x,
        None => return Err(crate::errno::sys::EINVAL),
    };
    if !rel.is_empty() {
        return Err(crate::errno::sys::EINVAL);
    }
    let recursive = flags & MS_REC != 0;
    let ids: Vec<u64> = {
        let mounts = ns.mounts.lock();
        mounts
            .iter()
            .filter(|m| {
                m.id == target.id
                    || (recursive
                        && (m.mountpoint == target.mountpoint
                            || fs_core::path::covers(&target.mountpoint, &m.mountpoint)))
            })
            .map(|m| m.id)
            .collect()
    };
    for id in ids {
        apply_propagation(ns, id, kind);
    }
    Ok(())
}

/// [`set_propagation_in`] against the caller's namespace.
pub fn set_propagation(canonical: &str, flags: u64) -> Result<(), u64> {
    let ns = current_ns();
    set_propagation_in(&ns, canonical, flags)
}

/// Seed namespace `dst`'s propagation state from `src` after a namespace
/// clone (`MountNamespace::clone_from`).
///
/// The child starts with the same peer groups and masters as the parent
/// (Linux `copy_mnt_ns` keeps `mnt_group_id`/`mnt_master` and links the copies
/// into the same peer lists), and both namespaces become peer locations of
/// every group they share -- that is what makes propagation cross
/// `CLONE_NEWNS`.
///
/// This must be called by `MountNamespace::clone_from` after the new
/// namespace is built (hunk in `artifacts/fs/MOUNT-PROPAGATION.md`). It takes
/// only the leaf propagation tables, never a namespace mount list, so it is
/// safe to call under the caller's `process.lock()`.
pub fn clone_namespace_propagation(src: &Arc<MountNamespace>, dst: &Arc<MountNamespace>) {
    if src.id == dst.id {
        return;
    }
    let entries: Vec<(u64, Propagation)> = {
        let mut table = PROPAGATION.lock();
        let entries: Vec<(u64, Propagation)> = table
            .iter()
            .filter(|((ns, _), _)| *ns == src.id)
            .map(|((_, mid), p)| (*mid, *p))
            .collect();
        for (mid, p) in entries.iter() {
            table.insert((dst.id, *mid), *p);
        }
        entries
    };
    // Register the child as a peer of every group it inherited. Done after
    // the table guard is released (PEER_GROUPS is only ever taken after
    // PROPAGATION, never while an iterator over it is live).
    for (mid, p) in entries {
        if p.peer_group != 0 {
            peer_add(p.peer_group, dst, mid);
        }
    }
}


/// Outcome of resolving a path under a mount.
pub enum MountResolve {
    /// The path resolved to this vnode.
    Found(VNode),
    /// A symlink with an absolute target was reached. The target (with the
    /// remaining components appended) must be resolved against the process
    /// root, which is outside this mount's namespace.
    Absolute(String),
    /// No such entry under this mount.
    NotFound,
    /// The walk was denied by `may_search` on a directory (DAC search check).
    Denied,
    /// More than MAXSYMLINKS links were followed (Linux ELOOP).
    Eloop,
}

/// Linux's symlink-following budget for one path lookup (`MAXSYMLINKS`,
/// fs/namei.c): a walk that follows more links than this is ELOOP.
///
/// `Mount::resolve` counts every link it splices back into the pending path;
/// the legacy walk in `fs/mod.rs` counts its own re-entries. The cap is
/// shared here so both use the same number. Today an exhausted budget still
/// surfaces as `MountResolve::NotFound`; mapping it to ELOOP needs the
/// `MountResolve`/`LookupError` variants described in
/// `artifacts/abi/PATH-ABI-FIXES.md`.
pub const MAXSYMLINKS: u32 = 40;

impl Mount {
    /// Resolve `rel` (path components relative to the mount point) to a VNode.
    ///
    /// Symlinks are followed, as they must be: `/bin/bwrap` is a link to
    /// `/usr/bin/bwrap`, and stopping at the link inode hands callers a
    /// 14-byte file whose "contents" are the link target. A relative link is
    /// spliced back into the pending path and walked again from this mount's
    /// root; an absolute one cannot be resolved here (it names the process
    /// root, which may be a different mount), so it is returned for the caller.
    pub fn resolve<F>(&self, rel: &str, may_search: F) -> MountResolve
    where
        F: Fn(&dyn FileNode) -> Result<(), crate::fs::LookupError>,
    {
        let mut pending: Vec<String> = rel
            .split('/')
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();
        match &self.root {
            // Bind mounts of a directory node resolve their subtree like
            // Fs mounts (previously VNode mounts resolved only the exact
            // mountpoint, so every child path under a bind — e.g.
            // /newroot/proc after pivot — returned NotFound).
            MountRoot::Fs(_) | MountRoot::VNode(VNode::FsNode { .. }) => {
                let node: Arc<dyn FileNode> = match &self.root {
                    MountRoot::Fs(n) => n.clone(),
                    MountRoot::VNode(VNode::FsNode { node, .. }) => node.clone(),
                    _ => unreachable!(),
                };
                let mut current: Arc<dyn FileNode> = node.clone();
                let mut depth = 0u32;
                let mut i = 0usize;
                while i < pending.len() {
                    let part = pending[i].clone();
                    if part == "." {
                        pending.remove(i);
                        continue;
                    }
                    if part == ".." {
                        // `rel` is canonicalised, so this only appears inside a
                        // spliced relative link target. Drop the parent.
                        pending.remove(i);
                        if i > 0 {
                            pending.remove(i - 1);
                        }
                        current = node.clone();
                        i = 0;
                        continue;
                    }
                    // DAC: we descend through `current` to look up `part`, so
                    // the caller must be able to search it. The tail walk in
                    // `lookup_relative_to_checked_inner` does this check too,
                    // but that path is unreachable for paths served by this
                    // mount table — so the mount table path needs it here.
                    if let Err(_) = may_search(&*current) {
                        return MountResolve::Denied;
                    }
                    let next = match current.lookup(&part) {
                        Ok(n) => n,
                        Err(_) => return MountResolve::NotFound,
                    };
                    if let Ok(target) = next.read_link() {
                        if depth >= MAXSYMLINKS {
                            return MountResolve::Eloop;
                        }
                        depth += 1;
                        let rest: Vec<String> = pending[i + 1..].to_vec();
                        if target.starts_with('/') {
                            let mut abs = target;
                            for r in rest {
                                if !abs.ends_with('/') {
                                    abs.push('/');
                                }
                                abs.push_str(&r);
                            }
                            return MountResolve::Absolute(abs);
                        }
                        let mut spliced: Vec<String> = pending[..i].to_vec();
                        for t in target.split('/') {
                            if t.is_empty() || t == "." {
                                continue;
                            }
                            if t == ".." {
                                spliced.pop();
                            } else {
                                spliced.push(String::from(t));
                            }
                        }
                        spliced.extend(rest);
                        pending = spliced;
                        current = node.clone();
                        i = 0;
                        continue;
                    }
                    current = next;
                    i += 1;
                }
                MountResolve::Found(VNode::FsNode {
                    node: current,
                    cursor: 0,
                })
            }
            MountRoot::VNode(vnode) => {
                if pending.is_empty() {
                    MountResolve::Found(vnode.clone())
                } else {
                    MountResolve::NotFound
                }
            }
            MountRoot::Proc => match crate::fs::procfs::resolve_proc(rel) {
                Some(pf) => match &pf.node {
                    // Namespace symlinks expose a VNode::Namespace so that
                    // setns(2) can extract the underlying namespace object.
                    crate::fs::procfs::ProcNode::SelfNsEntry { name, target_ino: _ }
                        if matches!(name.as_str(), "mnt" | "user" | "pid" | "net") =>
                    {
                        let thread = match crate::tasks::current_thread() {
                            Some(t) => t,
                            None => return MountResolve::NotFound,
                        };
                        let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
                        let kind = match name.as_str() {
                            "mnt" => NamespaceKind::Mount(p.namespaces.mntns.clone()),
                            "user" => NamespaceKind::User(p.namespaces.userns.clone()),
                            "pid" => NamespaceKind::Pid(p.namespaces.pidns.clone()),
                            "net" => NamespaceKind::Net(p.namespaces.netns.clone()),
                            _ => unreachable!(),
                        };
                        MountResolve::Found(VNode::Namespace(kind))
                    }
                    crate::fs::procfs::ProcNode::PidNsEntry { pid, name, .. }
                        if matches!(name.as_str(), "mnt" | "user" | "pid" | "net") =>
                    {
                        let target = PROCESS_TABLE
                            .lock()
                            .get(pid)
                            .map(|p| Arc::clone(p));
                        let target = match target {
                            Some(t) => t,
                            None => return MountResolve::NotFound,
                        };
                        let p = target.lock();
                        let kind = match name.as_str() {
                            "mnt" => NamespaceKind::Mount(p.namespaces.mntns.clone()),
                            "user" => NamespaceKind::User(p.namespaces.userns.clone()),
                            "pid" => NamespaceKind::Pid(p.namespaces.pidns.clone()),
                            "net" => NamespaceKind::Net(p.namespaces.netns.clone()),
                            _ => unreachable!(),
                        };
                        MountResolve::Found(VNode::Namespace(kind))
                    }
                    crate::fs::procfs::ProcNode::SelfFd { fd } => {
                        let thread = match crate::tasks::current_thread() {
                            Some(t) => t,
                            None => return MountResolve::NotFound,
                        };
                        let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
                        if let Some(Some(slot)) = p.fd_table.get(*fd) {
                            let vnode = slot.lock().clone_vnode();
                            MountResolve::Found(vnode)
                        } else {
                            MountResolve::NotFound
                        }
                    }
                    crate::fs::procfs::ProcNode::SelfExe => {
                        let thread = match crate::tasks::current_thread() {
                            Some(t) => t,
                            None => return MountResolve::NotFound,
                        };
                        let exe_path = crate::tasks::thread_process(&thread).lock().exe_path.clone();
                        if !exe_path.is_empty() {
                            if let Some(vnode) = crate::fs::lookup(&exe_path) {
                                MountResolve::Found(vnode)
                            } else {
                                MountResolve::NotFound
                            }
                        } else {
                            MountResolve::NotFound
                        }
                    }
                    // exe/cwd/root symlinks (self + per-pid): opening
                    // them traverses to the target, like Linux.
                    crate::fs::procfs::ProcNode::PidExe { pid }
                    | crate::fs::procfs::ProcNode::PidCwd { pid }
                    | crate::fs::procfs::ProcNode::PidRoot { pid } => {
                        let target = PROCESS_TABLE.lock().get(pid).cloned();
                        let path = match target {
                            Some(t) => {
                                let p = t.lock();
                                match &pf.node {
                                    crate::fs::procfs::ProcNode::PidExe { .. } => p.exe_path.clone(),
                                    crate::fs::procfs::ProcNode::PidCwd { .. } => p.cwd.clone(),
                                    _ => {
                                        let r = p.root.clone();
                                        if r.is_empty() { "/".to_string() } else { r }
                                    }
                                }
                            }
                            None => return MountResolve::NotFound,
                        };
                        if !path.is_empty() {
                            if let Some(vnode) = crate::fs::lookup(&path) {
                                MountResolve::Found(vnode)
                            } else {
                                MountResolve::NotFound
                            }
                        } else {
                            MountResolve::NotFound
                        }
                    }
                    crate::fs::procfs::ProcNode::SelfCwd
                    | crate::fs::procfs::ProcNode::SelfRoot => {
                        let thread = match crate::tasks::current_thread() {
                            Some(t) => t,
                            None => return MountResolve::NotFound,
                        };
                        let path = {
                            let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
                            match &pf.node {
                                crate::fs::procfs::ProcNode::SelfCwd => p.cwd.clone(),
                                _ => {
                                    let r = p.root.clone();
                                    if r.is_empty() { "/".to_string() } else { r }
                                }
                            }
                        };
                        if let Some(vnode) = crate::fs::lookup(&path) {
                            MountResolve::Found(vnode)
                        } else {
                            MountResolve::NotFound
                        }
                    }
                    _ => MountResolve::Found(VNode::FsNode {
                        node: Arc::new(pf),
                        cursor: 0,
                    }),
                },
                None => MountResolve::NotFound,
            },
            MountRoot::Dev => MountResolve::NotFound, // resolved by legacy arms in fs::mod::lookup
        }
    }

    /// Returns true if writes through this mount are refused (readonly bind/remount).
    pub fn is_readonly(&self) -> bool {
        self.flags & MS_RDONLY != 0
    }

    /// Device id of the filesystem instance this mount exposes.
    ///
    /// Every inode of one filesystem instance reports the same `st_dev`
    /// (see the st_dev notes in `fs/vfs.rs`), so it is the identity that
    /// decides whether two mount entries share a superblock -- which is
    /// what a read-only remount has to check (Linux `sb->s_mounts`).
    pub fn fs_dev(&self) -> u64 {
        match &self.root {
            MountRoot::Fs(node) => node.stat().st_dev,
            MountRoot::VNode(v) => v.statfs().f_fsid,
            MountRoot::Proc => DEV_PROC,
            MountRoot::Dev => DEV_DEVTMPFS,
        }
    }

    /// `statfs(2)` view of this mount: type from the mount table, geometry
    /// from the root filesystem (where it can be counted), flags from the
    /// stored per-mount flags.
    pub fn statfs(&self) -> FsStats {
        let mut s = root_statfs(&self.root);
        // The mount table names the filesystem: a tmpfs root node cannot
        // tell whether it was mounted as tmpfs, devtmpfs or sysfs, and a
        // bind mount's synthetic "bind" type names no filesystem at all,
        // so there the root's own identification wins when it has one.
        if (self.fstype != "bind" && self.fstype != "unknown") || s.f_type == 0 {
            s.f_type = magic_for_fstype(self.fstype);
        }
        if s.f_fsid == 0 {
            s.f_fsid = self.fs_dev();
        }
        s.f_flags = self.statfs_flags();
        s
    }

    /// `f_flags` for `statfs(2)`: the ST_* subset of the mount flags.
    ///
    /// ST_* values (`<sys/vfs.h>`) coincide with the MS_* ones for every
    /// flag except atime: `ST_RELATIME` is 4096 while `MS_RELATIME` is
    /// `1 << 21`, so the flags cannot simply be passed through.
    fn statfs_flags(&self) -> u64 {
        const ST_MASK: u64 = MS_RDONLY
            | MS_NOSUID
            | MS_NODEV
            | MS_NOEXEC
            | MS_SYNCHRONOUS
            | MS_MANDLOCK
            | MS_NOATIME
            | MS_NODIRATIME;
        const ST_RELATIME: u64 = 4096;
        let mut f = self.flags & ST_MASK;
        if self.flags & MS_RELATIME != 0 {
            f |= ST_RELATIME;
        }
        f
    }
}

/// Filesystem geometry for a mount root.
///
/// ext4 is the one filesystem whose counters are reachable from here:
/// `Ext4Node` exposes its `Ext4Fs` (`ext4/mod.rs:1990`) and the superblock
/// counters are public. Every other driver keeps them private (`tmpfs`
/// page map, `VfatFs::free_count`, the ext2 superblock), so their roots keep
/// the honest zero-block default until their own `statfs` override lands --
/// exact hook locations are in `artifacts/abi/FS-MOUNT-ABI-FIXES.md`.
fn root_statfs(root: &MountRoot) -> FsStats {
    match root {
        MountRoot::Proc => FsStats::pseudo(PROC_SUPER_MAGIC, DEV_PROC),
        MountRoot::Dev => FsStats::pseudo(TMPFS_MAGIC, DEV_DEVTMPFS),
        // A bind mount's root is a pre-resolved vnode; the filesystem behind
        // it is the same as for a MountRoot::Fs root, so it gets the same
        // per-filesystem accounting.
        MountRoot::Fs(node) | MountRoot::VNode(VNode::FsNode { node, .. }) => node_statfs(node),
        MountRoot::VNode(v) => v.statfs(),
    }
}

/// Per-filesystem `statfs` for one resolved root node.
fn node_statfs(node: &Arc<dyn FileNode>) -> FsStats {
    if let Some(e) = node.as_any().downcast_ref::<crate::fs::ext4::Ext4Node>() {
        let sb = e.fs.superblock.lock();
        let bsize = e.fs.block_size as u64;
        let blocks = sb.blocks_count();
        let bfree = sb.free_blocks_count();
        // The 5% reserved pool is unavailable to unprivileged writers,
        // which is what f_bavail means (Linux ext4_statfs subtracts
        // s_r_blocks_count for non-root callers; there is no capability
        // split here).
        let reserved = ((sb.r_blocks_count_hi as u64) << 32) | sb.r_blocks_count_lo as u64;
        return FsStats {
            f_type: EXT4_SUPER_MAGIC,
            f_bsize: bsize,
            f_frsize: bsize,
            f_blocks: blocks,
            f_bfree: bfree,
            f_bavail: bfree.saturating_sub(reserved),
            f_files: sb.inodes_count as u64,
            f_ffree: sb.free_inodes_count as u64,
            f_fsid: e.fs.dev_id,
            f_namelen: 255,
            f_flags: 0,
        };
    }
    if let Some(t) = node.as_any().downcast_ref::<TmpFsNode>() {
        // The type is known even though the counts are not: tmpfs keeps
        // them in private `TmpInner` fields.
        return FsStats::pseudo(TMPFS_MAGIC, t.stat().st_dev);
    }
    node.statfs()
}

/// `statfs(2)` for a canonical path: the mount covering it supplies type,
/// flags and -- through its root -- geometry.
///
/// Falls back to the namespace root's mount, then to the bare ext4 magic
/// with an anonymous device id when no mount table exists at all (early
/// boot / synthetic paths).
pub fn statfs_for_path(canonical: &str) -> FsStats {
    let ns = current_ns();
    if let Some((m, _)) = resolve_mount_in(&ns, canonical) {
        return m.statfs();
    }
    if let Some((m, _)) = resolve_mount_in(&ns, "/") {
        return m.statfs();
    }
    FsStats::pseudo(EXT4_SUPER_MAGIC, DEV_ANON)
}

/// Set mount flags (e.g. MS_RDONLY) on the top mount covering `canonical`.
/// Used by `mount_setattr`. Returns Ok when a mount was found and updated.
pub fn set_mount_flags(canonical: &str, set_flags: u64, clr_flags: u64) -> Result<(), u64> {
    let ns = current_ns();
    let mut mounts = ns.mounts.lock();
    let mut best: Option<(usize, usize)> = None; // (len, index)
    for (i, m) in mounts.iter().enumerate() {
        let mp = &m.mountpoint;
        let matches = if mp == "/" {
            true
        } else if canonical == *mp {
            true
        } else {
            canonical.starts_with(mp.as_str())
                && canonical.as_bytes().get(mp.len()) == Some(&b'/')
        };
        if matches {
            let len = mp.len();
            if best.as_ref().map_or(true, |(bl, _)| len >= *bl) {
                best = Some((len, i));
            }
        }
    }
    let (_, idx) = match best {
        Some(b) => b,
        None => return Err(crate::errno::sys::EINVAL),
    };
    let mnt = &mounts[idx];
    let new_flags = (mnt.flags | set_flags) & !clr_flags;
    let new_mnt = rebuilt_mount(mnt, new_flags);
    mounts.remove(idx);
    mounts.push(Arc::new(new_mnt));
    Ok(())
}

/// Copy of `m` with `flags` replaced.
///
/// Everything that identifies the mount object -- stable id, layer, open
/// count, root -- is preserved: a flag change replaces the table entry but
/// must not create a different mount.
fn rebuilt_mount(m: &Mount, flags: u64) -> Mount {
    Mount {
        mountpoint: m.mountpoint.clone(),
        root: m.root.clone(),
        fstype: m.fstype,
        source: m.source.clone(),
        flags,
        open_count: AtomicUsize::new(m.open_count.load(Ordering::Relaxed)),
        layer: m.layer,
        id: m.id,
    }
}

/// Per-mount flags a remount can change (the Linux `MNT_*` set in the
/// `MS_*` values this table stores).
const REMOUNT_MNT_MASK: u64 = MS_RDONLY
    | MS_NOSUID
    | MS_NODEV
    | MS_NOEXEC
    | MS_NOATIME
    | MS_NODIRATIME
    | MS_RELATIME
    | MS_STRICTATIME
    | MS_NOSYMFOLLOW
    | MS_LAZYTIME;

/// Apply `mount(2)` remount (`MS_REMOUNT`) to the current namespace.
///
/// Basic Linux semantics:
/// - `MS_REMOUNT` alone: full remount. The target must be a mount root,
///   the requested per-mount flags replace the old ones, and a read-only
///   transition applies to the whole filesystem instance (Linux's
///   superblock `SB_RDONLY`), not just this mountpoint.
/// - `MS_REMOUNT | MS_BIND`: change only this mountpoint's flags; the
///   superblock is never touched and no `EBUSY` applies.
///
/// A read-only full remount is `EBUSY` while any other mount of the same
/// filesystem instance is still writable -- Linux's
/// `sb_prepare_remount_readonly`, which `mount -o remount,ro /` and
/// sandbox setups depend on. `source` is ignored (Linux ignores it for
/// remount too); a non-empty `fstype` must name the mounted filesystem.
///
/// `target` is the canonical mountpoint path (the caller canonicalizes).
pub fn remount(target: &str, _source: &str, fstype: &str, flags: u64) -> Result<(), u64> {
    // `target` is canonical (physical): the mount table stores physical
    // paths. Resolve it without re-applying the process root -- a chrooted
    // caller passing "/tmp/x" must find the mount at physical "/tmp/x",
    // not at "/<root>/tmp/x".
    if crate::fs::lookup_relative_to("/", target).is_none() {
        return Err(crate::errno::sys::ENOENT);
    }
    let ns = current_ns();
    // Filesystem device ids are read OUTSIDE the mount-table lock:
    // `Ext4Node::stat` takes a SleepMutex, which must never be waited on
    // under a spinlock (AGENTS §1). Snapshot, compute, and verify the table
    // did not change before applying; retry otherwise.
    for _ in 0..16 {
        let snapshot: Vec<(u64, Arc<Mount>)> = {
            let mounts = ns.mounts.lock();
            mounts.iter().map(|m| (m.id, Arc::clone(m))).collect()
        };
        let devs: Vec<u64> = snapshot.iter().map(|(_, m)| m.fs_dev()).collect();
        let mut mounts = ns.mounts.lock();
        if mounts.len() != snapshot.len()
            || mounts.iter().zip(snapshot.iter()).any(|(m, (id, _))| m.id != *id)
        {
            // Table changed while unlocked; recompute on the new one.
            continue;
        }
        // Linux `do_remount` requires the path to be the mount root: the
        // exact mountpoint, topmost entry on a stacked path.
        let idx = match mounts.iter().rposition(|m| m.mountpoint == target) {
            Some(i) => i,
            None => return Err(crate::errno::sys::EINVAL),
        };
        if !fstype.is_empty() && fstype != mounts[idx].fstype {
            return Err(crate::errno::sys::EINVAL);
        }
        let mnt_flags = flags & REMOUNT_MNT_MASK;
        // Bind remount: per-mountpoint flags only.
        if flags & MS_BIND != 0 {
            let new = (mounts[idx].flags & !REMOUNT_MNT_MASK) | mnt_flags;
            let m = rebuilt_mount(&mounts[idx], new);
            mounts[idx] = Arc::new(m);
            return Ok(());
        }
        let dev = devs[idx];
        // DEV_ANON roots (bind of a synthetic device node) share no real
        // filesystem instance: treat each as its own, or two unrelated
        // anonymous mounts would EBUSY each other.
        let shared = dev != DEV_ANON;
        let want_ro = flags & MS_RDONLY != 0;
        if want_ro && mounts[idx].flags & MS_RDONLY == 0 {
            if shared {
                for (i, m) in mounts.iter().enumerate() {
                    if i != idx && devs[i] == dev && m.flags & MS_RDONLY == 0 {
                        return Err(crate::errno::sys::EBUSY);
                    }
                }
            }
            // Superblock read-only state: every mount of the instance
            // observes it (modeled by setting the flag on each; a later
            // rw remount clears only the target, matching how Linux leaves
            // the other mounts' own MNT_READONLY bits set).
            for i in 0..mounts.len() {
                if i == idx || (shared && devs[i] == dev) {
                    if mounts[i].flags & MS_RDONLY == 0 {
                        let new = mounts[i].flags | MS_RDONLY;
                        let m = rebuilt_mount(&mounts[i], new);
                        mounts[i] = Arc::new(m);
                    }
                }
            }
        }
        let cur = mounts[idx].flags;
        let new = (cur & !REMOUNT_MNT_MASK) | mnt_flags;
        let m = rebuilt_mount(&mounts[idx], new);
        mounts[idx] = Arc::new(m);
        return Ok(());
    }
    Err(crate::errno::sys::EAGAIN)
}

pub static MOUNTS: SpinLock<Vec<Arc<Mount>>> = SpinLock::new(Vec::new());
pub static ROOT_NS_MOUNTS: SpinLock<Vec<Arc<Mount>>> = SpinLock::new(Vec::new());

/// Source of `Mount::layer` ids. Monotonic and global; ids only need to be
/// unique among the mounts present in one namespace, which a global counter
/// trivially guarantees.
static NEXT_LAYER: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(1);

#[allow(dead_code)]
fn is_pseudo(fstype: &str) -> bool {
    matches!(fstype, "proc" | "sysfs" | "devtmpfs" | "tmpfs" | "cgroup2")
}

/// The mount an attach at `path` goes under: the longest mountpoint that
/// covers `path`, last entry on a tie (AGENTS.md §12 -- `mount_add` appends
/// and Linux stacks a new mount on top of an older one at the same point).
fn covering_mount<'a>(mounts: &'a [Arc<Mount>], path: &str) -> Option<&'a Arc<Mount>> {
    let mut best: Option<(usize, &Arc<Mount>)> = None;
    for m in mounts.iter() {
        if m.mountpoint == "/" || fs_core::path::covers(&m.mountpoint, path) {
            let len = m.mountpoint.len();
            if best.map_or(true, |(bl, _)| len >= bl) {
                best = Some((len, m));
            }
        }
    }
    best.map(|(_, m)| m)
}

/// Clone a newly attached mount into every peer of its parent's group.
///
/// Each peer namespace gets its own `Mount` object (fresh id, shared root
/// `Arc`, own `open_count`) at the peer's copy of the parent path plus the
/// same relative suffix. All clones -- and the original -- join `own.peer_group`,
/// the new group the original started, so the copies are peers of each other,
/// never of the parent (Linux `invent_group_ids` + `set_mnt_shared`; a child
/// sharing its parent's group would propagate `/mnt/a` events to `/mnt`
/// peers at the wrong relative path).
fn propagate_event(
    ns: &Arc<MountNamespace>,
    mount: &Arc<Mount>,
    parent: &Option<(u64, String)>,
    parent_group: u64,
    own: Propagation,
) {
    // An unbindable mount is never propagated (Linux copy_tree skips
    // MNT_UNBINDABLE unless CL_COPY_UNBINDABLE is asked for).
    if own.unbindable {
        return;
    }
    let parent_mp = match parent {
        Some((_, mp)) => mp.as_str(),
        None => return,
    };
    let rel = mount
        .mountpoint
        .strip_prefix(parent_mp)
        .unwrap_or("")
        .trim_start_matches('/');
    let mut seen: Vec<u64> = Vec::new();
    for (peer_ns, peer_id) in peer_locations(parent_group) {
        if peer_ns.id == ns.id || seen.contains(&peer_ns.id) {
            continue;
        }
        seen.push(peer_ns.id);
        // Locate this peer's copy of the parent; its path is the base the
        // clone is attached at. A peer whose parent copy is gone gets
        // nothing (the mount would have nowhere to attach).
        let peer_mp = {
            let mounts = peer_ns.mounts.lock();
            match mounts.iter().find(|p| p.id == peer_id) {
                Some(p) => p.mountpoint.clone(),
                None => continue,
            }
        };
        let mut new_mp = peer_mp;
        if !rel.is_empty() {
            if !new_mp.ends_with('/') {
                new_mp.push('/');
            }
            new_mp.push_str(rel);
        }
        let copy = Mount {
            mountpoint: new_mp,
            root: mount.root.clone(),
            fstype: mount.fstype,
            source: mount.source.clone(),
            flags: mount.flags,
            open_count: AtomicUsize::new(0),
            layer: 0,
            id: alloc_mount_id(),
        };
        let copy_id = copy.id;
        peer_ns.mounts.lock().push(Arc::new(copy));
        store_propagation(peer_ns.id, copy_id, own);
        peer_add(own.peer_group, &peer_ns, copy_id);
    }
}

/// Insert `m` into `ns`'s mount table (Linux `attach_recursive_mnt` for the
/// common cases).
///
/// The mount is attached under the longest covering mountpoint in `ns`
/// (last on a tie, AGENTS.md §12). If that parent is shared, the mount and
/// its copies in every peer namespace join one peer group and the event is
/// propagated; a mount that already carries a group (move_mount re-attach)
/// keeps it. If the parent is a slave, the mount inherits the parent's
/// master and is not propagated (a slave never sends events to its master).
pub fn mount_add_in(ns: &Arc<MountNamespace>, mut m: Mount) -> Result<(), u64> {
    if m.id == 0 {
        m.id = alloc_mount_id();
    }
    let parent = {
        let mounts = ns.mounts.lock();
        covering_mount(&mounts, &m.mountpoint).map(|p| (p.id, p.mountpoint.clone()))
    };
    let parent_prop = match &parent {
        Some((pid, _)) => propagation_of(ns.id, *pid),
        None => Propagation::default(),
    };
    // Self-heal the registry: the parent's group must list this namespace's
    // copy of it, or the event would propagate to every peer but not back.
    if parent_prop.peer_group != 0 {
        if let Some((pid, _)) = &parent {
            peer_add(parent_prop.peer_group, ns, *pid);
        }
    }
    // A mount can arrive with propagation already set: move_mount detaches an
    // existing entry (keeping its id) and re-attaches it through this path.
    // Its own group/slave/unbindable state survives the move (Linux
    // do_move_mount keeps them unless MOVE_MOUNT_SET_GROUP), so only fill
    // what it does not have.
    let existing = propagation_of(ns.id, m.id);
    let shared_parent = parent_prop.peer_group != 0;
    let mut own = existing;
    if own.master == 0 {
        // Under a shared or slave parent the child is a slave of the same
        // master (the brief's common-case rule; Linux additionally walks the
        // whole propagation tree, see MOUNT-PROPAGATION.md).
        own.master = parent_prop.master;
    }
    if own.peer_group == 0 && shared_parent {
        // A fresh mount under a shared parent starts its own group; the
        // copies in the peers join it (never the parent's group: see
        // propagate_event).
        own.peer_group = alloc_peer_group();
    }
    let mount = Arc::new(m);
    ns.mounts.lock().push(Arc::clone(&mount));
    if own != Propagation::default() {
        store_propagation(ns.id, mount.id, own);
    }
    if own.peer_group != 0 {
        peer_add(own.peer_group, ns, mount.id);
    }
    if shared_parent {
        propagate_event(ns, &mount, &parent, parent_prop.peer_group, own);
    }
    Ok(())
}

pub fn mount_add(m: Mount) -> Result<(), u64> {
    let ns = current_ns();
    let r = mount_add_in(&ns, m);
    crate::fs::dentry_clear();
    r
}

pub fn mount_remove(mountpoint: &str, flags: u64) -> Result<(), u64> {
    let ns = current_ns();
    mount_remove_in(&ns, mountpoint, flags)
}

/// [`mount_remove`] against an explicit namespace (testable without the
/// caller's process context).
pub fn mount_remove_in(
    ns: &Arc<MountNamespace>,
    mountpoint: &str,
    flags: u64,
) -> Result<(), u64> {
    let detach = flags & MNT_DETACH != 0;
    // Mount ids that leave this namespace; their propagation entries and peer
    // memberships are detached after the mount-table lock is released.
    let removed: Vec<u64>;
    {
        let mut mounts = ns.mounts.lock();

        if mountpoint == "/" {
            // "/" is normally the namespace root and cannot be unmounted. It can
            // only be unmounted when it is *stacked*: `pivot_root(".", ".")` puts
            // the old root on top of the new root at "/", and the following
            // `umount2(".", MNT_DETACH)` removes that layer to reveal the new root.
            // Removing the last remaining "/" would leave no root at all.
            let idxs: Vec<usize> = mounts
                .iter()
                .enumerate()
                .filter(|(_, m)| m.mountpoint == "/")
                .map(|(i, _)| i)
                .collect();
            if idxs.is_empty() {
                return Err(crate::errno::sys::EINVAL);
            }
            let i = *idxs.last().unwrap();
            if !detach && mounts[i].open_count.load(Ordering::Relaxed) > 0 {
                return Err(crate::errno::sys::EBUSY);
            }
            let layer = mounts[i].layer;
            if layer != 0 {
                // The topmost "/" is part of a stacked pivot_root layer: detach
                // the whole layer at once, not just the visible entry, so the new
                // root is revealed instead of another old mount at "/".
                removed = mounts
                    .iter()
                    .filter(|m| m.layer == layer)
                    .map(|m| m.id)
                    .collect();
                mounts.retain(|m| m.layer != layer);
            } else {
                if idxs.len() < 2 {
                    return Err(crate::errno::sys::EINVAL);
                }
                let gone = mounts.remove(i);
                removed = alloc::vec![gone.id];
            }
        } else {
            let idx = mounts.iter().rposition(|m| m.mountpoint == mountpoint);
            match idx {
                Some(i) => {
                    if !detach && mounts[i].open_count.load(Ordering::Relaxed) > 0 {
                        return Err(crate::errno::sys::EBUSY);
                    }
                    let gone = mounts.remove(i);
                    let mut ids = Vec::new();
                    ids.push(gone.id);
                    // Detaching a mount detaches its subtree with it. A plain
                    // umount of a directory that still has submounts is EBUSY on
                    // Linux; we only cascade here for the lazy (MNT_DETACH) case,
                    // which is what bubblewrap uses for `/oldroot`.
                    if detach {
                        let prefix = alloc::format!("{}/", mountpoint.trim_end_matches('/'));
                        for m in mounts.iter() {
                            if m.mountpoint.starts_with(&prefix) {
                                ids.push(m.id);
                            }
                        }
                        mounts.retain(|m| !m.mountpoint.starts_with(&prefix));
                    }
                    removed = ids;
                }
                None => return Err(crate::errno::sys::EINVAL),
            }
        }
    }

    // Detach each removed mount from its peer group. Other namespaces that
    // hold a copy of the same mount stay in the group. Linux would also
    // propagate the umount itself to peer copies (`propagate_umount`); that is
    // not modelled here -- only the membership bookkeeping is (documented in
    // artifacts/fs/MOUNT-PROPAGATION.md).
    for id in removed {
        let _ = PROPAGATION.lock().remove(&(ns.id, id));
        peer_leave(ns.id, id);
    }
    crate::fs::dentry_clear();
    Ok(())
}

/// Apply `pivot_root` to the current mount namespace.
///
/// `new_root` is the canonical path (in the current namespace) that becomes
/// the new `/`. `put_old` is where the old root tree is moved, expressed as an
/// absolute path *in the new root* (e.g. `/oldroot`). When `put_old == "/"`
/// (the `pivot_root(".", ".")` idiom) the old root tree is stacked at the same
/// paths as the new tree; the following `umount2(".", MNT_DETACH)` detaches it.
///
/// The rebuild keeps the new-root tree *first* and the old-root tree *last*:
/// `resolve` prefers the last mount on a length tie, so the old root is on top
/// (as Linux stacks it), and `mount_remove("/")` removes that top layer.
/// Synthesize the new "/" mount when `nr` is strictly inside an existing
/// Fs/VNode mount (see pivot_mounts). None when nr is itself a mountpoint
/// (handled by prefix stripping) or no covering Fs mount exists.
fn synth_root_mount(old: &[Arc<Mount>], nr: &str) -> Option<Arc<Mount>> {
    let mut best: Option<(usize, Arc<Mount>)> = None;
    for m in old {
        let mp = m.mountpoint.as_str();
        if mp == nr {
            continue;
        }
        if fs_core::path::covers(mp, nr) {
            let len = mp.len();
            if best.as_ref().map_or(true, |(bl, _)| len >= *bl) {
                best = Some((len, Arc::clone(m)));
            }
        }
    }
    let (len, m) = best?;
    let mut cur: Arc<dyn FileNode> = match &m.root {
        MountRoot::Fs(n) => n.clone(),
        MountRoot::VNode(VNode::FsNode { node, .. }) => node.clone(),
        _ => return None,
    };
    let rel = nr[len..].trim_start_matches('/');
    if !rel.is_empty() {
        for comp in rel.split('/').filter(|c| !c.is_empty()) {
            cur = cur.lookup(comp).ok()?;
        }
    }
    Some(Arc::new(Mount {
        mountpoint: String::from("/"),
        root: MountRoot::Fs(cur),
        fstype: m.fstype,
        source: m.source.clone(),
        flags: m.flags,
        open_count: AtomicUsize::new(0),
        layer: 0,
        // A freshly synthesized root is a new mount object (it has no
        // predecessor entry to inherit an id from). Mounts rebuilt from old
        // entries below copy their id instead.
        id: alloc_mount_id(),
    }))
}

pub fn pivot_mounts(new_root: &str, put_old: &str) {
    let ns = current_ns();
    let mut mounts = ns.mounts.lock();
    let old: Vec<Arc<Mount>> = mounts.drain(..).collect();

    let nr = {
        let t = new_root.trim_end_matches('/');
        if t.is_empty() { "/" } else { t }
    };
    let po = {
        let t = put_old.trim_end_matches('/');
        if t.is_empty() { "/" } else { t }
    };
    // `pivot_root(".", ".")` stacks the old tree at `/`; tag every old-tree
    // entry so a single `umount2("/", MNT_DETACH)` can drop the whole layer.
    // The idiom passes both args as "." → both canonicalize to the same new
    // root, so treat "put_old == new_root" as stacking too (not only a literal
    // "/").
    let stacking = po == "/" || po == nr;
    let layer = if stacking {
        NEXT_LAYER.fetch_add(1, Ordering::Relaxed)
    } else {
        0
    };
    // Computed before the consuming loop below drains `old`.
    let synth = synth_root_mount(&old, nr);

    let mut new_tree: Vec<Arc<Mount>> = Vec::new();
    let mut old_tree: Vec<Arc<Mount>> = Vec::new();

    for m in old {
        let mp = m.mountpoint.as_str();
        let under = fs_core::path::covers(nr, mp);
        let new_mp = if under {
            // Strip the new-root prefix; the new root itself becomes "/".
            let suffix = if mp == nr { "" } else { &mp[nr.len()..] };
            let mut s = String::from("/");
            s.push_str(suffix.trim_start_matches('/'));
            s
        } else if stacking {
            // Stacked old tree keeps its original mountpoint, visible at "/"
            // on top of the new tree until the whole layer is detached.
            mp.to_string()
        } else {
            // Move the whole old tree under put_old, expressed in the NEW
            // root: strip the new_root prefix ("/tmp/oldroot" under new
            // "/tmp" becomes "/oldroot"). `put_old == "/"` (stacking, above)
            // leaves paths unchanged.
            let po_base = if fs_core::path::covers(nr, po) {
                let suffix = if po == nr { "" } else { &po[nr.len()..] };
                let mut b = String::from("/");
                b.push_str(suffix.trim_start_matches('/'));
                b
            } else {
                po.to_string()
            };
            let mut s = po_base;
            if mp != "/" {
                if !s.ends_with('/') {
                    s.push('/');
                }
                s.push_str(mp.trim_start_matches('/'));
            }
            s
        };
        let rebuilt = Arc::new(Mount {
            mountpoint: new_mp,
            root: m.root.clone(),
            fstype: m.fstype,
            source: m.source.clone(),
            flags: m.flags,
            open_count: AtomicUsize::new(0),
            layer: if under { 0 } else { layer },
            // Identity survives the pivot: statmount/listmount and clients
            // that remembered an id must keep naming the same mount object.
            id: m.id,
        });
        if under {
            new_tree.push(rebuilt);
        } else {
            old_tree.push(rebuilt);
        }
    }

    // If new_root is strictly inside an existing mount (not itself a
    // mountpoint), synthesize the new "/" mount rooted at that subtree:
    // Linux pivot_root makes the covering mount the root mount with its
    // root dentry at new_root. Without this, pivoting to a plain
    // directory leaves no mount at "/" and absolute lookups fall off
    // the mount table onto legacy arms.
    if let Some(synth) = synth {
        new_tree.insert(0, synth);
    }

    // The old tree is stacked *on top* at `put_old`, so it must come last:
    // `resolve_mount_in` prefers the last mount on a length tie. For the
    // non-stacking pivot the two trees occupy disjoint paths and order is
    // irrelevant.
    mounts.extend(new_tree);
    mounts.extend(old_tree);
    drop(mounts);
    // The dentry cache is keyed by canonical path only (no mount/ns
    // component): a pivot invalidates every cached resolution.
    crate::fs::dentry_clear();
}

pub enum MountSource {
    Block,
    File(Arc<dyn FileNode>),
    None,
}

pub trait Filesystem: Send + Sync {
    fn name(&self) -> &'static str;
    fn mount(&self, source: MountSource, flags: u64) -> Result<Arc<dyn FileNode>, u64>;
}

pub static FILESYSTEMS: SpinLock<Vec<Box<dyn Filesystem>>> = SpinLock::new(Vec::new());

pub fn mount_fs(name: &str, source: MountSource, flags: u64) -> Result<Arc<dyn FileNode>, u64> {
    let fs = FILESYSTEMS.lock();
    for f in fs.iter() {
        if f.name() == name {
            return f.mount(source, flags);
        }
    }
    Err(crate::errno::sys::ENODEV)
}

// ── Filesystem implementations ─────────────────────────────────────────────

pub struct ProcFs;
pub struct SysFs;
pub struct Cgroup2Fs;
pub struct DevTmpFs;
pub struct TmpFs;
pub struct DevPtsFs;
pub struct Ext4Filesystem;
pub struct Ext2Filesystem;
pub struct FuseFilesystem;

impl Filesystem for ProcFs {
    fn name(&self) -> &'static str { "proc" }
    fn mount(&self, _source: MountSource, _flags: u64) -> Result<Arc<dyn FileNode>, u64> {
        Ok(TmpFsNode::new_dir_node())
    }
}

impl Filesystem for Cgroup2Fs {
    fn name(&self) -> &'static str { "cgroup2" }
    fn mount(&self, _source: MountSource, _flags: u64) -> Result<Arc<dyn FileNode>, u64> {
        // Rooted at the caller's cgroup namespace root (Linux semantics).
        let root = crate::tasks::current_thread()
            .map(|t| crate::tasks::thread_process(&t).lock().namespaces.cgroupns.root.clone())
            .unwrap_or_else(crate::fs::cgroup::global_root);
        Ok(crate::fs::cgroup::dir_node_for(root))
    }
}

impl Filesystem for SysFs {
    fn name(&self) -> &'static str { "sysfs" }
    fn mount(&self, _source: MountSource, _flags: u64) -> Result<Arc<dyn FileNode>, u64> {
        Ok(TmpFsNode::new_dir_node())
    }
}

impl Filesystem for DevTmpFs {
    fn name(&self) -> &'static str { "devtmpfs" }
    fn mount(&self, _source: MountSource, _flags: u64) -> Result<Arc<dyn FileNode>, u64> {
        Ok(TmpFsNode::new_dir_node())
    }
}

impl Filesystem for TmpFs {
    fn name(&self) -> &'static str { "tmpfs" }
    fn mount(&self, _source: MountSource, _flags: u64) -> Result<Arc<dyn FileNode>, u64> {
        Ok(TmpFsNode::new_dir_node())
    }
}

impl Filesystem for DevPtsFs {
    fn name(&self) -> &'static str { "devpts" }
    fn mount(&self, _source: MountSource, _flags: u64) -> Result<Arc<dyn FileNode>, u64> {
        Ok(TmpFsNode::new_dir_node())
    }
}

impl Filesystem for Ext4Filesystem {
    fn name(&self) -> &'static str { "ext4" }
    fn mount(&self, source: MountSource, _flags: u64) -> Result<Arc<dyn FileNode>, u64> {
        let reader = match source {
            MountSource::File(node) => {
                let size = node.size() as u64;
                Arc::new(crate::fs::reader::FileReader::new(node, size))
            }
            MountSource::Block => Arc::new(crate::fs::reader::GlobalReader) as Arc<dyn crate::fs::reader::SectorReader>,
            MountSource::None => return Err(crate::errno::sys::EINVAL),
        };
        let fs = crate::fs::ext4::Ext4Fs::open(reader).ok_or(22u64)?;
        let root = crate::fs::ext4::Ext4Node::new(fs, crate::fs::ext4::structs::EXT4_INODE_ROOT)
            .map_err(|_| 22u64)?;
        Ok(Arc::new(root))
    }
}

impl Filesystem for Ext2Filesystem {
    fn name(&self) -> &'static str { "ext2" }
    fn mount(&self, source: MountSource, _flags: u64) -> Result<Arc<dyn FileNode>, u64> {
        let reader = match source {
            MountSource::File(node) => {
                let size = node.size() as u64;
                Arc::new(crate::fs::reader::FileReader::new(node, size))
            }
            MountSource::Block => Arc::new(crate::fs::reader::GlobalReader) as Arc<dyn crate::fs::reader::SectorReader>,
            MountSource::None => return Err(crate::errno::sys::EINVAL),
        };
        let fs = crate::fs::ext2::Ext2Fs::open(reader).ok_or(22u64)?;
        let root = crate::fs::ext2::Ext2Node::new(fs, crate::fs::ext2::structs::EXT2_INODE_ROOT)
            .map_err(|_| 22u64)?;
        Ok(Arc::new(root))
    }
}

impl Filesystem for FuseFilesystem {
    fn name(&self) -> &'static str { "fuse" }
    fn mount(&self, _source: MountSource, _flags: u64) -> Result<Arc<dyn FileNode>, u64> {
        // FUSE mount: returns an empty directory as the filesystem root.
        // The actual FUSE protocol (via /dev/fuse) handles file operations.
        // For now, this is a skeleton that allows `mount -t fuse` to succeed.
        Ok(TmpFsNode::new_dir_node())
    }
}

pub fn register_default_filesystems() {
    let mut fs = FILESYSTEMS.lock();
    fs.push(Box::new(ProcFs));
    fs.push(Box::new(Cgroup2Fs));
    fs.push(Box::new(SysFs));
    fs.push(Box::new(DevTmpFs));
    fs.push(Box::new(TmpFs));
    fs.push(Box::new(DevPtsFs));
    fs.push(Box::new(Ext4Filesystem));
    fs.push(Box::new(Ext2Filesystem));
    fs.push(Box::new(FuseFilesystem));
    fs.push(Box::new(crate::fs::vfat::VfatFilesystem));
}

pub fn register_pseudo_mounts() {
    // Boot pseudo-mounts, mirroring a Linux boot: proc/sysfs/devtmpfs are
    // served by their synthetic lookup arms, while the tmpfs mounts
    // (/tmp, /run, /dev/shm) are LIVE mounts whose root is a real tmpfs
    // directory — resolution through the mount table (Phase 1 in
    // fs/mod.rs) short-circuits to them and never falls through to the
    // ext4 rootfs, so runtime files there are volatile across boots
    // instead of persisting into disk.img.
    let mounts = [
        ("/proc", "proc"),
        ("/sys", "sysfs"),
        ("/dev", "devtmpfs"),
        ("/tmp", "tmpfs"),
        ("/run", "tmpfs"),
        ("/dev/shm", "tmpfs"),
    ];
    for (mp, fs) in mounts {
        let root = if mp == "/proc" {
            MountRoot::Proc
        } else {
            let node = TmpFsNode::new_dir_node();
            // Linux mounts /tmp and /dev/shm mode 1777 (world-writable,
            // sticky) so unprivileged users can create files in them.
            if mp == "/tmp" || mp == "/dev/shm" {
                let _ = node.chmod(0o1777);
            }
            MountRoot::Fs(node)
        };
        let m = Mount {
            mountpoint: String::from(mp),
            root,
            fstype: fs,
            source: None,
            flags: 0,
            open_count: AtomicUsize::new(0),
            layer: 0,
            id: 0,
        };
        let _ = mount_add(m);
    }
    let _ = mount_add(Mount {
        mountpoint: String::from("/sys/fs/cgroup"),
        root: MountRoot::Fs(crate::fs::cgroup::root_dir_node()),
        fstype: "cgroup2",
        source: None,
        flags: 0,
        open_count: AtomicUsize::new(0),
        layer: 0,
        id: 0,
    });
    // /run/udev: the synthetic udev database (fs/udev.rs). It needs its own
    // mount because /run is a live tmpfs: Phase-1 mount resolution would
    // resolve /run/udev inside that tmpfs (ENOENT) and never fall through to
    // the synthetic lookup arm in fs/mod.rs. systemd libudev reads the
    // device database here (USEC_INITIALIZED, ID_INPUT_*), and libinput
    // rejects every input node without it ("udev device never initialized").
    if let Some(udev_root) = crate::fs::udev::resolve("") {
        let _ = mount_add(Mount {
            mountpoint: String::from("/run/udev"),
            root: MountRoot::Fs(udev_root),
            fstype: "udevfs",
            source: None,
            flags: 0,
            open_count: AtomicUsize::new(0),
            layer: 0,
            id: 0,
        });
    }
    let m = Mount {
        mountpoint: String::from("/proc/modules"),
        root: MountRoot::Fs(crate::module::proc_modules_node()),
        fstype: "procmodules",
        source: None,
        flags: 0,
        open_count: AtomicUsize::new(0),
        layer: 0,
        id: 0,
    };
    let _ = mount_add(m);
    ensure_root_namespace();
}
pub fn record_open(path: &str) {
    // Anonymous fds (pipes, sockets, epoll, mount/fs_context fds...) carry an
    // empty remembered path. canonicalize_path("/", "") == "/", so without
    // this guard every anon open would be accounted against the stacked root
    // mount and umount2 could never see it drop to zero.
    if path.is_empty() {
        return;
    }
    let canonical = crate::fs::canonicalize_path("/", path);
    // Resolve through the *current* namespace's mount list. The legacy
    // `resolve_mount` reads the global `MOUNTS`, which `ensure_root_namespace`
    // drains into the root namespace on first use — so this accounting would
    // find nothing after boot and `umount2` would not report EBUSY while a
    // file on the mount is open.
    if let Some((m, _)) = resolve_mount_current(&canonical) {
        m.open_count.fetch_add(1, Ordering::Relaxed);
    }
}

pub fn record_close(path: &str) {
    // Mirror the empty-path guard in record_open: an anon fd must not
    // decrement the root mount's open_count (which would let umount2 succeed
    // while a real file on the mount is still open).
    if path.is_empty() {
        return;
    }
    let canonical = crate::fs::canonicalize_path("/", path);
    if let Some((m, _)) = resolve_mount_current(&canonical) {
        let c = m.open_count.load(Ordering::Relaxed);
        if c > 0 {
            m.open_count.fetch_sub(1, Ordering::Relaxed);
        }
    }
}
/// Root for per-process namespaces. Initially backed by the global mount list.
pub type MountNamespace = crate::fs::ns::MountNamespace;

pub static ROOT_MOUNT_NAMESPACE: SpinLock<Option<Arc<MountNamespace>>> =
    SpinLock::new(None);

pub fn ensure_root_namespace() -> Arc<MountNamespace> {
    if let Some(ns) = ROOT_MOUNT_NAMESPACE.lock().as_ref().cloned() {
        return ns;
    }
    let mounts = {
        let mut m = MOUNTS.lock();
        core::mem::replace(&mut *m, Vec::new())
    };
    let userns = crate::fs::ns::UserNamespace::new_root();
    let ns = crate::fs::ns::MountNamespace::new_root_with_mounts(mounts, userns);
    *ROOT_MOUNT_NAMESPACE.lock() = Some(ns.clone());
    ns
}

pub fn current_mounts() -> Arc<MountNamespace> {
    ensure_root_namespace()
}

/// Find the mount that covers `canonical` in `ns`.
///
/// The longest mount point wins; on a tie the *last* entry wins, because
/// `mount_add` appends and Linux stacks a new mount on top of an older one at
/// the same point. `pivot_root(".", ".")` relies on this: the old-root layer is
/// appended after the new tree and must be the visible one until it is
/// detached.
pub fn resolve_mount_in(ns: &Arc<MountNamespace>, canonical: &str) -> Option<(Arc<Mount>, String)> {
    let mounts = ns.mounts.lock();
    let mut best: Option<(usize, Arc<Mount>)> = None;
    for m in mounts.iter() {
        let mp = &m.mountpoint;
        let matches = if mp == "/" { true }
        else if canonical == *mp { true }
        else { canonical.starts_with(mp.as_str()) && canonical.as_bytes().get(mp.len()) == Some(&b'/') };
        if matches {
            let len = mp.len();
            if best.as_ref().map_or(true, |(bl, _)| len >= *bl) {
                best = Some((len, Arc::clone(m)));
            }
        }
    }
    drop(mounts);
    best.map(|(_, m)| {
        let rel = if m.mountpoint == "/" {
            canonical.trim_start_matches('/').to_string()
        } else if canonical == m.mountpoint {
            String::new()
        } else {
            canonical[m.mountpoint.len()..].trim_start_matches('/').to_string()
        };
        (m, rel)
    })
}

pub fn current_ns() -> Arc<crate::fs::ns::MountNamespace> {
    if let Some(t) = crate::tasks::current_thread() {
        let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
        return p.namespaces.mntns.clone();
    }
    ensure_root_namespace()
}

pub fn resolve_mount_current(canonical: &str) -> Option<(Arc<Mount>, String)> {
    resolve_mount_in(&current_ns(), canonical)
}

// ── Mount-table queries used by the new mount API ─────────────────────────
//
// The table is a flat path-keyed Vec, not a tree, so these recover the small
// amount of tree structure statmount/listmount report.

/// Index of the entry that is `i`'s parent in the flat mount table.
///
/// The nearest *preceding* entry whose mountpoint covers `i`'s (longest
/// match, last on a tie — the same rule `resolve_mount_in` uses). A root
/// entry (`/`) is its own parent, as Linux reports for the namespace root.
pub fn parent_index(mounts: &[Arc<Mount>], i: usize) -> usize {
    if i >= mounts.len() {
        return 0;
    }
    let mp = mounts[i].mountpoint.as_str();
    if mp == "/" {
        return i;
    }
    let mut best: Option<(usize, usize)> = None; // (mountpoint len, index)
    for j in 0..i {
        let cand = mounts[j].mountpoint.as_str();
        if cand == "/" || fs_core::path::covers(cand, mp) {
            let len = cand.len();
            if best.map_or(true, |(bl, _)| len >= bl) {
                best = Some((len, j));
            }
        }
    }
    if best.is_none() {
        // Root registered after this entry (boot order is not a contract):
        // fall back to the nearest covering entry anywhere in the table.
        for j in (0..mounts.len()).filter(|j| *j != i) {
            let cand = mounts[j].mountpoint.as_str();
            if cand == "/" || fs_core::path::covers(cand, mp) {
                let len = cand.len();
                if best.map_or(true, |(bl, _)| len >= bl) {
                    best = Some((len, j));
                }
            }
        }
    }
    match best {
        Some((_, j)) => j,
        None => i,
    }
}

/// Index of the namespace root: the first `/` entry on the live (layer 0)
/// tree, falling back to entry 0 for a table with no root at all.
pub fn root_index(mounts: &[Arc<Mount>]) -> usize {
    mounts
        .iter()
        .position(|m| m.mountpoint == "/" && m.layer == 0)
        .unwrap_or(0)
}

/// Index of the mount carrying `id`, if it is still in the table.
pub fn find_by_id(mounts: &[Arc<Mount>], id: u64) -> Option<usize> {
    mounts.iter().position(|m| m.id == id)
}

/// The registered filesystem's canonical name, if `name` names one.
///
/// Returns the `&'static str` registered in `FILESYSTEMS` (so callers can
/// store it in long-lived objects) rather than echoing the caller's string.
pub fn filesystem_by_name(name: &str) -> Option<&'static str> {
    let fs = FILESYSTEMS.lock();
    fs.iter().find(|f| f.name() == name).map(|f| f.name())
}

// ── Block devices as mount sources and on-disk fstype classification ──────

/// `FileNode` view of a USB mass-storage device (`/dev/sd<a>`).
///
/// The disk filesystems consume a `MountSource::File(node)` by wrapping it in
/// a `SectorReader` (`fs/reader.rs:FileReader`), so a block device only needs
/// the byte-stream surface: `read_at`/`write_at` forward to the USB MSC
/// registry exactly like `VNode::UsbBlockDevice`'s read/write arms
/// (`fs/vfs.rs`), and `stat` reports the same identity userspace sees for the
/// device node (`fsio/stat.rs`). `MSC_BLOCKS` is a leaf lock held for one
/// transfer (AGENTS §1); nothing else is held across these calls.
struct UsbBlockFile {
    index: usize,
}

impl FileNode for UsbBlockFile {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize, u64> {
        crate::drivers::usb::msc::read_at(self.index, offset, buf)
            .map_err(|_| crate::errno::sys::EIO)
    }
    fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize, u64> {
        crate::drivers::usb::msc::write_at(self.index, offset, buf)
            .map_err(|_| crate::errno::sys::EIO)
    }
    // A block device is not a directory: it has no entries to resolve or
    // create. (Linux's bdev inode has no ->lookup either.)
    fn lookup(&self, _name: &str) -> Result<Arc<dyn FileNode>, u64> {
        Err(crate::errno::sys::ENOTDIR)
    }
    fn create(&self, _name: &str, _is_dir: bool, _mode: u32, _uid: u32, _gid: u32) -> Result<Arc<dyn FileNode>, u64> {
        Err(crate::errno::sys::ENOTDIR)
    }
    // The device has a fixed capacity; ftruncate(2) on a block device is
    // EINVAL on Linux.
    fn truncate(&self, _size: usize) -> Result<(), u64> {
        Err(crate::errno::sys::EINVAL)
    }
    fn stat(&self) -> crate::syscalls::Stat {
        let mut st = crate::syscalls::Stat::default();
        let size = self.size();
        st.st_mode = 0o060000 | 0o660; // S_IFBLK | 0660, as /dev/sda reports
        st.st_nlink = 1;
        st.st_size = size as i64;
        st.st_blksize = 512;
        st.st_blocks = ((size + 511) / 512) as i64;
        // Same identity the device node carries: the VFAT mount guard keys a
        // medium on (st_dev, st_ino), so remounting the same USB disk must
        // collide and a different LUN must not.
        st.st_ino = 0x5344_0000 | self.index as u64;
        st.st_dev = crate::fs::vfs::DEV_USB_BLOCK;
        st.st_rdev = (8 << 8) | (self.index as u64 * 16);
        st
    }
    fn is_dir(&self) -> bool {
        false
    }
    fn size(&self) -> usize {
        crate::drivers::usb::msc::capacity_bytes(self.index)
    }
    fn list_dir(&self) -> Result<Vec<(String, bool)>, u64> {
        Err(crate::errno::sys::ENOTDIR)
    }
}

/// Map a mount(2)-style source string to a `MountSource` for `fstype`.
///
/// The disk filesystems (ext4, ext2, vfat) take a source: empty selects the
/// boot block device, a path names a block device or loopback file. Every
/// other filesystem mounts without one. The rule is shared by all three so
/// a filesystem cannot accidentally get a different source contract.
pub fn mount_source_for(src: &str, fstype: &str) -> Result<MountSource, u64> {
    let takes_source = matches!(fstype, "ext4" | "ext2" | "vfat");
    if src.is_empty() {
        if takes_source {
            Ok(MountSource::Block)
        } else {
            Ok(MountSource::None)
        }
    } else if takes_source {
        match crate::fs::lookup(src) {
            Some(VNode::FsNode { node, .. }) => Ok(MountSource::File(node)),
            // /dev/sd<a>: a raw USB mass-storage block device. The disk
            // filesystems want a byte source, so expose it as a FileNode
            // over the MSC registry -- read_at/write_at is exactly what an
            // open of the device node gives userspace (fs/vfs.rs).
            Some(VNode::UsbBlockDevice { index, .. }) => {
                Ok(MountSource::File(Arc::new(UsbBlockFile { index })))
            }
            _ => Err(crate::errno::sys::ENOENT),
        }
    } else {
        Ok(MountSource::None)
    }
}

/// Bytes a superblock classifier may need: the FAT boot sector is sector 0,
/// the ext2/3/4 magic sits at 0x438 and the ext feature flags at 0x45C/0x460.
const SUPERBLOCK_PROBE_BYTES: usize = 1536;

/// Classify the on-disk filesystem behind `source` from its superblock.
///
/// The mount table stores a `&'static str` fstype. When the caller named a
/// filesystem the fixed list in `sys_mount` does not carry ("vfat" is a
/// registered driver but was never in that list), the name is taken from the
/// medium itself instead of being recorded as "unknown". Returns `None` when
/// the source carries no recognizable superblock or cannot be read; callers
/// keep their "unknown" fallback.
pub fn detect_fstype(source: &MountSource) -> Option<&'static str> {
    let mut sb = [0u8; SUPERBLOCK_PROBE_BYTES];
    match source {
        // The boot block device is the only whole disk an empty source names.
        MountSource::Block => crate::drivers::block::read_sectors(0, &mut sb).ok()?,
        MountSource::File(node) => {
            // FileNode reads may be short (device tail, page-sized ext4
            // reads); fill as much as the medium gives, the classifier
            // only needs the prefix it can verify.
            let mut done = 0usize;
            while done < sb.len() {
                let n = node.read_at(done, &mut sb[done..]).ok()?;
                if n == 0 {
                    break;
                }
                done += n;
            }
        }
        MountSource::None => return None,
    }
    classify_superblock(&sb)
}

/// The pure classification half of [`detect_fstype`] (no I/O).
fn classify_superblock(sb: &[u8]) -> Option<&'static str> {
    if sb.len() < 512 {
        return None;
    }
    // FAT12/16/32: a boot jump, the 0x55AA boot signature and the BPB's
    // filesystem-type label ("FAT" at 54 for FAT12/16, at 82 for FAT32).
    if matches!(sb[0], 0xEB | 0xE9)
        && sb[510] == 0x55
        && sb[511] == 0xAA
        && (&sb[54..57] == b"FAT" || (sb.len() >= 85 && &sb[82..85] == b"FAT"))
    {
        return Some("vfat");
    }
    // ext2/3/4 share the superblock magic at 0x438. The ext4-only incompat
    // bits (META_BG 0x10, EXTENTS 0x40, 64BIT 0x80, FLEX_BG 0x200) separate
    // it from ext2; ext3 differs from ext2 only by its journal.
    if sb.len() >= 0x43A && sb[0x438] == 0x53 && sb[0x439] == 0xEF {
        let incompat = le32_at(sb, 0x460);
        let compat = le32_at(sb, 0x45C);
        if incompat & (0x10 | 0x40 | 0x80 | 0x200) != 0 {
            return Some("ext4");
        }
        if compat & 0x4 != 0 {
            return Some("ext3");
        }
        return Some("ext2");
    }
    None
}

/// Little-endian u32 at `off`, or 0 when the slice does not reach it.
fn le32_at(sb: &[u8], off: usize) -> u32 {
    match sb.get(off..off + 4) {
        Some(b) => u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        None => 0,
    }
}

/// Root representation for a freshly mounted filesystem.
///
/// procfs is served by the kernel's synthetic resolver, not by the empty
/// `TmpFsNode` that `ProcFs::mount` hands back. Wrapping that node in
/// `MountRoot::Fs` would make the mount the longest match for `/proc/...`
/// and then return NotFound for every entry (`/proc/self` included), because
/// a non-root `MountRoot::Fs` mount does not fall through to the legacy
/// synthetic arms. `MountRoot::Proc` keeps `mount -t proc` behaving like the
/// boot-time pseudo mount instead of shadowing it with an empty directory.
pub fn mount_root_for(fstype: &str, root: Arc<dyn FileNode>) -> MountRoot {
    if fstype == "proc" {
        MountRoot::Proc
    } else {
        MountRoot::Fs(root)
    }
}

#[cfg(test)]
mod propagation_tests {
    use super::*;
    use crate::fs::ns::UserNamespace;

    fn test_ns() -> Arc<MountNamespace> {
        MountNamespace::new_root(UserNamespace::new_root())
    }

    /// Attach a bare mount at `path` and return its mount id.
    fn add(ns: &Arc<MountNamespace>, path: &str) -> u64 {
        mount_add_in(
            ns,
            Mount {
                mountpoint: String::from(path),
                root: MountRoot::Proc,
                fstype: "proc",
                source: None,
                flags: 0,
                open_count: AtomicUsize::new(0),
                layer: 0,
                id: 0,
            },
        )
        .expect("mount_add_in");
        ns.mounts
            .lock()
            .last()
            .expect("mount just inserted")
            .id
    }

    fn id_at(ns: &Arc<MountNamespace>, path: &str) -> u64 {
        ns.mounts
            .lock()
            .iter()
            .find(|m| m.mountpoint == path)
            .unwrap_or_else(|| panic!("no mount at {path}"))
            .id
    }

    #[test]
    fn shared_round_trip_and_private_clear() {
        let ns = test_ns();
        let root = add(&ns, "/");
        assert_eq!(propagation_of(ns.id, root), Propagation::default());
        assert_eq!(set_propagation_in(&ns, "/", MS_SHARED), Ok(()));
        let p = propagation_of(ns.id, root);
        assert!(p.peer_group != 0);
        // Making an already-shared mount shared keeps its group (Linux).
        assert_eq!(set_propagation_in(&ns, "/", MS_SHARED), Ok(()));
        assert_eq!(propagation_of(ns.id, root).peer_group, p.peer_group);
        // MS_PRIVATE clears the group (and any master / unbindable).
        assert_eq!(set_propagation_in(&ns, "/", MS_PRIVATE), Ok(()));
        assert_eq!(propagation_of(ns.id, root), Propagation::default());
    }

    #[test]
    fn propagation_matrix_matches_linux() {
        let private = Propagation::default();
        let shared = Propagation {
            peer_group: 7,
            master: 0,
            unbindable: false,
        };
        let slave = Propagation {
            peer_group: 0,
            master: 7,
            unbindable: false,
        };
        let shared_slave = Propagation {
            peer_group: 7,
            master: 9,
            unbindable: false,
        };
        let unbindable = Propagation {
            peer_group: 0,
            master: 0,
            unbindable: true,
        };
        let set_shared = |p: Propagation| {
            (
                Propagation {
                    peer_group: p.peer_group,
                    master: p.master,
                    unbindable: false,
                },
                p.peer_group == 0,
            )
        };
        // MS_SHARED: keeps an existing group, keeps the master, clears
        // unbindable; a group is allocated only when there is none.
        assert_eq!(propagation_matrix(private, MS_SHARED), set_shared(private));
        assert_eq!(propagation_matrix(shared, MS_SHARED), (shared, false));
        assert_eq!(propagation_matrix(slave, MS_SHARED), set_shared(slave));
        assert_eq!(
            propagation_matrix(shared_slave, MS_SHARED),
            (shared_slave, false)
        );
        assert_eq!(
            propagation_matrix(unbindable, MS_SHARED),
            (Propagation::default(), true)
        );
        // MS_SLAVE: a shared mount leaves its group and becomes its slave;
        // a private mount with no master is unchanged.
        assert_eq!(
            propagation_matrix(shared, MS_SLAVE),
            (
                Propagation {
                    peer_group: 0,
                    master: 7,
                    unbindable: false,
                },
                false
            )
        );
        assert_eq!(propagation_matrix(private, MS_SLAVE), (private, false));
        assert_eq!(propagation_matrix(slave, MS_SLAVE), (slave, false));
        assert_eq!(
            propagation_matrix(shared_slave, MS_SLAVE),
            (
                Propagation {
                    peer_group: 0,
                    master: 7,
                    unbindable: false,
                },
                false
            )
        );
        // MS_PRIVATE clears every relation; MS_UNBINDABLE keeps only the flag.
        for cur in [private, shared, slave, shared_slave, unbindable] {
            assert_eq!(
                propagation_matrix(cur, MS_PRIVATE),
                (Propagation::default(), false)
            );
            assert_eq!(
                propagation_matrix(cur, MS_UNBINDABLE),
                (unbindable, false)
            );
        }
        // The reported statmount word.
        assert_eq!(private.type_mask(), MS_PRIVATE);
        assert_eq!(shared.type_mask(), MS_SHARED);
        assert_eq!(slave.type_mask(), MS_SLAVE);
        assert_eq!(unbindable.type_mask(), MS_UNBINDABLE);
        assert_eq!(shared_slave.type_mask(), MS_SHARED | MS_SLAVE);
    }

    #[test]
    fn shared_mount_propagates_to_namespace_clone() {
        let parent = test_ns();
        let root = add(&parent, "/");
        assert_eq!(set_propagation_in(&parent, "/", MS_SHARED), Ok(()));
        let group = propagation_of(parent.id, root).peer_group;
        let child = MountNamespace::clone_from(&parent, UserNamespace::new_root());
        clone_namespace_propagation(&parent, &child);
        assert_eq!(propagation_of(child.id, root).peer_group, group);
        // A mount under the shared root is cloned into the child at the same
        // relative path, as its own mount object, in one shared new group.
        add(&parent, "/mnt");
        let pc = id_at(&parent, "/mnt");
        let cc = id_at(&child, "/mnt");
        assert_ne!(pc, cc);
        let new_group = propagation_of(parent.id, pc).peer_group;
        assert!(new_group != 0);
        assert_ne!(new_group, group);
        assert_eq!(propagation_of(child.id, cc).peer_group, new_group);
        // The clones are peers: a further mount in the child propagates back.
        add(&child, "/mnt/sub");
        assert!(parent
            .mounts
            .lock()
            .iter()
            .any(|m| m.mountpoint == "/mnt/sub"));
    }

    #[test]
    fn slave_receives_but_does_not_send() {
        let parent = test_ns();
        let root = add(&parent, "/");
        assert_eq!(set_propagation_in(&parent, "/", MS_SHARED), Ok(()));
        let group = propagation_of(parent.id, root).peer_group;
        let child = MountNamespace::clone_from(&parent, UserNamespace::new_root());
        clone_namespace_propagation(&parent, &child);
        assert_eq!(set_propagation_in(&child, "/", MS_SLAVE), Ok(()));
        let cp = propagation_of(child.id, root);
        assert_eq!(cp.peer_group, 0);
        assert_eq!(cp.master, group);
        // A mount in the child does not propagate back to the parent ...
        add(&child, "/x");
        assert!(parent.mounts.lock().iter().all(|m| m.mountpoint != "/x"));
        // ... and is a slave of the parent's group.
        assert_eq!(propagation_of(child.id, id_at(&child, "/x")).master, group);
    }

    #[test]
    fn recursive_propagation_applies_to_subtree() {
        let ns = test_ns();
        add(&ns, "/");
        add(&ns, "/a");
        add(&ns, "/a/b");
        assert_eq!(
            set_propagation_in(&ns, "/a", MS_SHARED | MS_REC),
            Ok(())
        );
        for path in ["/a", "/a/b"] {
            assert!(propagation_of(ns.id, id_at(&ns, path)).peer_group != 0);
        }
        // "/" is not under the target and stays private.
        assert_eq!(
            propagation_of(ns.id, id_at(&ns, "/")),
            Propagation::default()
        );
        // Non-recursive MS_PRIVATE clears only the target.
        assert_eq!(set_propagation_in(&ns, "/a", MS_PRIVATE), Ok(()));
        assert_eq!(
            propagation_of(ns.id, id_at(&ns, "/a")),
            Propagation::default()
        );
        assert!(propagation_of(ns.id, id_at(&ns, "/a/b")).peer_group != 0);
    }

    #[test]
    fn umount_detaches_peer_membership() {
        let parent = test_ns();
        let _root = add(&parent, "/");
        assert_eq!(set_propagation_in(&parent, "/", MS_SHARED), Ok(()));
        let child = MountNamespace::clone_from(&parent, UserNamespace::new_root());
        clone_namespace_propagation(&parent, &child);
        add(&parent, "/mnt");
        let child_id = id_at(&child, "/mnt");
        let group = propagation_of(child.id, child_id).peer_group;
        assert!(peer_locations(group).iter().any(|(n, _)| n.id == child.id));
        // Unmounting the child's copy detaches only that namespace from the
        // group; the parent keeps its own peer entry.
        assert_eq!(mount_remove_in(&child, "/mnt", 0), Ok(()));
        assert!(!peer_locations(group).iter().any(|(n, _)| n.id == child.id));
        assert!(peer_locations(group).iter().any(|(n, _)| n.id == parent.id));
        assert_eq!(propagation_of(child.id, child_id), Propagation::default());
        // The parent's copy is untouched.
        assert!(parent.mounts.lock().iter().any(|m| m.mountpoint == "/mnt"));
    }

    #[test]
    fn unbindable_flag_round_trip() {
        let ns = test_ns();
        let id = add(&ns, "/");
        assert_eq!(set_propagation_in(&ns, "/", MS_UNBINDABLE), Ok(()));
        assert_eq!(
            propagation_of(ns.id, id),
            Propagation {
                peer_group: 0,
                master: 0,
                unbindable: true,
            }
        );
        assert_eq!(set_propagation_in(&ns, "/", MS_PRIVATE), Ok(()));
        assert_eq!(propagation_of(ns.id, id), Propagation::default());
        // Requesting two propagation types at once is EINVAL (Linux
        // flags_to_propagation_type).
        assert_eq!(
            set_propagation_in(&ns, "/", MS_SHARED | MS_PRIVATE),
            Err(crate::errno::sys::EINVAL)
        );
        // So is a non-mountpoint path.
        assert_eq!(
            set_propagation_in(&ns, "/not-a-mountpoint", MS_SHARED),
            Err(crate::errno::sys::EINVAL)
        );
    }
}

