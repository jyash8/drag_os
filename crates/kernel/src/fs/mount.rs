//! Mount table and mount/unmount primitives.
//!
//! `MOUNTS` is consulted by path resolution (`fs::mod::lookup_relative_to`)
//! before the legacy hardcoded arms. Every filesystem is a table entry.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::string::ToString;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use crate::arch::sync::spinlock::SpinLock;
use crate::fs::tmpfs::TmpFsNode;
use crate::fs::vfs::{FileNode, VNode};
use crate::fs::ns::NamespaceKind;
use crate::tasks::{self, PROCESS_TABLE};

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
}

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
                        if depth >= 40 {
                            return MountResolve::NotFound;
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
        None => return Err(crate::arch::x86_64::syscalls::EINVAL),
    };
    let mnt = &mounts[idx];
    let new_flags = (mnt.flags | set_flags) & !clr_flags;
    let new_mnt = Mount {
        mountpoint: mnt.mountpoint.clone(),
        root: mnt.root.clone(),
        fstype: mnt.fstype,
        source: mnt.source.clone(),
        flags: new_flags,
        open_count: AtomicUsize::new(mnt.open_count.load(core::sync::atomic::Ordering::Relaxed)),
        layer: mnt.layer,
        id: mnt.id,
    };
    mounts.remove(idx);
    mounts.push(Arc::new(new_mnt));
    Ok(())
}

pub static MOUNTS: SpinLock<Vec<Arc<Mount>>> = SpinLock::new(Vec::new());
pub static ROOT_NS_MOUNTS: SpinLock<Vec<Arc<Mount>>> = SpinLock::new(Vec::new());

/// Source of `Mount::layer` ids. Monotonic and global; ids only need to be
/// unique among the mounts present in one namespace, which a global counter
/// trivially guarantees.
static NEXT_LAYER: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(1);

fn is_pseudo(fstype: &str) -> bool {
    matches!(fstype, "proc" | "sysfs" | "devtmpfs" | "tmpfs" | "cgroup2")
}

pub fn mount_add(mut m: Mount) -> Result<(), u64> {
    if m.id == 0 {
        m.id = alloc_mount_id();
    }
    let ns = current_ns();
    {
        let mut mounts = ns.mounts.lock();
        // stacking: allow multiple mounts on the same point (top wins)
        mounts.push(Arc::new(m));
    }
    crate::fs::dentry_clear();
    Ok(())
}

pub fn mount_remove(mountpoint: &str, flags: u64) -> Result<(), u64> {
    let detach = flags & MNT_DETACH != 0;
    let ns = current_ns();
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
            return Err(crate::arch::x86_64::syscalls::EINVAL);
        }
        let i = *idxs.last().unwrap();
        if !detach && mounts[i].open_count.load(Ordering::Relaxed) > 0 {
            return Err(crate::arch::x86_64::syscalls::EBUSY);
        }
        let layer = mounts[i].layer;
        if layer != 0 {
            // The topmost "/" is part of a stacked pivot_root layer: detach
            // the whole layer at once, not just the visible entry, so the new
            // root is revealed instead of another old mount at "/".
            mounts.retain(|m| m.layer != layer);
            drop(mounts);
            crate::fs::dentry_clear();
            return Ok(());
        }
        if idxs.len() < 2 {
            return Err(crate::arch::x86_64::syscalls::EINVAL);
        }
        mounts.remove(i);
        drop(mounts);
        crate::fs::dentry_clear();
        return Ok(());
    }

    let idx = mounts.iter().rposition(|m| m.mountpoint == mountpoint);
    match idx {
        Some(i) => {
            if !detach && mounts[i].open_count.load(Ordering::Relaxed) > 0 {
                return Err(crate::arch::x86_64::syscalls::EBUSY);
            }
            mounts.remove(i);
            // Detaching a mount detaches its subtree with it. A plain umount
            // of a directory that still has submounts is EBUSY on Linux; we
            // only cascade here for the lazy (MNT_DETACH) case, which is what
            // bubblewrap uses for `/oldroot`.
            if detach {
                let prefix = alloc::format!("{}/", mountpoint.trim_end_matches('/'));
                mounts.retain(|m| !m.mountpoint.starts_with(&prefix));
            }
            drop(mounts);
            crate::fs::dentry_clear();
            Ok(())
        }
        None => Err(crate::arch::x86_64::syscalls::EINVAL),
    }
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
    Err(crate::arch::x86_64::syscalls::ENODEV)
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
            MountSource::None => return Err(crate::arch::x86_64::syscalls::EINVAL),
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
            MountSource::None => return Err(crate::arch::x86_64::syscalls::EINVAL),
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
            _ => Err(crate::arch::x86_64::syscalls::ENOENT),
        }
    } else {
        Ok(MountSource::None)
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
