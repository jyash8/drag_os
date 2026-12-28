use crate::sync::spinlock::SpinLock;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::string::ToString;
use alloc::sync::Arc;
use alloc::vec::Vec;
use shared::memory::allocator::FrameAllocator;
use vfs::{FileNode, VNode};

pub mod cgroup;
pub mod devdri;
pub mod devinput;
pub mod dirent;
pub mod ext2;
pub mod ext4;
pub mod firmware;
pub mod inotify;
pub mod kmsg;
pub mod mount;
pub mod mount_api;
pub mod ns;
pub mod perm;
pub mod pidfd;
pub mod procfs;
pub mod pty;
pub mod reader;
pub mod sysfs;
pub mod tar;
pub mod tmpfs;
pub mod udev;
pub mod vfat;
pub mod vfs;

/// Runtime-loaded initrd (tar archive) placed in physical memory by the
/// bootloader and exposed through HHDM. Set once during boot from
/// `BootInfo.initrd`; `None` when the bootloader found no archive.
pub static INITRD: SpinLock<Option<&'static [u8]>> = SpinLock::new(None);
pub static ROOT_NODE: SpinLock<Option<Arc<dyn FileNode>>> = SpinLock::new(None);
/// Dentry cache: maps canonical path -> VNode. Accelerates path lookups for
/// frequently-accessed files (e.g. /bin/sh, /usr/bin/foot). Invalidated on
/// unlink/rename and cleared when the root filesystem changes.
///
/// Size bounded at 256 entries; on overflow the oldest entry is evicted.
pub static DENTRY_CACHE: SpinLock<BTreeMap<alloc::string::String, VNode>> =
    SpinLock::new(BTreeMap::new());
pub static DENTRY_CACHE_ORDER: SpinLock<alloc::vec::Vec<alloc::string::String>> =
    SpinLock::new(alloc::vec::Vec::new());
const DENTRY_CACHE_MAX: usize = 256;
/// Handles of the mounted disk filesystem for sync/fsync (whichever mounted).
pub static MOUNTED_EXT4: SpinLock<Option<Arc<ext4::Ext4Fs>>> = SpinLock::new(None);
pub static MOUNTED_EXT2: SpinLock<Option<Arc<ext2::Ext2Fs>>> = SpinLock::new(None);
pub static MOUNTED_VFAT: SpinLock<Option<Arc<vfat::VfatFs>>> = SpinLock::new(None);

/// Flush all dirty filesystem blocks and superblocks to disk.
static SYNC_REQ: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static SYNC_DONE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static SYNC_SERIAL: crate::sync::spinlock::SleepMutex<()> =
    crate::sync::spinlock::SleepMutex::named("fs_sync", ());

/// Coalesced filesystem sync (Linux JBD2 commit-sequence shape):
/// every caller stamps a monotonic `target` sequence number before taking
/// `SYNC_SERIAL`. If an earlier caller's flush already ran with
/// `done_to >= target`, return immediately with zero redundant I/O.
/// Durability is preserved because every write issued before `sync_all`
/// entered happened-before the covering flush's drain.
pub fn sync_all() {
    use core::sync::atomic::Ordering;
    let target = SYNC_REQ.fetch_add(1, Ordering::AcqRel) + 1;
    let _g = SYNC_SERIAL.lock();
    if SYNC_DONE.load(Ordering::Acquire) >= target {
        return;
    }
    let done_to = SYNC_REQ.load(Ordering::Acquire);
    // Sleeping-lock audit: clone the Arc out under a brief guard first.
    // The old `if let Some(fs) = MOUNTED_*.lock().as_ref()` form kept the
    // scrutinee-temporary guard alive across the whole body (AGENTS.md
    // §16.12) while the flush parks in blk io -- an irqsave holder parked
    // across the transfer (BLK_DEV precedent).
    // Scoped-block clone-out (NOT lock().clone() in the if-let
    // scrutinee: that temporary guard would still live across the body).
    let fs4 = { MOUNTED_EXT4.lock().clone() };
    if let Some(fs) = fs4 {
        let _ = fs.sync_all();
    }
    let fs2 = { MOUNTED_EXT2.lock().clone() };
    if let Some(fs) = fs2 {
        let _ = fs.cache.sync();
        let _ = fs.update_superblock();
    }
    let fsv = { MOUNTED_VFAT.lock().clone() };
    if let Some(fs) = fsv {
        let _ = fs.sync_all();
    }
    SYNC_DONE.store(done_to, Ordering::Release);
}

/// Points the initrd at `base + size` in the higher-half direct map.
pub fn set_initrd(hhdm_base: u64, base: u64, size: usize) {
    *INITRD.lock() =
        Some(unsafe { core::slice::from_raw_parts((hhdm_base + base) as *const u8, size) });
}

/// Frees the initrd memory pages and clears the global reference.
/// Call this once the root filesystem (ext2/ext4) is mounted and the tar
/// is no longer needed, to reclaim the bootloader-allocated region.
pub fn clear_initrd() {
    let mut guard = INITRD.lock();
    if let Some(slice) = guard.as_ref() {
        let ptr = slice.as_ptr() as u64;
        let size = slice.len();
        let pages = (size + shared::memory::address::PAGE_SIZE as usize - 1)
            / shared::memory::address::PAGE_SIZE as usize;
        let hhdm = shared::boot::boot_info::HHDM_BASE.0;
        let first_page_virt = ptr & !(shared::memory::address::PAGE_SIZE - 1);
        let mut alloc = crate::memory::FRAME_ALLOCATOR.lock();
        for i in 0..pages {
            let v = first_page_virt + (i * shared::memory::address::PAGE_SIZE as usize) as u64;
            let phys = v - hhdm;
            alloc.dealloc_pages(shared::memory::address::PhysAddr(phys), 1);
        }
        drop(alloc);
        crate::dprintln!("[initrd] freed {} pages ({} bytes)", pages, size);
    }
    *guard = None;
    dentry_clear();
}

/// Mounts the ext2/ext4 root filesystem. Returns `true` if it mounted successfully.
/// When it returns `true`, the TAR initrd is not needed and `set_initrd` should
/// be skipped entirely (ext2/ext4 is the only filesystem in use).
pub fn mount_root() -> bool {
    crate::fs::mount::register_default_filesystems();

    // Registry-first: mount the first disk/partition whose probed filesystem
    // is ext4/ext3/ext2/vfat. This replaces the single-global-device
    // assumption and enables root on partitions (`PARTUUID=`/`UUID=` select
    // the same registry entries via mount(2)).
    let disks = crate::drivers::block::list_disks();
    for info in &disks {
        let disk_id = info.id;
        match info.fstype {
            Some("ext4") | Some("ext3") | Some("ext2") => {
                let reader = Arc::new(reader::DiskReader::new(disk_id));
                if let Some(fs) = ext4::Ext4Fs::open_rw(reader.clone()) {
                    if let Ok(root) = ext4::Ext4Node::new(fs.clone(), ext4::structs::EXT4_INODE_ROOT) {
                        let root_arc = Arc::new(root);
                        crate::tprintln!("Mounted Ext4 filesystem");
                        crate::dprintln!("[mount] ROOT=ext4 disk={}", info.name);
                        *ROOT_NODE.lock() = Some(root_arc.clone());
                        *MOUNTED_EXT4.lock() = Some(fs);
                        crate::fs::mount::mount_add(crate::fs::mount::Mount {
                            mountpoint: String::from("/"),
                            root: crate::fs::mount::MountRoot::Fs(root_arc),
                            fstype: "ext4",
                            source: Some(info.name.clone()),
                            flags: 0,
                            open_count: core::sync::atomic::AtomicUsize::new(0),
                            layer: 0,
                            id: 0,
                        }).ok();
                        dentry_clear();
                        return true;
                    }
                }
                if info.fstype == Some("ext2") {
                    if let Some(fs) = ext2::Ext2Fs::open(reader) {
                        if let Ok(root) = ext2::Ext2Node::new(fs.clone(), ext2::structs::EXT2_INODE_ROOT) {
                            let root_arc = Arc::new(root);
                            crate::tprintln!("Mounted Ext2 filesystem");
                            crate::dprintln!("[mount] ROOT=ext2 disk={}", info.name);
                            *ROOT_NODE.lock() = Some(root_arc.clone());
                            *MOUNTED_EXT2.lock() = Some(fs);
                            crate::fs::mount::mount_add(crate::fs::mount::Mount {
                                mountpoint: String::from("/"),
                                root: crate::fs::mount::MountRoot::Fs(root_arc),
                                fstype: "ext2",
                                source: Some(info.name.clone()),
                                flags: 0,
                                open_count: core::sync::atomic::AtomicUsize::new(0),
                                layer: 0,
                                id: 0,
                            }).ok();
                            dentry_clear();
                            return true;
                        }
                    }
                }
            }
            Some("vfat") => {
                let node = Arc::new(crate::fs::mount::BlockDiskFile { disk_id });
                if let Ok(root_arc) = crate::fs::mount::mount_fs(
                    "vfat",
                    crate::fs::mount::MountSource::File(node),
                    0,
                ) {
                    crate::tprintln!("Mounted VFAT filesystem");
                    crate::dprintln!("[mount] ROOT=vfat disk={}", info.name);
                    *ROOT_NODE.lock() = Some(root_arc.clone());
                    crate::fs::mount::mount_add(crate::fs::mount::Mount {
                        mountpoint: String::from("/"),
                        root: crate::fs::mount::MountRoot::Fs(root_arc),
                        fstype: "vfat",
                        source: Some(info.name.clone()),
                        flags: 0,
                        open_count: core::sync::atomic::AtomicUsize::new(0),
                        layer: 0,
                        id: 0,
                    }).ok();
                    dentry_clear();
                    return true;
                }
            }
            _ => {}
        }
    }

    // Fallback: legacy single-device probe (the primary registry disk).
    if let Some(fs) = ext4::Ext4Fs::new() {
        crate::dprintln!("[mount] ext4 sb ok");
        let root_res = ext4::Ext4Node::new(fs.clone(), ext4::structs::EXT4_INODE_ROOT);
        if root_res.is_err() {
            crate::dprintln!("[mount] ext4 root inode {} unreadable", ext4::structs::EXT4_INODE_ROOT);
        }
        if let Ok(root) = root_res {
            let root_arc = Arc::new(root);
            crate::tprintln!("Mounted Ext4 filesystem");
            crate::dprintln!("[mount] ROOT=ext4");
            *ROOT_NODE.lock() = Some(root_arc.clone());
            *MOUNTED_EXT4.lock() = Some(fs);
            crate::fs::mount::mount_add(crate::fs::mount::Mount {
                mountpoint: String::from("/"),
                root: crate::fs::mount::MountRoot::Fs(root_arc),
                fstype: "ext4",
                source: Some(String::from("vda")),
                flags: 0,
                open_count: core::sync::atomic::AtomicUsize::new(0),
                layer: 0,
                id: 0,
            }).ok();
            dentry_clear();
            return true;
        }
    }

    if let Some(fs) = ext2::Ext2Fs::new() {
        if let Ok(root) = ext2::Ext2Node::new(fs.clone(), ext2::structs::EXT2_INODE_ROOT) {
            let root_arc = Arc::new(root);
            crate::tprintln!("Mounted Ext2 filesystem");
            crate::dprintln!("[mount] ROOT=ext2");
            *ROOT_NODE.lock() = Some(root_arc.clone());
            *MOUNTED_EXT2.lock() = Some(fs);
            crate::fs::mount::mount_add(crate::fs::mount::Mount {
                mountpoint: String::from("/"),
                root: crate::fs::mount::MountRoot::Fs(root_arc),
                fstype: "ext2",
                source: Some(String::from("vda")),
                flags: 0,
                open_count: core::sync::atomic::AtomicUsize::new(0),
                layer: 0,
                id: 0,
            }).ok();
            dentry_clear();
            return true;
        }
    }
    crate::tprintln!("WARNING: ext2/ext4 mount failed; falling back to TAR initrd");
    crate::dprintln!("[mount] ROOT=initrd (ext2/ext4 mount failed)");
    false
}

pub fn canonicalize_path(cwd: &str, path: &str) -> alloc::string::String {
    fs_core::path::canonicalize_path(cwd, path)
}

/// Canonical absolute path in the *caller's* namespace.
///
/// `lookup()` resolves a path by prefixing the process root onto absolute
/// paths and using the process cwd for relative ones. Anything that records a
/// path for later comparison (mount points, a new root) must use the same
/// rule, or a mount made with a relative target — which is exactly what bwrap
/// does after `chdir(base_path)` — is stored as `"proc"` and never matches the
/// canonical `"/newroot/proc"` a later lookup produces.
pub fn canonicalize_user(path: &str) -> alloc::string::String {
    let (cwd, root) = match crate::tasks::current_thread() {
        Some(t) => {
            let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
            (p.cwd.clone(), p.root.clone())
        }
        None => (alloc::string::String::from("/"), alloc::string::String::from("/")),
    };
    let full = if path.starts_with('/') {
        let mut p = root;
        if !p.ends_with('/') {
            p.push('/');
        }
        p.push_str(&path[1..]);
        p
    } else {
        alloc::string::String::from(path)
    };
    canonicalize_path(&cwd, &full)
}

/// Resolve symlinks in the final component (repeatedly, bounded),
/// returning the real path. Used for `/proc/self/exe`, which Linux
/// reports fully resolved — programs like firefox's XPCOMGlueLoad
/// derive their library directory from it, so a symlink path
/// (`/usr/bin/firefox` -> `../lib/firefox/firefox-bin`) must resolve.
pub fn resolve_symlink_path(path: &str) -> alloc::string::String {
    let mut cur = canonicalize_path("/", path);
    for _ in 0..40 {
        // Synthetic procfs symlinks (/proc/self/exe, /proc/<pid>/exe,
        // /proc/self/fd/N, ...) are not children of an FsNode directory
        // (lookup("/proc/self") is a plain VNode::Directory), so the
        // parent-walk below cannot see them. Resolve through procfs first:
        // without this, execve("/proc/self/exe") stores "/proc/self/exe"
        // as exe_path, and a later readlink("/proc/self/exe") answers that
        // literal path, so the process derives its asset directory as
        // /proc/self and cannot open icudtl.dat (Chromium CHECK-crashes).
        if let Some(rel) = cur.strip_prefix("/proc/") {
            if let Some(pf) = procfs::resolve_proc(rel.trim_end_matches('/')) {
                if let Ok(target) = pf.node.read_link() {
                    cur = if target.starts_with('/') {
                        canonicalize_path("/", &target)
                    } else {
                        let parent = cur.rsplit_once('/').map(|(p, _)| p).unwrap_or("/");
                        canonicalize_path(if parent.is_empty() { "/" } else { parent }, &target)
                    };
                    continue;
                }
            }
        }
        let (parent, name) = match cur.rsplit_once('/') {
            Some((p, n)) => (
                if p.is_empty() {
                    alloc::string::String::from("/")
                } else {
                    p.to_string()
                },
                n.to_string(),
            ),
            None => break,
        };
        let parent_node = match lookup(&parent) {
            Some(crate::fs::vfs::VNode::FsNode { node, .. }) => node,
            _ => break,
        };
        let child = match parent_node.lookup(&name) {
            Ok(c) => c,
            Err(_) => break,
        };
        match child.read_link() {
            Ok(target) => {
                cur = if target.starts_with('/') {
                    canonicalize_path("/", &target)
                } else {
                    canonicalize_path(&parent, &target)
                };
            }
            Err(_) => break,
        }
    }
    cur
}

/// Parse an ALSA node name under /dev/snd: `controlC<n>[D0]` or
/// `pcmC<n>D<d>{p,c}`. Resolved against the live sound-core registry;
/// `None` (unknown card/device/direction) is ENOENT to the caller.
fn lookup_snd(rest: &str) -> Option<VNode> {
    use crate::drivers::sound::{card, CAPTURE, PLAYBACK};
    fn uint(s: &str) -> Option<u32> {
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) { return None; }
        s.parse().ok()
    }
    if let Some(n) = rest.strip_prefix("controlC") {
        let num = n.strip_suffix("D0").unwrap_or(n);
        let card_no = uint(num)?;
        return card(card_no).map(|_| VNode::SndControlDevice { card: card_no });
    }
    if let Some(n) = rest.strip_prefix("pcmC") {
        let (dir, body) = if let Some(b) = n.strip_suffix('p') {
            (PLAYBACK, b)
        } else if let Some(b) = n.strip_suffix('c') {
            (CAPTURE, b)
        } else {
            return None;
        };
        let (card_s, dev_s) = body.split_once('D')?;
        let card_no = uint(card_s)?;
        let dev = uint(dev_s)?;
        let c = card(card_no)?;
        let pcm = c.pcms.iter().find(|p| p.device == dev)?;
        return pcm.streams[dir].clone().map(|sub| VNode::SndPcmDevice { sub });
    }
    None
}

pub fn lookup(path: &str) -> Option<VNode> {
    let (cwd, root) = match crate::tasks::current_thread() {
        Some(t) => {
            let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
            (p.cwd.clone(), p.root.clone())
        }
        None => (alloc::string::String::from("/"), alloc::string::String::from("/")),
    };
    // Absolute paths resolve against the process root; relative against cwd.
    let path = if path.starts_with('/') {
        let mut p = root;
        if !p.ends_with('/') {
            p.push('/');
        }
        p.push_str(&path[1..]);
        p
    } else {
        path.to_string()
    };
    lookup_relative_to(&cwd, &path)
}

/// Why a lookup failed.
///
/// The distinction matters to the caller: Linux answers `EACCES` when a
/// directory on the path cannot be searched and `ENOENT` when the path simply
/// does not exist, and a program that cannot tell them apart cannot tell "you
/// may not look here" from "there is nothing here" — so it reports the wrong
/// thing, or retries, or gives up on the wrong branch.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LookupError {
    /// No such file or directory.
    NotFound,
    /// A directory on the path is not searchable by this caller.
    Denied,
    /// More than MAXSYMLINKS links were followed (Linux ELOOP).
    Loop,
}

/// Look `path` up relative to `cwd`, discarding the reason for a failure.
pub fn lookup_relative_to(cwd: &str, path: &str) -> Option<VNode> {
    lookup_relative_to_checked(cwd, path).ok()
}

/// Look `path` up relative to the process's working directory, keeping the
/// reason for a failure.
pub fn lookup_checked(path: &str) -> Result<VNode, LookupError> {
    let (cwd, root) = match crate::tasks::current_thread() {
        Some(t) => {
            let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
            (p.cwd.clone(), p.root.clone())
        }
        None => (alloc::string::String::from("/"), alloc::string::String::from("/")),
    };
    let path = if path.starts_with('/') {
        let mut p = root;
        if !p.ends_with('/') {
            p.push('/');
        }
        p.push_str(&path[1..]);
        p
    } else {
        path.to_string()
    };
    lookup_relative_to_checked(&cwd, &path)
}

pub fn lookup_relative_to_checked(cwd: &str, path: &str) -> Result<VNode, LookupError> {
    lookup_relative_to_checked_inner(cwd, path, 0)
}

fn lookup_relative_to_checked_inner(
    cwd: &str,
    path: &str,
    depth: u32,
) -> Result<VNode, LookupError> {
    let canonical = canonicalize_path(cwd, path);
    // The caller's identity, fetched once, before any lock is taken: the walk
    // below holds ROOT_NODE while it descends and `current_creds` locks the
    // process (AGENTS.md §1 puts process.lock() innermost).
    let creds = perm::current_creds();

    // The dentry cache is a shortcut that skips the traversal check, so only a
    // caller that cannot lose the check may use it. For anyone else the path
    // is walked, which is what applies the per-component `x` rule below.
    if creds.as_ref().map_or(true, |c| c.bypasses_dac()) {
        let cache = DENTRY_CACHE.lock();
        if let Some(vnode) = cache.get(&canonical) {
            return Ok(vnode.clone());
        }
    }

    let mut clean_owned: Option<alloc::string::String> = None;
    let clean = canonical.trim_start_matches('/');

    // Descending into a directory needs the right to search it. This is what
    // makes `/root/secret` unreachable to an unprivileged caller even when
    // `secret` is itself world-readable: the `x` bit is checked on every
    // directory the path passes *through*, not on the final component (which
    // `open` checks with its real intent, so `stat` of a `000` file still
    // works).
    let may_search = |dir: &dyn FileNode| -> Result<(), LookupError> {
        match &creds {
            Some(c) => {
                let perms = perm::perms_of(dir);
                if perm::check(&perms, c, perm::Access::Execute).is_allow() {
                    Ok(())
                } else {
                    Err(LookupError::Denied)
                }
            }
            None => Ok(()),
        }
    };

    // Phase 1: consult the mount table before the legacy hardcoded arms.
    if let Some((mnt, rel)) = crate::fs::mount::resolve_mount_current(&canonical) {
        // Resolve `rel` under the mount root. Proc/Dev mounts return NotFound
        // here and fall through to the legacy arms below (e.g. /proc/self,
        // /dev/null).
        match mnt.resolve(&rel, &|dir: &dyn FileNode| may_search(dir)) {
            crate::fs::mount::MountResolve::Found(vnode) => {
                if !canonical.starts_with("/proc") && !canonical.starts_with("proc") {
                    dentry_insert(&canonical, vnode.clone());
                }
                return Ok(vnode);
            }
            crate::fs::mount::MountResolve::Denied => return Err(LookupError::Denied),
            crate::fs::mount::MountResolve::Eloop => return Err(LookupError::Loop),
            crate::fs::mount::MountResolve::Absolute(target) => {
                // A symlink inside this mount named the process root, which is
                // outside the mount. Re-enter at the top so mount resolution
                // runs again for the target.
                if depth >= 40 {
                    return Err(LookupError::Loop);
                }
                let root_prefix = match crate::tasks::current_thread() {
                    Some(t) => crate::tasks::thread_process(&t).lock().root.clone(),
                    None => String::from("/"),
                };
                let mut resolved = root_prefix;
                if !resolved.ends_with('/') {
                    resolved.push('/');
                }
                resolved.push_str(target.trim_start_matches('/'));
                return lookup_relative_to_checked_inner("/", &resolved, depth + 1);
            }
            crate::fs::mount::MountResolve::NotFound => {
                if let Some(sock) = crate::syscalls::net::has_listener(&canonical) {
                    return Ok(VNode::UnixSocket(sock));
                }
                // A devtmpfs/devpts mount's entries are the kernel's synthetic
                // device nodes, not files on the underlying filesystem, so they
                // exist wherever the mount appears. bubblewrap resolves its
                // bind sources through `/oldroot/dev/null` after the first
                // pivot_root; without this remap that path is simply "not a
                // file" and every `--dev` setup dies.
                if mnt.fstype == "devtmpfs" {
                    clean_owned = Some(alloc::format!("dev/{}", rel));
                } else if mnt.fstype == "devpts" {
                    clean_owned = Some(alloc::format!("dev/pts/{}", rel));
                } else if mnt.fstype == "sysfs" {
                    clean_owned = Some(alloc::format!("sys/{}", rel));
                } else if mnt.fstype == "udevfs" {
                    // The udev mount's root is a boot-time snapshot; anything
                    // registered later (USB hotplug input devices) is only in
                    // the live registry. Re-enter the synthetic lookup arm so
                    // every lookup sees the current device set, not the set
                    // that existed when the mount was created.
                    clean_owned = Some(alloc::format!("run/udev/{}", rel));
                } else if !matches!(mnt.root, crate::fs::mount::MountRoot::Proc) {
                    // The boot root filesystem mount ("/", ext4/ext2) covers
                    // every path. When it returns NotFound the kernel's
                    // synthetic paths (/run/udev, /dev/input, /sys, /proc,
                    // /tmp) must still be reachable through the legacy
                    // hardcoded arms below. Only bail early for non-root
                    // mounts whose fs has exclusive ownership of the
                    // namespace it covers — and for a pivoted-in tmpfs/other
                    // root at "/": falling through there leaks the synthetic
                    // /proc into every new root (bwrap's mkdir("proc") in its
                    // tmpfs root found the host /proc and died EEXIST).
                    // A bind mount at /proc shadows the procfs mount for
                    // ordinary entries, but magic links under it
                    // (/proc/self/fd/N — bwrap's bind src/tgt) must still
                    // resolve through the legacy procfs arms.
                    let proc_bind_shadow = mnt.mountpoint == "/proc"
                        && canonical.starts_with("/proc");
                    if (mnt.mountpoint != "/" && !proc_bind_shadow)
                        || (mnt.mountpoint == "/"
                            && mnt.fstype != "ext4"
                            && mnt.fstype != "ext2")
                    {
                        return Err(LookupError::NotFound);
                    }
                    // boot root mount: fall through to the hardcoded arms.
                }
            }
        }
    }

    let clean = clean_owned.as_deref().unwrap_or(clean);

    if clean == "dev/pcspeaker" {
        return Ok(VNode::PcSpeakerDevice);
    }
    if clean == "dev/dsp" || clean == "dev/audio" || clean == "dev/mixer" {
        return Ok(VNode::DspAudioDevice);
    }
    if clean == "dev/ptmx" || clean == "ptmx" {
        let (_id, pty) = pty::alloc_pty();
        return Ok(VNode::PtyMaster(pty));
    }
    if clean.starts_with("dev/pts/") || clean.starts_with("pts/") {
        let suffix = if clean.starts_with("dev/pts/") {
            &clean["dev/pts/".len()..]
        } else {
            &clean["pts/".len()..]
        };
        if let Ok(id) = suffix.parse::<u32>() {
            if let Some(pty) = pty::get_pty(id) {
                let mut p = pty.lock();
                // A locked slave must not count as opened (open(2) will
                // fail EIO in the caller); only an unlocked open marks
                // the side live and claims the foreground group.
                if !p.locked {
                    p.slave_open = true;
                    p.slave_opened_once = true;
                    if p.pgrp == 0 {
                        p.pgrp = crate::tasks::get_current_pid() as i32;
                    }
                }
                drop(p);
                return Ok(VNode::PtySlave(pty));
            }
        }
        return Err(LookupError::NotFound);
    }
    // Linux's rule: /dev/tty, /dev/console and /dev/tty0 all mean "the current
    // virtual terminal"; /dev/ttyN names VT N specifically. Resolving 0 at
    // *access* time rather than at open time is what lets a program that opened
    // /dev/tty0 follow the user across a VT switch, which is the point of the
    // tty0 alias.
    if clean == "dev/tty" || clean == "dev/console" || clean == "dev/tty0" {
        return Ok(VNode::TtyDevice { vt: 0 });
    }
    if let Some(num) = clean.strip_prefix("dev/tty") {
        if let Ok(n) = num.parse::<u16>() {
            if (1..=crate::graphics::vt::MAX_VTS as u16).contains(&n) {
                return Ok(VNode::TtyDevice { vt: n });
            }
            // A VT that does not exist must not silently fall back to the
            // current console: that would let a program scribble on VT 1 while
            // believing it had a screen of its own.
            return Err(LookupError::NotFound);
        }
    }
    if clean == "dev/fb0" || clean == "dev/fb" {
        return Ok(VNode::FbDevice { cursor: 0 });
    }
    // ── Dynamic /dev/input synthetic filesystem ──────────────────────────────
    if clean == "dev/input" || clean == "dev/input/" {
        return Ok(VNode::FsNode {
            node: Arc::new(devinput::DevInputDir),
            cursor: 0,
        });
    }
    if clean == "dev/input/by-path" || clean == "dev/input/by-path/" {
        return Ok(VNode::FsNode {
            node: Arc::new(devinput::DevInputByPathDir),
            cursor: 0,
        });
    }
    if clean == "dev/input/by-id" || clean == "dev/input/by-id/" {
        return Ok(VNode::FsNode {
            node: Arc::new(devinput::DevInputByIdDir),
            cursor: 0,
        });
    }
    if let Some(target) = clean.strip_prefix("dev/input/by-path/") {
        if let Some(minor) = devinput::resolve_by_path(target) {
            return Ok(VNode::InputEventDevice { minor });
        }
    }
    if let Some(target) = clean.strip_prefix("dev/input/by-id/") {
        if let Some(minor) = devinput::resolve_by_id(target) {
            return Ok(VNode::InputEventDevice { minor });
        }
    }
    if clean == "dev/input/mice" {
        return devinput::mouse_minor()
            .map(|minor| VNode::InputMiceDevice { minor })
            .ok_or(LookupError::NotFound);
    }
    if let Some(rest) = clean.strip_prefix("dev/input/mouse") {
        if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(n) = rest.parse::<usize>() {
                return devinput::mouse_minor_at(n)
                    .map(|minor| VNode::InputEventDevice { minor })
                    .ok_or(LookupError::NotFound);
            }
        }
    }
    if clean == "dev/input/events" {
        // ponytail: legacy aggregate alias → PS/2 keyboard's own node.
        return crate::drivers::keyboard::input_dev_of("dev/input/events")
            .map(|minor| VNode::InputEventDevice { minor })
            .ok_or(LookupError::NotFound);
    }
    // ponytail: generic eventN (major 13, minor 64+N) gated on the live
    // INPUT_DEV table — unknown minor resolves to nothing (→ ENOENT at
    // open), never an alias to the keyboard. event999 must not route to kbd.
    for prefix in ["dev/input/event", "dev/event"] {
        if let Some(rest) = clean.strip_prefix(prefix) {
            if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
                if let Ok(n) = rest.parse::<usize>() {
                    if crate::drivers::keyboard::INPUT_DEV.lock().contains_key(&n) {
                        return Ok(VNode::InputEventDevice { minor: n });
                    }
                    return Err(LookupError::NotFound);
                }
            }
        }
    }
    if clean == "dev/null" || clean == "dev/full" {
        return Ok(VNode::NullDevice);
    }
    if clean == "dev/kmsg" {
        return Ok(VNode::FsNode {
            node: Arc::new(kmsg::KmsgNode),
            cursor: 0,
        });
    }
    if clean == "dev/zero" {
        return Ok(VNode::ZeroDevice);
    }
    if clean == "dev/urandom" || clean == "dev/random" {
        return Ok(VNode::RandomDevice);
    }
    // ponytail: the serial console, as its own node rather than another VT alias.
    // A TtyDevice write never reaches COM1, so this is the only way userspace
    // output gets to the host -- which is what the test harness reads.
    if clean == "dev/ttyS0" || clean == "dev/ttyS1" || clean == "dev/serial0" {
        return Ok(VNode::SerialDevice);
    }
    // Registered block devices and partitions (/dev/vda, /dev/vda1,
    // /dev/sda, /dev/sda1, /dev/nvme0n1, /dev/nvme0n1p1, ...).
    if let Some(rest) = clean.strip_prefix("dev/") {
        if !rest.is_empty()
            && !rest.contains('/')
            && crate::drivers::block::lookup_disk_by_name(rest).is_some()
        {
            let disk_id = crate::drivers::block::lookup_disk_by_name(rest).unwrap();
            return Ok(VNode::BlockDevice { disk_id, cursor: 0 });
        }
    }
    if clean == "dev/dri" || clean == "dev/dri/" {
        // ponytail: listable alias — the nodes themselves resolve below
        // with per-node minors; the on-disk /dev/dri stays empty.
        return Ok(VNode::FsNode {
            node: Arc::new(devdri::DriDir),
            cursor: 0,
        });
    }
    if clean == "dev/dri/card0" || clean == "dev/dri/card" {
        return Ok(VNode::DrmDevice { minor: 0, file_id: crate::drivers::drm::next_drm_file_id() });
    }
    if clean == "dev/dri/renderD128" || clean == "dev/dri/render" {
        return Ok(VNode::DrmDevice { minor: 128, file_id: crate::drivers::drm::next_drm_file_id() });
    }
    // V4L2 camera nodes (/dev/video0..): resolved against the media registry
    // (evdev pattern: gated on live sources, unknown minor -> ENOENT at open,
    // never an alias). The node is a VNode::FsNode wrapper (videodev::
    // VideoNode) so the central VNode enum needs no new variant; stat reports
    // char major 81 from the node itself.
    if let Some(rest) = clean.strip_prefix("dev/") {
        if let Some(minor) = crate::drivers::media::videodev::parse_video_minor(rest) {
            return crate::drivers::media::videodev::open_video_node(minor)
                .map(|node| VNode::FsNode { node, cursor: 0 })
                .map_err(|_| LookupError::NotFound);
        }
    }
    // ALSA nodes (/dev/snd/controlC<n>[D0], pcmC<n>D<d>{p,c}), resolved
    // against the sound-core registry (evdev pattern: gated on live cards).
    if let Some(rest) = clean.strip_prefix("dev/snd/") {
        if let Some(v) = lookup_snd(rest) {
            return Ok(v);
        }
        return Err(LookupError::NotFound);
    }
    if clean == "dev/fuse" {
        return Ok(VNode::FuseDevice);
    }

    if clean == "proc/self/exe" {
        // Report the process's real executable: the loader derives $ORIGIN
        // and the library search directory from this path (XPCOMGlueLoad),
        // so a hardcoded answer sends it to the wrong directory. Mirrors
        // the procfs SelfExe node (fs/procfs.rs), which already uses
        // exe_path; the fallback only covers an unset path.
        if let Some(thread) = crate::tasks::current_thread() {
            let proc_tmp = thread.lock().process.clone();
            let p = proc_tmp.lock();
            if !p.exe_path.is_empty() && p.exe_path != "/proc/self/exe" {
                let path = p.exe_path.clone();
                drop(p);
                return lookup(&path).ok_or(LookupError::NotFound);
            }
        }
        return lookup("/bin/mywima").ok_or(LookupError::NotFound);
    }

    if clean.starts_with("proc/self/fd/") || (clean.starts_with("proc/") && clean.contains("/fd/")) {
        if let Some(fd_str) = clean.rsplit('/').next() {
            if let Ok(fd_num) = fd_str.parse::<usize>() {
                if let Some(thread) = crate::tasks::current_thread() {
                    let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
                    if let Some(Some(slot)) = p.files.lock().fd_table.get(fd_num) {
                        return Ok(slot.lock().clone_vnode());
                    }
                }
            }
        }
    }

    // Only `/proc` itself and the two paths we actually implement exist. This used
    // to claim EVERY `/proc/...` path as a directory, so `open("/proc/self/cgroup")`
    // succeeded and returned a directory vnode whose `read` yields 0 forever.
    //
    // That is not a harmless wrong answer: Rust's runtime probes for CPU count
    // by reading `/proc/self/cgroup` (and friends) and loops until the read
    // returns something other than EOF, so the process spun at ~2M read(2) per
    // 8 s and never made progress. zellij's screen thread stalled in exactly
    // that loop, so it never reached `openpty` and never created a pane.
    //
    // Linux returns ENOENT for a procfs entry that does not exist. Matching
    // that is what makes a probing program give up instead of spinning.
    if clean == "proc" {
        return Ok(VNode::Directory { name: "proc".into(), cursor: 0 });
    }
    if clean == "proc/self" {
        return Ok(VNode::Directory { name: "self".into(), cursor: 0 });
    }
    // /proc/asound/* - the same live sound-core registry view the mount-table
    // procfs serves (fs/procfs.rs asound arm). This legacy arm is reached only
    // when /proc is not mounted through the mount table (early boot, an
    // unmounted /proc, or a bind mount shadowing it), so it must not keep a
    // second, stale copy of the card list: delegate to the one procfs
    // resolver. A card that is not registered has no entry, so a stale path
    // is ENOENT rather than an invented device.
    if clean == "proc/asound" || clean.starts_with("proc/asound/") {
        let rel = clean.trim_start_matches("proc/");
        return match procfs::resolve_proc(rel.trim_end_matches('/')) {
            Some(pf) => Ok(VNode::FsNode {
                node: Arc::new(pf),
                cursor: 0,
            }),
            None => Err(LookupError::NotFound),
        };
    }
    // /proc/net/wireless: the 802.11 control surface (drivers/wifi). This is
    // the only userspace entry point for scan results and association:
    // reading the node runs one probe exchange (the synthetic medium in
    // harness boots) and renders the link state plus the stored BSS table as
    // text; writing it submits one small command (`scan`, `connect <bssid>`,
    // `disconnect` -- see WifiScanNode). The procfs mount has no wireless
    // entry, so this legacy arm is what resolves it; /proc/net's directory
    // listing does not include it (kept scoped).
    if clean == "proc/net/wireless" {
        return Ok(VNode::FsNode {
            node: Arc::new(WifiScanNode),
            cursor: 0,
        });
    }
    if clean.starts_with("proc/") {
        return Err(LookupError::NotFound);
    }

    if clean == "sys" || clean.starts_with("sys/") {
        let rel = clean.trim_start_matches("sys").trim_start_matches('/');
        if let Some(node) = sysfs::resolve(rel) {
            return Ok(VNode::FsNode { node, cursor: 0 });
        }
        return Err(LookupError::NotFound);
    }

    if clean == "tmp" || clean.starts_with("tmp/") {
        let rel = clean.trim_start_matches("tmp").trim_start_matches('/');
        if let Some(node) = tmpfs::resolve(rel, false, false) {
            return Ok(VNode::FsNode { node, cursor: 0 });
        }
    }

    if clean == "run/udev" || clean.starts_with("run/udev/") {
        let rel = clean["run/udev".len()..].trim_start_matches('/');
        if let Some(node) = udev::resolve(rel) {
            return Ok(VNode::FsNode { node, cursor: 0 });
        }
    }

    if clean == "run" || clean.starts_with("run/") {
        let rel = clean.trim_start_matches("run").trim_start_matches('/');
        if let Some(node) = tmpfs::resolve(rel, false, false) {
            return Ok(VNode::FsNode { node, cursor: 0 });
        }
    }

    if let Some(sock) = crate::syscalls::net::has_listener(&canonical) {
        return Ok(VNode::UnixSocket(sock));
    }

    let root_guard = ROOT_NODE.lock();
    if let Some(root) = root_guard.as_ref() {
        let mut current = root.clone();
        drop(root_guard);
        if clean.is_empty() {
            let vnode = VNode::FsNode { node: current, cursor: 0 };
            dentry_insert(&canonical, vnode.clone());
            return Ok(vnode);
        }
        let components: Vec<&str> = clean.split('/').filter(|c| !c.is_empty()).collect();
        let mut walked: Vec<&str> = Vec::new();
        for (idx, component) in components.iter().enumerate() {
            may_search(&*current)?;
            let next = match current.lookup(component) {
                Ok(next) => next,
                Err(_) => return Err(LookupError::NotFound),
            };
            // Follow a symlink at *any* position. A symlink in the middle of a
            // path used to make the walk try to descend into the link inode,
            // which is not a directory, so `/bin/bwrap` (a link to
            // `/usr/bin/bwrap`) resolved to the 14-byte link target and
            // execve loaded that as an ELF. `read_link` returns EINVAL for
            // everything that is not a link, so this costs one cheap call on
            // the common path.
            if let Ok(target) = next.read_link() {
                if depth >= 40 {
                    // Linux answers ELOOP; a walk that cannot terminate is a
                    // failure either way.
                    return Err(LookupError::Loop);
                }
                let rest = &components[idx + 1..];
                let mut resolved = String::new();
                if target.starts_with('/') {
                    // An absolute link target resolves against the process
                    // root, which is the prefix `lookup()` puts on absolute
                    // paths. Re-entering at the top also re-runs mount
                    // resolution for the target.
                    let root_prefix = match crate::tasks::current_thread() {
                        Some(t) => crate::tasks::thread_process(&t).lock().root.clone(),
                        None => String::from("/"),
                    };
                    resolved.push_str(&root_prefix);
                    if !resolved.ends_with('/') {
                        resolved.push('/');
                    }
                    resolved.push_str(target.trim_start_matches('/'));
                } else {
                    // Relative to the directory that contains the link.
                    resolved.push('/');
                    for w in &walked {
                        resolved.push_str(w);
                        resolved.push('/');
                    }
                    resolved.push_str(&target);
                }
                for r in rest {
                    if !resolved.ends_with('/') {
                        resolved.push('/');
                    }
                    resolved.push_str(r);
                }
                return lookup_relative_to_checked_inner("/", &resolved, depth + 1);
            }
            current = next;
            walked.push(*component);
        }
        let vnode = VNode::FsNode { node: current, cursor: 0 };
        dentry_insert(&canonical, vnode.clone());
        return Ok(vnode);
    } else {
        drop(root_guard);
    }

    if let Some(vnode) = tar::find_vnode(&canonical) {
        dentry_insert(&canonical, vnode.clone());
        return Ok(vnode);
    }
    Err(LookupError::NotFound)
}

/// Insert a VNode into the dentry cache, evicting the oldest entry if full.
fn dentry_insert(path: &str, vnode: VNode) {
    let mut cache = DENTRY_CACHE.lock();
    let mut order = DENTRY_CACHE_ORDER.lock();
    if cache.len() >= DENTRY_CACHE_MAX {
        if let Some(oldest) = order.first().cloned() {
            order.remove(0);
            cache.remove(&oldest);
        }
    }
    cache.insert(path.to_string(), vnode);
    order.push(path.to_string());
}

/// Remove a path from the dentry cache (called on unlink/rename).
pub fn dentry_remove(path: &str) {
    let mut cache = DENTRY_CACHE.lock();
    let mut order = DENTRY_CACHE_ORDER.lock();
    cache.remove(path);
    if let Some(pos) = order.iter().position(|p| p == path) {
        order.remove(pos);
    }
}

/// Remove all cached dentries under `prefix` (e.g. when cgroup
/// `subtree_control` hides/shows controller files dynamically).
pub fn dentry_remove_prefix(prefix: &str) {
    let mut cache = DENTRY_CACHE.lock();
    let mut order = DENTRY_CACHE_ORDER.lock();
    cache.retain(|k, _| !k.starts_with(prefix));
    order.retain(|k| !k.starts_with(prefix));
}

/// Clear the entire dentry cache (called when root filesystem changes).
pub fn dentry_clear() {
    let mut cache = DENTRY_CACHE.lock();
    let mut order = DENTRY_CACHE_ORDER.lock();
    cache.clear();
    order.clear();
}

/// `/proc/net/wireless`: the text view of the 802.11 scan table
/// ([`crate::drivers::wifi`]) and the userspace control surface for the
/// single `wlan0` interface.
///
/// A read at offset 0 first runs one scan, then renders the link state, the
/// last command's error (if any) and the stored table through
/// `wifi::write_scan_results`; later reads of the same descriptor only
/// re-render. A scan failure is not a read error: a boot with no WiFi
/// device, or hardware without a firmware transport, simply has an empty
/// (or previous) table, and the text shows exactly that -- nothing is
/// invented.
///
/// A write submits one command instead of storing file contents:
///
/// | command | effect |
/// |---|---|
/// | `scan` | run a scan now (the same exchange a read runs) |
/// | `connect aa:bb:cc:dd:ee:ff` | associate with that BSSID (it must be in the last scan) |
/// | `disconnect` | tear the association down |
///
/// Anything else is `EINVAL`. The command's errno is kept in
/// [`WIFI_CMD_ERRNO`] and rendered by the next read, so a failed `connect`
/// is visible in the node's text and not only in the write's return value.
struct WifiScanNode;

/// Last write command's errno for `/proc/net/wireless` (0 = none, or the
/// last command succeeded).
///
/// Interface-wide state rather than a field of [`WifiScanNode`]: the dentry
/// cache can hand the read fd a different node instance than the one the
/// write fd used, while this describes the one `wlan0` (the same reasoning
/// that keeps the link state in the driver, not in the proc node).
static WIFI_CMD_ERRNO: core::sync::atomic::AtomicI32 =
    core::sync::atomic::AtomicI32::new(0);

/// Parse a `aa:bb:cc:dd:ee:ff` BSSID: exactly six two-digit hex octets.
fn parse_bssid(text: &str) -> Option<[u8; 6]> {
    let mut bssid = [0u8; 6];
    let mut octets = text.split(':');
    for byte in bssid.iter_mut() {
        let octet = octets.next()?;
        if octet.len() != 2 || !octet.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        *byte = u8::from_str_radix(octet, 16).ok()?;
    }
    if octets.next().is_some() {
        return None;
    }
    Some(bssid)
}

/// A kernel [`Errno`](crate::errno::Errno) as the fs layer's error word: the
/// negative errno a syscall returns, two's complement in `u64` (`EACCES` is
/// `(-13i64) as u64`).
fn fs_error(errno: crate::errno::Errno) -> u64 {
    (-(errno.0 as i64)) as u64
}

/// Symbolic name of an errno this node can report (the grammar's `EINVAL`
/// plus the driver's). The number is printed alongside, so an unnamed one
/// stays unambiguous.
fn errno_name(errno: i32) -> &'static str {
    match errno {
        e if e == crate::errno::EINVAL.0 => "EINVAL",
        e if e == crate::errno::ENODEV.0 => "ENODEV",
        e if e == crate::errno::ENOENT.0 => "ENOENT",
        e if e == crate::errno::EALREADY.0 => "EALREADY",
        e if e == crate::errno::ETIMEDOUT.0 => "ETIMEDOUT",
        e if e == crate::errno::EACCES.0 => "EACCES",
        e if e == crate::errno::EOPNOTSUPP.0 => "EOPNOTSUPP",
        e if e == crate::errno::ENOTCONN.0 => "ENOTCONN",
        _ => "error",
    }
}

impl WifiScanNode {
    /// Parse and run one command from a write buffer. `Errno` carries both
    /// the grammar's `EINVAL` and the driver's answer, so every failure lands
    /// in the same place (the status line and the write's return value).
    fn command(offset: usize, buf: &[u8]) -> Result<(), crate::errno::Errno> {
        // A command is the whole buffer at offset 0: there is no file body to
        // extend, so a continued write is malformed, not a partial command.
        if offset != 0 {
            return Err(crate::errno::EINVAL);
        }
        let text = core::str::from_utf8(buf).map_err(|_| crate::errno::EINVAL)?;
        let mut words = text.split_whitespace();
        match words.next() {
            Some("scan") if words.next().is_none() => crate::drivers::wifi::scan().map(|_| ()),
            Some("disconnect") if words.next().is_none() => crate::drivers::wifi::disconnect(),
            Some("connect") => {
                let bssid = words.next().ok_or(crate::errno::EINVAL)?;
                // A trailing word is not part of the grammar.
                if words.next().is_some() {
                    return Err(crate::errno::EINVAL);
                }
                let bssid = parse_bssid(bssid).ok_or(crate::errno::EINVAL)?;
                crate::drivers::wifi::associate(bssid).map(|_| ())
            }
            _ => Err(crate::errno::EINVAL),
        }
    }

    fn rendered() -> String {
        use core::fmt::Write as _;
        let mut out = String::new();
        match crate::drivers::wifi::connected_bss() {
            Some(bss) => {
                let b = bss.bssid;
                let _ = writeln!(
                    out,
                    "wlan0 connected {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
                    b[0], b[1], b[2], b[3], b[4], b[5]
                );
            }
            None => out.push_str("wlan0 disconnected\n"),
        }
        let errno = WIFI_CMD_ERRNO.load(core::sync::atomic::Ordering::Acquire);
        if errno != 0 {
            let _ = writeln!(out, "last command failed: {} ({})", errno_name(errno), errno);
        }
        // The writer copies the table out under the scan lock and formats
        // after releasing it, so this allocation never runs under a spinlock
        // (AGENTS.md §1).
        let _ = crate::drivers::wifi::write_scan_results(&mut out);
        out
    }
}

impl FileNode for WifiScanNode {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize, u64> {
        if buf.is_empty() {
            return Ok(0);
        }
        if offset == 0 {
            // Read = scan: this node is the scan trigger (the `scan` write
            // command does the same exchange). The error is deliberately
            // dropped -- see the type comment; the radio exchange itself
            // runs with no lock held.
            let _ = crate::drivers::wifi::scan();
        }
        let text = Self::rendered();
        if offset >= text.len() {
            return Ok(0);
        }
        let n = core::cmp::min(text.len() - offset, buf.len());
        buf[..n].copy_from_slice(&text.as_bytes()[offset..offset + n]);
        Ok(n)
    }

    fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize, u64> {
        match Self::command(offset, buf) {
            Ok(()) => {
                // A later successful command clears the previous failure.
                WIFI_CMD_ERRNO.store(0, core::sync::atomic::Ordering::Release);
                Ok(buf.len())
            }
            Err(errno) => {
                WIFI_CMD_ERRNO.store(errno.0, core::sync::atomic::Ordering::Release);
                Err(fs_error(errno))
            }
        }
    }

    fn lookup(&self, _name: &str) -> Result<Arc<dyn FileNode>, u64> {
        Err(crate::errno::sys::ENOTDIR)
    }

    fn create(
        &self,
        _name: &str,
        _is_dir: bool,
        _mode: u32,
        _uid: u32,
        _gid: u32,
    ) -> Result<Arc<dyn FileNode>, u64> {
        Err(crate::errno::sys::EACCES)
    }

    fn truncate(&self, _size: usize) -> Result<(), u64> {
        // Truncation is meaningless for a command node, and procfs ignores
        // O_TRUNC: the shell's `echo ... >` open carries it, so accepting it
        // is what lets the write through instead of failing the open EIO.
        Ok(())
    }

    fn stat(&self) -> crate::syscalls::Stat {
        let mut st = crate::syscalls::Stat::default();
        st.st_mode = 0o100644; // S_IFREG | 0644: readable text, owner-writable command surface
        st.st_nlink = 1;
        st.st_blksize = 4096;
        st
    }

    fn is_dir(&self) -> bool {
        false
    }

    fn size(&self) -> usize {
        // Deliberately 0: size() is consulted by stat and lseek(SEEK_END),
        // and computing the real length would run a scan from paths that
        // must stay side-effect free. read_at reports EOF itself.
        0
    }

    fn list_dir(&self) -> Result<Vec<(String, bool)>, u64> {
        Err(crate::errno::sys::ENOTDIR)
    }
}

pub fn create(path: &str, is_dir: bool, mode: u32) -> Option<VNode> {
    let (cwd, root) = match crate::tasks::current_thread() {
        Some(t) => {
            let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
            (p.cwd.clone(), p.root.clone())
        }
        None => (alloc::string::String::from("/"), alloc::string::String::from("/")),
    };
    // Absolute paths resolve against the process root.
    let path = if path.starts_with('/') {
        let mut p = root;
        if !p.ends_with('/') {
            p.push('/');
        }
        p.push_str(&path[1..]);
        p
    } else {
        path.to_string()
    };
    let canonical = canonicalize_path(&cwd, &path);
    let clean = canonical.trim_start_matches('/');

    let creds = perm::current_creds();
    // The umask masks off permission bits at creation; the file-type bits are
    // never masked. Read it once — it is per-process and does not change mid-call.
    let umask = crate::tasks::current_process()
        .map(|p| p.lock().umask)
        .unwrap_or(0o022);

    // Create `leaf` under directory `current`, giving it the caller's
    // ownership (`perm::new_file_owner`) and the umasked mode. The mode
    // argument carries the permission bits only; the file-type bits are OR'd
    // in by the filesystem's create.
    let create_leaf = |current: &Arc<dyn FileNode>, leaf: &str| -> Option<Arc<dyn FileNode>> {
        let creds = creds.as_ref()?;
        let parent_perms = perm::perms_of(&**current);
        let (uid, gid) = perm::new_file_owner(&parent_perms, creds);
        let final_mode = perm::apply_umask(mode, umask);
        current.create(leaf, is_dir, final_mode, uid, gid).ok()
    };

    // Phase 1: consult the mount table for real filesystems.
    if let Some((mnt, rel)) = crate::fs::mount::resolve_mount_current(&canonical) {
        if !rel.is_empty() {
            let parts: Vec<&str> = rel.split('/').filter(|s| !s.is_empty()).collect();
            if !parts.is_empty() {
                let leaf = parts[parts.len() - 1];
                let parent_rel = &parts[..parts.len() - 1];
                // Resolve parent under the mount root; only Fs mounts support creation.
                let parent = match &mnt.root {
                    crate::fs::mount::MountRoot::Fs(node) => {
                        let mut current: Arc<dyn FileNode> = node.clone();
                        for p in parent_rel {
                            match current.lookup(p) {
                                Ok(n) => current = n,
                                Err(_) => return None,
                            }
                        }
                        Some(current)
                    }
                    // Bind mounts: create inside the bound subtree root.
                    // (Phase 1 previously returned None here, so creating
                    // under any bind mount — e.g. bwrap's /newroot/proc
                    // after pivot — failed ENOENT.)
                    crate::fs::mount::MountRoot::VNode(crate::fs::vfs::VNode::FsNode { node, .. }) => {
                        let mut current: Arc<dyn FileNode> = node.clone();
                        let mut ok = true;
                        for p in parent_rel {
                            match current.lookup(p) {
                                Ok(n) => current = n,
                                Err(_) => {
                                    ok = false;
                                    break;
                                }
                            }
                        }
                        if ok {
                            Some(current)
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                if let Some(current) = parent {
                    let node = create_leaf(&current, leaf)?;
                    let vnode = VNode::FsNode { node, cursor: 0 };
                    return Some(vnode);
                }
            }
        }
    }

    if clean == "tmp" || clean.starts_with("tmp/") {
        let rel = clean.trim_start_matches("tmp").trim_start_matches('/');
        // Walk to the parent within tmpfs, then create the leaf.
        let parts: Vec<&str> = rel.split('/').filter(|c| !c.is_empty()).collect();
        if parts.is_empty() { return None; }
        let parent_rel: Vec<&str> = parts[..parts.len()-1].to_vec();
        let parent = tmpfs::resolve(&parent_rel.join("/"), true, false)?;
        let leaf = parts[parts.len()-1];
        let node = create_leaf(&parent, leaf)?;
        return Some(VNode::FsNode { node, cursor: 0 });
    }

    if clean == "run" || clean.starts_with("run/") {
        let rel = clean.trim_start_matches("run").trim_start_matches('/');
        let parts: Vec<&str> = rel.split('/').filter(|c| !c.is_empty()).collect();
        if parts.is_empty() { return None; }
        let parent_rel: Vec<&str> = parts[..parts.len()-1].to_vec();
        let parent = tmpfs::resolve(&parent_rel.join("/"), true, false)?;
        let leaf = parts[parts.len()-1];
        let node = create_leaf(&parent, leaf)?;
        return Some(VNode::FsNode { node, cursor: 0 });
    }

    let root_guard = ROOT_NODE.lock();
    if let Some(root) = root_guard.as_ref() {
        let mut components: alloc::vec::Vec<&str> = clean.split('/').filter(|c| !c.is_empty()).collect();
        if components.is_empty() { return None; }

        let new_file_name = components.pop().unwrap();

        let mut current = root.clone();
        drop(root_guard);
        for component in components {
            if let Ok(next) = current.lookup(component) {
                current = next;
            } else {
                return None;
            }
        }

        if let Some(new_node) = create_leaf(&current, new_file_name) {
            return Some(VNode::FsNode { node: new_node, cursor: 0 });
        }
    }
    None
}
