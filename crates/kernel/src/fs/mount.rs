//! Mount table and mount/unmount primitives.
//!
//! `MOUNTS` is consulted by path resolution (`fs::mod::lookup_relative_to`)
//! before the legacy hardcoded arms. Every filesystem is a table entry.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::string::ToString;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};

use crate::arch::sync::spinlock::SpinLock;
use crate::fs::reader::{FileReader, GlobalReader, SectorReader};
use crate::fs::tmpfs::TmpFsNode;
use crate::fs::vfs::{FileNode, VNode};

// Mount flags (Linux values)
pub const MS_RDONLY: u64 = 1;
pub const MS_NOSUID: u64 = 2;
pub const MS_NODEV: u64 = 4;
pub const MS_NOEXEC: u64 = 8;
pub const MS_BIND: u64 = 4096;
pub const MS_MGC_VAL: u64 = 0xC0ED0000;
pub const MS_REMOUNT: u64 = 16384;
pub const MS_REC: u64 = 16384;
pub const MS_SILENT: u64 = 1 << 24;
pub const MS_SLAVE: u64 = 1 << 27;
pub const MS_PRIVATE: u64 = 1 << 28;
pub const MNT_DETACH: u64 = 2;

/// What a mount entry's root points at.
///
/// `Fs` is a full filesystem tree (ext4, tmpfs, ...).
/// `VNode` is a single pre-resolved vnode (file bind mount, e.g. /dev/null).
/// `Proc` / `Dev` are pseudo-filesystem dispatchers resolved on demand.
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
}

impl Mount {
    /// Resolve `rel` (path components relative to the mount point) to a VNode.
    /// Returns `None` if the path doesn't exist under this mount.
    pub fn resolve(&self, rel: &str) -> Option<VNode> {
        let parts: Vec<&str> = rel.split('/').filter(|s| !s.is_empty()).collect();
        match &self.root {
            MountRoot::Fs(node) => {
                if parts.is_empty() {
                    return Some(VNode::FsNode {
                        node: node.clone(),
                        cursor: 0,
                    });
                }
                let mut current: Arc<dyn FileNode> = node.clone();
                for part in parts {
                    match current.lookup(part) {
                        Ok(n) => current = n,
                        Err(_) => return None,
                    }
                }
                Some(VNode::FsNode {
                    node: current,
                    cursor: 0,
                })
            }
            MountRoot::VNode(vnode) => {
                if parts.is_empty() {
                    return Some(vnode.clone());
                }
                None
            }
            MountRoot::Proc => crate::fs::procfs::resolve_proc(&rel)
                .map(|pf| VNode::FsNode {
                    node: Arc::new(pf),
                    cursor: 0,
                }),
            MountRoot::Dev => None,  // resolved by legacy arms in fs::mod::lookup
        }
    }

    /// Returns true if writes through this mount are refused (readonly bind/remount).
    pub fn is_readonly(&self) -> bool {
        self.flags & MS_RDONLY != 0
    }
}

pub static MOUNTS: SpinLock<Vec<Arc<Mount>>> = SpinLock::new(Vec::new());
pub static ROOT_NS_MOUNTS: SpinLock<Vec<Arc<Mount>>> = SpinLock::new(Vec::new());

pub fn resolve_mount(canonical: &str) -> Option<(Arc<Mount>, String)> {
    // Prefer a per-process namespace once the struct landed; fall back to
    // the global root. `MOUNTS` is retained as a bootstrap alias for the
    // constructors that only carry it.
    let _bootstrap = crate::fs::mount::ensure_root_namespace();
    let mounts = MOUNTS.lock();
    let mut best: Option<(usize, Arc<Mount>)> = None;
    for m in mounts.iter() {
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
            if best.as_ref().map_or(true, |(bl, _)| len > *bl) {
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
            canonical[m.mountpoint.len() + 1..].to_string()
        };
        (m, rel)
    })
}

fn is_pseudo(fstype: &str) -> bool {
    matches!(fstype, "proc" | "sysfs" | "devtmpfs" | "tmpfs")
}

pub fn mount_add(m: Mount) -> Result<(), u64> {
    let ns = current_ns();
    let mut mounts = ns.mounts.lock();
    // stacking: allow multiple mounts on the same point (top wins)
    mounts.push(Arc::new(m));
    Ok(())
}

pub fn mount_remove(mountpoint: &str, _flags: u64) -> Result<(), u64> {
    if mountpoint == "/" {
        return Err(crate::arch::x86_64::syscalls::EINVAL);
    }
    let ns = current_ns();
    let mut mounts = ns.mounts.lock();
    let idx = mounts.iter().rposition(|m| m.mountpoint == mountpoint);
    match idx {
        Some(i) => {
            if mounts[i].open_count.load(Ordering::Relaxed) > 0 {
                return Err(crate::arch::x86_64::syscalls::EBUSY);
            }
            mounts.remove(i);
            Ok(())
        }
        None => Err(crate::arch::x86_64::syscalls::EINVAL),
    }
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
pub struct DevTmpFs;
pub struct TmpFs;
pub struct Ext4Filesystem;
pub struct Ext2Filesystem;
pub struct FuseFilesystem;

impl Filesystem for ProcFs {
    fn name(&self) -> &'static str { "proc" }
    fn mount(&self, _source: MountSource, _flags: u64) -> Result<Arc<dyn FileNode>, u64> {
        Ok(TmpFsNode::new_dir_node())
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
    fs.push(Box::new(SysFs));
    fs.push(Box::new(DevTmpFs));
    fs.push(Box::new(TmpFs));
    fs.push(Box::new(Ext4Filesystem));
    fs.push(Box::new(Ext2Filesystem));
    fs.push(Box::new(FuseFilesystem));
    fs.push(Box::new(crate::fs::vfat::VfatFilesystem));
}

pub fn register_pseudo_mounts() {
    // Phase 1: register the canonical pseudo-filesystems so `mount`/`umount`
    // accounting works. Resolution still goes through the legacy arms.
    let mounts = [
        ("/proc", "proc"),
        ("/sys", "sysfs"),
        ("/dev", "devtmpfs"),
        ("/tmp", "tmpfs"),
    ];
    for (mp, fs) in mounts {
        let root = TmpFsNode::new_dir_node();
        let m = Mount {
            mountpoint: String::from(mp),
            root: MountRoot::Fs(root),
            fstype: fs,
            source: None,
            flags: 0,
            open_count: AtomicUsize::new(0),
        };
        let _ = mount_add(m);
    }
    let m = Mount {
        mountpoint: String::from("/proc/modules"),
        root: MountRoot::Fs(crate::module::proc_modules_node()),
        fstype: "procmodules",
        source: None,
        flags: 0,
        open_count: AtomicUsize::new(0),
    };
    let _ = mount_add(m);
    ensure_root_namespace();
}
pub fn record_open(path: &str) {
    let canonical = crate::fs::canonicalize_path("/", path);
    if let Some((m, _)) = resolve_mount(&canonical) {
        m.open_count.fetch_add(1, Ordering::Relaxed);
    }
}

pub fn record_close(path: &str) {
    let canonical = crate::fs::canonicalize_path("/", path);
    if let Some((m, _)) = resolve_mount(&canonical) {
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
    let ns = Arc::new(crate::fs::ns::MountNamespace {
        mounts: SpinLock::new(mounts),
        owner: userns,
    });
    *ROOT_MOUNT_NAMESPACE.lock() = Some(ns.clone());
    ns
}

pub fn current_mounts() -> Arc<MountNamespace> {
    ensure_root_namespace()
}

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
            if best.as_ref().map_or(true, |(bl, _)| len > *bl) {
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
        let p = t.process.lock();
        return p.namespaces.mntns.clone();
    }
    ensure_root_namespace()
}

pub fn resolve_mount_current(canonical: &str) -> Option<(Arc<Mount>, String)> {
    resolve_mount_in(&current_ns(), canonical)
}
