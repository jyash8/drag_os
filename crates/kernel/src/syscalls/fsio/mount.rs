use super::*;
use crate::fs::mount_api as ma;

/// `swapon(path, flags)`: enable a preallocated ext4 swap file.
pub(crate) fn sys_swapon(path_ptr: u64, flags: u64) -> u64 {
    if flags != 0 {
        return crate::syscalls::EINVAL;
    }
    let euid = match crate::tasks::current_thread() {
        Some(t) => {
            let proc_tmp = t.lock().process.clone();
            proc_tmp.lock().euid
        }
        None => return crate::syscalls::EPERM,
    };
    if euid != 0 {
        return crate::syscalls::EPERM;
    }
    let path = match crate::memory::space::read_user_cstring(path_ptr) {
        Some(p) => p,
        None => return crate::syscalls::EFAULT,
    };
    let vnode = match crate::fs::lookup_checked(&path) {
        Ok(v) => v,
        Err(crate::fs::LookupError::NotFound) => return crate::syscalls::ENOENT,
        Err(_) => return crate::syscalls::EACCES,
    };
    let node = match vnode {
        crate::fs::vfs::VNode::FsNode { node, .. } => node,
        _ => return crate::syscalls::EINVAL,
    };
    let Some(ext4) = node.as_any().downcast_ref::<crate::fs::ext4::Ext4Node>() else {
        return crate::syscalls::EINVAL;
    };
    let (reader, blocks, block_size) = match ext4.swap_geometry() {
        Ok(g) => g,
        Err(e) => return e,
    };
    let canonical = crate::fs::canonicalize_user(&path);
    crate::memory::swap::enable(crate::memory::swap::SwapGeometry {
        reader,
        blocks,
        block_size,
        path: canonical,
    })
}

/// `swapoff(path)` (NULL path accepted: swapoff all).
pub(crate) fn sys_swapoff(path_ptr: u64) -> u64 {
    let euid = match crate::tasks::current_thread() {
        Some(t) => {
            let proc_tmp = t.lock().process.clone();
            proc_tmp.lock().euid
        }
        None => return crate::syscalls::EPERM,
    };
    if euid != 0 {
        return crate::syscalls::EPERM;
    }
    if path_ptr != 0 {
        let path = match crate::memory::space::read_user_cstring(path_ptr) {
            Some(p) => p,
            None => return crate::syscalls::EFAULT,
        };
        if crate::fs::lookup_checked(&path).is_err() {
            return crate::syscalls::ENOENT;
        }
    }
    crate::memory::swap::disable()
}

pub(crate) fn sys_mount(source: u64, target: u64, fstype: u64, flags: u64, _data: u64) -> u64 {
    let mut src = if source == 0 {
        alloc::string::String::new()
    } else {
        match read_user_cstring(source) {
            Some(s) => s,
            None => return crate::syscalls::EFAULT,
        }
    };
    // Linux treats mount source "none" as equivalent to NULL for bind mounts.
    if src == "none" {
        src.clear();
    }
    let tgt_raw = match read_user_cstring(target) {
        Some(s) => s,
        None => return crate::syscalls::EFAULT,
    };
    // Store the canonical absolute mountpoint: bwrap mounts tmpfs at a
    // relative "newroot", and a verbatim relative mountpoint never
    // matches later absolute lookups under it (falls through to the
    // host rootfs — e.g. mkdir("proc") inside the tmpfs found /proc).
    let tgt = {
        let cwd = crate::tasks::current_thread()
            .map(|t| crate::tasks::thread_process(&t).lock().cwd.clone())
            .unwrap_or_else(|| alloc::string::String::from("/"));
        crate::fs::canonicalize_path(&cwd, &tgt_raw)
    };
    // NULL fstype is legal for remount/propagation/bind changes (bwrap
    // calls mount(NULL, "/", NULL, MS_REC|MS_SLAVE)) — treat as empty.
    let ft = if fstype == 0 {
        alloc::string::String::new()
    } else {
        match read_user_cstring(fstype) {
            Some(s) => s,
            None => return crate::syscalls::EFAULT,
        }
    };

    // Magic-link mount target (/proc/self/fd/N): mount through the fd's
    // directory (bwrap mounts procfs and bind-mounts sysfs this way).
    // Resolve via the fd with post-pivot rebasing, for ALL mount kinds
    // (bind included — the rewrite used to sit after the bind branch,
    // so bind targets stayed literal magic strings).
    let tgt = if let Some(rest) = tgt.strip_prefix("/proc/self/fd/") {
        match rest.parse::<i32>() {
            Ok(n) => match resolve_dirfd_path(n, ".") {
                Some(rebased) => rebased,
                None => tgt,
            },
            Err(_) => tgt,
        }
    } else {
        tgt
    };

    // ── Remount ───────────────────────────────────────────────────────────
    // Linux checks MS_REMOUNT first (`fs/namespace.c:path_mount`:
    // `if (flags & MS_REMOUNT) do_remount(); else if (flags & MS_BIND)
    // do_loopback();`), so it must precede both the bind branch and the
    // propagation no-op below: `mount -o remount,bind,...` is a remount,
    // never a new bind mount.
    if flags & crate::fs::mount::MS_REMOUNT != 0 {
        return match crate::fs::mount::remount(&tgt, &src, &ft, flags) {
            Ok(()) => 0,
            Err(e) => e,
        };
    }

    // ── No-op / accepted-but-ignored flags ────────────────────────────────
    // DragOS has no mount propagation model yet (TODO item), so
    // propagation-only changes (make-{r,}private/-slave/-shared/
    // -unbindable, no MS_BIND, no fstype) are accepted no-ops when the
    // target exists. bwrap calls these on "/" (make root slave) and on
    // the old root before detaching it (make old root rprivate).
    // (source string is ignored for propagation-only changes — bwrap
    // passes the oldroot path there)
    if ft.is_empty()
        && flags & crate::fs::mount::MS_BIND == 0
        && flags
            & (crate::fs::mount::MS_SLAVE
                | crate::fs::mount::MS_SHARED
                | crate::fs::mount::MS_PRIVATE
                | crate::fs::mount::MS_UNBINDABLE)
            != 0
    {
        if crate::fs::lookup(&tgt).is_none() {
            return crate::syscalls::ENOENT;
        }
        return match crate::fs::mount::set_propagation(&tgt, flags) {
            Ok(()) => 0,
            Err(e) => e,
        };
    }

    // ── Bind mount ────────────────────────────────────────────────────────
    if flags & crate::fs::mount::MS_BIND != 0 {
        // Resolve the source path to a vnode.
        let src_vnode = if src.is_empty() {
            return crate::syscalls::EINVAL;
        } else {
            match crate::fs::lookup(&src) {
                Some(v) => v,
                None => return crate::syscalls::ENOENT,
            }
        };

        // The mount target must exist.
        if crate::fs::lookup(&tgt).is_none() {
            return crate::syscalls::ENOENT;
        }

        let mut mount_flags = flags;
        if flags & crate::fs::mount::MS_RDONLY != 0 {
            mount_flags |= crate::fs::mount::MS_RDONLY;
        }

        let mnt = crate::fs::mount::Mount {
            mountpoint: tgt.clone(),
            root: crate::fs::mount::MountRoot::VNode(src_vnode),
            fstype: "bind",
            source: Some(src),
            flags: mount_flags,
            open_count: core::sync::atomic::AtomicUsize::new(0),
            layer: 0,
            id: 0,
        };

        return match crate::fs::mount::mount_add(mnt) {
            Ok(()) => 0,
            Err(e) => e,
        };
    }

    // ── The mount point must exist (for new mounts) ───────────────────────
    if crate::fs::lookup(&tgt).is_none() {
        return crate::syscalls::ENOENT;
    }

    // An ext4/ext2 source names a block device or a loopback file; every
    // other filesystem is mounted without one. (Shared with the new mount
    // API's FSCONFIG_CMD_CREATE, so the two paths cannot drift.)
    let mount_source = match crate::fs::mount::mount_source_for(&src, &ft) {
        Ok(s) => s,
        Err(e) => return e,
    };

    // The caller's fstype string is not necessarily the on-disk type the
    // mount table should record: "vfat" used to be stored as "unknown".
    // For a disk-backed mount under a name the table below does not carry,
    // classify the source superblock. This runs before the mount consumes
    // the source, with no locks held, so the block device's leaf lock
    // (AGENTS §1) is safe to take for the probe read.
    let probed_fstype: Option<&'static str> =
        if matches!(ft.as_str(), "ext4" | "ext2" | "proc" | "sysfs" | "devtmpfs" | "tmpfs" | "fuse") {
            None
        } else {
            crate::fs::mount::detect_fstype(&mount_source)
        };

    let root = match crate::fs::mount::mount_fs(&ft, mount_source, flags) {
        Ok(r) => r,
        Err(e) => return e,
    };

    let fstype_static: &'static str = match ft.as_str() {
        "ext4" => "ext4",
        "ext2" => "ext2",
        "proc" => "proc",
        "sysfs" => "sysfs",
        "devtmpfs" => "devtmpfs",
        "tmpfs" => "tmpfs",
        "fuse" => "fuse",
        // Not a name the table carries: trust the medium's superblock when
        // it said something, else the driver that just mounted, else
        // unknown. (A pseudo filesystem has no disk source to classify;
        // the driver's own registered name is the honest answer.)
        _ => probed_fstype
            .or_else(|| crate::fs::mount::filesystem_by_name(&ft))
            .unwrap_or("unknown"),
    };

    // procfs is served by the kernel's synthetic resolver, not by the empty
    // `TmpFsNode` that `ProcFs::mount` hands back. `mount_root_for` keeps
    // `MountRoot::Proc` for it so this mount does not shadow the synthetic
    // arms with an empty directory.
    let mount_root = crate::fs::mount::mount_root_for(fstype_static, root);

    let mnt = crate::fs::mount::Mount {
        mountpoint: tgt.clone(),
        root: mount_root,
        fstype: fstype_static,
        source: if src.is_empty() { None } else { Some(src) },
        flags,
        open_count: core::sync::atomic::AtomicUsize::new(0),
        layer: 0,
        id: 0,
    };

    match crate::fs::mount::mount_add(mnt) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

pub(crate) fn sys_umount2(target: u64, flags: u64) -> u64 {
    let tgt_raw = match read_user_cstring(target) {
        Some(s) => s,
        None => return crate::syscalls::EFAULT,
    };
    // Canonicalize like sys_mount (bwrap passes "." for the stacked
    // old root after pivot_root(".", ".")).
    let tgt = {
        let cwd = crate::tasks::current_thread()
            .map(|t| crate::tasks::thread_process(&t).lock().cwd.clone())
            .unwrap_or_else(|| alloc::string::String::from("/"));
        crate::fs::canonicalize_path(&cwd, &tgt_raw)
    };
    match crate::fs::mount::mount_remove(&tgt, flags) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

/// `pivot_root(new_root, put_old)` — atomically move the process filesystem root.
///
/// `new_root` becomes `/`; `put_old` is where the old root remains accessible.
/// Both must be directories. Used by bwrap's sandbox setup.
pub(crate) fn sys_pivot_root(new_root: u64, put_old: u64) -> u64 {
    let new_root = match read_user_cstring(new_root) {
        Some(s) => s,
        None => return crate::syscalls::EFAULT,
    };
    let put_old = match read_user_cstring(put_old) {
        Some(s) => s,
        None => return crate::syscalls::EFAULT,
    };

    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return crate::syscalls::ESRCH,
    };

    // CAP_SYS_ADMIN required.
    {
        let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
        if p.cap_effective & crate::fs::perm::CAP_SYS_ADMIN == 0 {
            return EPERM;
        }
    }

    // new_root must exist and be a directory.
    if crate::fs::lookup(&new_root).is_none() {
        return crate::syscalls::ENOENT;
    }
    // put_old must exist.
    if crate::fs::lookup(&put_old).is_none() {
        return crate::syscalls::ENOENT;
    }

    let cwd = {
        let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
        p.cwd.clone()
    };

    // Canonicalize against cwd (for relative paths) and current root.
    let new_root_canonical = crate::fs::canonicalize_path(&cwd, &new_root);
    // `put_old` is canonicalized the same way, so the `pivot_root(".", ".")`
    // idiom (both args equal the cwd) is recognized by `pivot_mounts` as the
    // old-root stacking case. Passing it raw would leave it as "." and the
    // stacking detection (`po == new_root`) would never fire.
    let put_old_canonical = crate::fs::canonicalize_path(&cwd, &put_old);

    // Stack the old root layer so umount2("/", MNT_DETACH) can remove it.
    crate::fs::mount::pivot_mounts(&new_root_canonical, &put_old_canonical);

    {
        let proc_tmp = thread.lock().process.clone(); let mut p = proc_tmp.lock();
        // cwd under the new root rebases onto it ("/tmp/newroot/x" -> "/x");
        // cwd elsewhere (old root) stays — Linux moves such refs to the
        // put_old location, but callers chdir("/") right after pivot.
        if fs_core::path::covers(&new_root_canonical, &p.cwd) {
            let suffix = if p.cwd == new_root_canonical {
                ""
            } else {
                &p.cwd[new_root_canonical.len()..]
            };
            let mut s = alloc::string::String::from("/");
            s.push_str(suffix.trim_start_matches('/'));
            p.cwd = s;
        }
        // Post-pivot the namespace root IS "/": mountpoints were rewritten
        // by pivot_mounts. Keeping the old-namespace absolute path here
        // makes lookup() double-prefix absolute paths ("/tmp/newroot" +
        // "/proc" -> "/tmp/newroot/proc" against a "/" mount), which
        // broke every absolute resolution after pivot (bwrap's mkdir
        // of "proc" in its new root died EACCES via ENOENT flattening).
        p.root = alloc::string::String::from("/");
    }

    0
}

/// `mount_attr` userspace ABI (Linux `<linux/mount_attr.h>`).
///
/// Size-checked against `sizeof(struct mount_attr)` on entry; callers passing
/// a smaller buffer get `EINVAL`. The `MOUNT_ATTR_*` constants live in
/// `fs/mount_api.rs` (single ABI definition, shared with fsmount).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct MountAttr {
    pub attr_set: u64,
    pub attr_clr: u64,
    pub propagation: u64,
    pub userns_fd: u64,
}

/// `mount_setattr(dfd, path, flags, uattr, size)` — syscall #442.
///
/// Atomically changes mount attributes on the mountpoint covering `path`.
/// Supports `AT_EMPTY_PATH` (operate on the fd itself) and relative path
/// resolution against `dfd`.
pub(crate) fn sys_mount_setattr(
    dfd: i32,
    path_ptr: u64,
    flags: u32,
    uattr: u64,
    size: usize,
) -> u64 {
    const AT_FDCWD: i32 = -100;
    const AT_EMPTY_PATH: u32 = 0x1000;

    // Size check: buffer must be at least sizeof(struct mount_attr).
    if size < core::mem::size_of::<MountAttr>() {
        return EINVAL;
    }

    // Validate flags. AT_SYMLINK_NOFOLLOW (0x100) / AT_NO_AUTOMOUNT
    // (0x800) accepted-but-ignored; AT_RECURSIVE (0x8000) accepted —
    // applied to the top mount only in v1 (recursive propagation of
    // attributes needs the propagation model, TODO item).
    const AT_SYMLINK_NOFOLLOW: u32 = 0x100;
    const AT_NO_AUTOMOUNT: u32 = 0x800;
    const AT_RECURSIVE: u32 = 0x8000;
    const VALID_FLAGS: u32 = AT_EMPTY_PATH | AT_SYMLINK_NOFOLLOW | AT_NO_AUTOMOUNT | AT_RECURSIVE;
    if flags & !VALID_FLAGS != 0 {
        return EINVAL;
    }

    // Read MountAttr from userspace.
    if !validate_user_read_range(uattr, core::mem::size_of::<MountAttr>()) {
        return EFAULT;
    }
    // SAFETY: the range was checked PRESENT+USER above and MountAttr is a
    // repr(C) plain-old-data struct, so reading it is a plain copy.
    let attr = unsafe { core::ptr::read(uattr as *const MountAttr) };
    // propagation and userns_fd are copied for ABI compatibility but not
    // acted on yet (DragOS has no mount propagation or idmapped mounts).
    // Propagation request: at most one of the four types, no other bits
    // (Linux build_mount_kattr / MOUNT_SETATTR_PROPAGATION_FLAGS). MS_REC is
    // NOT part of this field -- recursion is AT_RECURSIVE in `flags`.
    const PROP_MASK: u64 = crate::fs::mount::MS_SHARED
        | crate::fs::mount::MS_PRIVATE
        | crate::fs::mount::MS_SLAVE
        | crate::fs::mount::MS_UNBINDABLE;
    if attr.propagation & !PROP_MASK != 0
        || (attr.propagation & PROP_MASK).count_ones() > 1
    {
        return EINVAL;
    }
    let _ = attr.userns_fd;

    // Full attribute mask: unknown bits, idmapped mounts, clearing the atime
    // class and setting all three atime bits at once are EINVAL (Linux).
    if let Err(e) = ma::validate_mount_attr(attr.attr_set, attr.attr_clr) {
        return e;
    }

    // Resolve the path.
    let canonical = if flags & AT_EMPTY_PATH != 0 {
        // AT_EMPTY_PATH: operate on the fd itself.
        if dfd == AT_FDCWD {
            // No fd — operate on root.
            alloc::string::String::from("/")
        } else {
            // Clone the vnode + remembered path out of the fd table; the
            // process and OpenFile guards are dropped before any mount or
            // leaf lock is taken (AGENTS.md §1).
            let (vnode, base) = match ma::fd_vnode_and_path(dfd) {
                Ok(v) => v,
                Err(e) => return e,
            };
            if let VNode::MountFd(mfd) = &vnode {
                if base.is_empty() {
                    // Detached mount fd: there is no path to apply attributes
                    // to yet. Accumulate them on the MountFd; move_mount merges
                    // them into the mount's flags at attach time.
                    let mut g = mfd.lock();
                    g.attr_set |= attr.attr_set;
                    g.attr_clr |= attr.attr_clr;
                    return 0;
                }
            }
            if base.is_empty() || !base.starts_with('/') {
                return EBADF;
            }
            // Rebase through dirfd resolution: the stored string may be
            // pre-pivot stale ("/newroot/...") while the inode lives at
            // "/" post-pivot. resolve_dirfd_path handles the rebase.
            match resolve_dirfd_path(dfd, ".") {
                Some(rebased) => rebased,
                None => base,
            }
        }
    } else {
        let path = match read_user_cstring(path_ptr) {
            Some(p) => p,
            None => return EFAULT,
        };
        let full_path = match resolve_dirfd_path(dfd, &path) {
            Some(p) => p,
            None => return EBADF,
        };
        full_path
    };

    // Convert MOUNT_ATTR_* to MS_* (shared with fsmount/move_mount).
    let set_flags: u64 = ma::ms_from_attr(attr.attr_set);
    let clr_flags: u64 = ma::ms_from_attr(attr.attr_clr);

    // Propagation first: set_propagation validates the whole request
    // (mountpoint, flags) before changing anything, so a failure leaves the
    // attribute change undone too. AT_RECURSIVE is this path's MS_REC.
    if attr.propagation != 0 {
        let mut prop = attr.propagation;
        if flags & AT_RECURSIVE != 0 {
            prop |= crate::fs::mount::MS_REC;
        }
        if let Err(e) = crate::fs::mount::set_propagation(&canonical, prop) {
            return e;
        }
    }

    match crate::fs::mount::set_mount_flags(&canonical, set_flags, clr_flags) {
        Ok(()) => {
            // Mount attributes changed path-visible behavior; invalidate the
            // dentry cache so subsequent lookups re-resolve through the
            // updated mount (consistent with unshare/setns). Stale entries
            // could otherwise serve a readonly mount as writable, or vice
            // versa.
            crate::fs::dentry_clear();
            0
        }
        Err(e) => e,
    }
}

/// `mknodat(dirfd, pathname, mode, dev)` — create a device node or file.
///
/// Currently supports creating regular files and device nodes under tmpfs.
pub(crate) fn sys_mknodat(_dirfd: i32, pathname: u64, mode: u32, _dev: u64) -> u64 {
    let pathname = match read_user_cstring(pathname) {
        Some(s) => s,
        None => return crate::syscalls::EFAULT,
    };

    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return crate::syscalls::ESRCH,
    };

    // Resolve against cwd; absolute paths use root.
    let path = if pathname.starts_with('/') {
        let mut p = crate::tasks::thread_process(&thread).lock().root.clone();
        if !p.ends_with('/') {
            p.push('/');
        }
        p.push_str(&pathname[1..]);
        p
    } else {
        crate::tasks::thread_process(&thread).lock().cwd.clone() + "/" + &pathname
    };
    drop(thread);

    let canonical = crate::fs::canonicalize_path("/", &path);
    let clean = canonical.trim_start_matches('/');

    let creds = match crate::fs::perm::current_creds() {
        Some(c) => c,
        None => return crate::syscalls::EPERM,
    };

    let last_slash = clean.rfind('/');
    let (parent_path, name) = if let Some(idx) = last_slash {
        let parent = if idx == 0 { "/" } else { &clean[..idx] };
        (parent, &clean[idx + 1..])
    } else {
        ("/", clean)
    };

    if name.is_empty() {
        return crate::syscalls::EINVAL;
    }

    // Resolve parent directory.
    let parent_vnode = match crate::fs::lookup(parent_path) {
        Some(v) => v,
        None => return crate::syscalls::ENOENT,
    };
    if !vnode_is_dir(&parent_vnode) {
        return crate::syscalls::ENOTDIR;
    }

    // Check parent has write+execute.
    let parent_perms = match &parent_vnode {
        crate::fs::vfs::VNode::FsNode { node, .. } => crate::fs::perm::perms_of(node.as_ref()),
        _ => return crate::syscalls::ENOTDIR,
    };
    if !crate::fs::perm::check(&parent_perms, &creds, crate::fs::perm::Access::Write).is_allow()
        || !crate::fs::perm::check(&parent_perms, &creds, crate::fs::perm::Access::Execute).is_allow()
    {
        return crate::syscalls::EACCES;
    }

    // ── FIFO (mknod S_IFIFO / mkfifo(2)) ────────────────────────────────
    // Parent w+x was checked above. Owner and umask rules mirror
    // fs::create (fs/mod.rs) so a FIFO gets exactly what a regular file
    // created at the same path would.
    let file_type = mode & 0o170000;
    if file_type == 0o010000 {
        let (uid, gid) = crate::fs::perm::new_file_owner(&parent_perms, &creds);
        let umask = crate::tasks::current_process()
            .map(|p| p.lock().umask)
            .unwrap_or(0o022);
        let final_mode = crate::fs::perm::apply_umask(mode, umask);
        let parent_node = match &parent_vnode {
            crate::fs::vfs::VNode::FsNode { node, .. } => node,
            _ => return crate::syscalls::ENOTDIR,
        };
        // EEXIST pre-check; the create_fifo impls also guard (belt+braces).
        if parent_node.lookup(name).is_ok() {
            return crate::syscalls::EEXIST;
        }
        if let Err(e) = parent_node.create_fifo(name, final_mode, uid, gid) {
            return e;
        }
        // Exactly one IN_CREATE for a FIFO, emitted here and nowhere else:
        // the sys_mknod wrapper deliberately does not notify (double-report
        // history), and libc mkfifo(3) is mknodat(2) on x86-64 -- there is no
        // separate mkfifo syscall to duplicate it.
        if crate::fs::inotify::has_watches() {
            crate::fs::inotify::notify_parent_of(&canonical, crate::fs::inotify::IN_CREATE, 0);
        }
        return 0;
    }

    // Only regular files supported beyond FIFOs (chr/blk/dir/sock: ENOTSUP).
    let is_reg = file_type == 0o100000 || file_type == 0;
    if !is_reg {
        return crate::syscalls::ENOTSUP;
    }

    // Regular file creation under tmpfs.
    let created = crate::fs::create(&path, false, mode);
    // inotify: notify IN_CREATE on the parent directory after a
    // successful creation (mirrors the sys_mknod wrapper pattern in
    // fsio.rs; `has_watches` is the zero-overhead fast-path guard).
    if created.is_some() && crate::fs::inotify::has_watches() {
        crate::fs::inotify::notify_parent_of(&canonical, crate::fs::inotify::IN_CREATE, 0);
    }
    // Report the real failure. This used to return 0 unconditionally, so a
    // failed mknod looked like success and open() then chased a path that
    // does not exist.
    if created.is_some() {
        0
    } else {
        crate::syscalls::ENOENT
    }
}

/// `symlinkat(oldpath, newdirfd, newpath)` — create a symbolic link.
///
/// Currently ENOTSUP: symlink creation via symlinkat not yet implemented.
pub(crate) fn sys_symlinkat(oldpath: u64, newdirfd: i32, newpath: u64) -> u64 {
    let target = match read_user_cstring(oldpath) {
        Some(p) => p,
        None => return EFAULT,
    };
    let link_rel = match read_user_cstring(newpath) {
        Some(p) => p,
        None => return EFAULT,
    };
    if target.is_empty() || link_rel.is_empty() {
        return ENOENT;
    }
    let link_full = match resolve_dirfd_path(newdirfd, &link_rel) {
        Some(p) => p,
        None => return EBADF,
    };
    do_symlink(&target, &link_full)

}

// ────────────────────────────────────────────────────────────────────────────
// New mount API (Linux 6.8): 428 open_tree, 429 move_mount, 430 fsopen,
// 431 fsconfig, 432 fsmount, 433 fspick, 457 statmount, 458 listmount.
//
// The kernel objects (FsContext / MountFd), UAPI constants, attribute
// conversion and shared helpers live in `fs/mount_api.rs`. Locks follow
// AGENTS.md §1: the fd table (process.lock) is read and released before any
// mount/leaf lock is taken; the fs_context / mount-fd SpinLocks are leaves.
// ────────────────────────────────────────────────────────────────────────────

/// `fsopen(const char *fs_name, unsigned int flags)`.
pub(crate) fn sys_fsopen(fs_name: u64, flags: u32) -> u64 {
    if flags & !ma::FSOPEN_CLOEXEC != 0 {
        return EINVAL;
    }
    if let Some(e) = ma::require_cap_sys_admin() {
        return e;
    }
    let name = match read_user_cstring(fs_name) {
        Some(n) => n,
        None => return EFAULT,
    };
    // Validate against the registry and keep its &'static str: the context
    // outlives the caller's buffer, so it may never borrow from it.
    let fs_name = match crate::fs::mount::filesystem_by_name(&name) {
        Some(n) => n,
        None => return ENODEV,
    };
    let ctx = Arc::new(SpinLock::new(ma::FsContext {
        fs_name,
        params: Vec::new(),
        source: None,
        root: None,
        reconfigure: None,
    }));
    let fd_flags = if flags & ma::FSOPEN_CLOEXEC != 0 { 0o2000000 } else { 0 };
    match crate::syscalls::epoll::alloc_fd_for_vnode(VNode::FsContext(ctx), fd_flags) {
        Ok((_, fd)) => fd as u64,
        Err(e) => e,
    }
}

/// `fsconfig(int fd, unsigned int cmd, const char *key, const void *value, int aux)`.
pub(crate) fn sys_fsconfig(fd: i32, cmd: u32, key: u64, value: u64, aux: i32) -> u64 {
    // Resolve the fd to its fs_context once, releasing the fd-table guard
    // before touching the context or the filesystem registry.
    let ctx = match ma::fd_vnode_and_path(fd) {
        Ok((VNode::FsContext(c), _)) => c,
        Ok(_) => return EINVAL,
        Err(e) => return e,
    };

    match cmd {
        ma::FSCONFIG_CMD_CREATE | ma::FSCONFIG_CMD_CREATE_EXCL => {
            // Snapshot under the leaf lock, then drop it: mount_fs takes
            // FILESYSTEMS, which is *outer* to the fs_context lock (§1).
            let (fs_name, source, ro, have_state) = {
                let g = ctx.lock();
                (
                    g.fs_name,
                    g.source.clone(),
                    g.params.iter().any(|(k, _)| k.as_str() == "ro"),
                    g.root.is_some() || g.reconfigure.is_some(),
                )
            };
            // CREATE_EXCL == CREATE: no superblock reuse is modelled.
            if have_state {
                return EBUSY;
            }
            let src = source.unwrap_or_default();
            let mount_source = match crate::fs::mount::mount_source_for(&src, fs_name) {
                Ok(s) => s,
                Err(e) => return e,
            };
            let ms_flags = if ro { crate::fs::mount::MS_RDONLY } else { 0 };
            let root = match crate::fs::mount::mount_fs(fs_name, mount_source, ms_flags) {
                Ok(r) => r,
                Err(e) => return e,
            };
            let mut g = ctx.lock();
            // Re-check under the lock: a racing CREATE on this same fd.
            if g.root.is_some() || g.reconfigure.is_some() {
                return EBUSY;
            }
            g.root = Some(root);
            0
        }
        ma::FSCONFIG_CMD_RECONFIGURE => {
            let target = ctx.lock().reconfigure.clone();
            let m = match target {
                Some(m) => m,
                None => return EINVAL, // not picked by fspick / fsmount
            };
            let (mut set, mut clr) = (0u64, 0u64);
            {
                let g = ctx.lock();
                for (k, _) in g.params.iter() {
                    match k.as_str() {
                        "ro" => set |= crate::fs::mount::MS_RDONLY,
                        "rw" => clr |= crate::fs::mount::MS_RDONLY,
                        "sync" => set |= crate::fs::mount::MS_SYNCHRONOUS,
                        "async" => clr |= crate::fs::mount::MS_SYNCHRONOUS,
                        "dirsync" => set |= crate::fs::mount::MS_DIRSYNC,
                        "mand" => set |= crate::fs::mount::MS_MANDLOCK,
                        // Recorded but not applied: the registry's filesystems
                        // take no mount parameters beyond source/ro (legacy
                        // mount(2) discards `data` for the same reason).
                        _ => {}
                    }
                }
            }
            match crate::fs::mount::set_mount_flags(&m.mountpoint, set, clr) {
                Ok(()) => {
                    crate::fs::dentry_clear();
                    0
                }
                Err(e) => e,
            }
        }
        ma::FSCONFIG_SET_FLAG => {
            let key_s = match read_user_cstring(key) {
                Some(k) => k,
                None => return EFAULT,
            };
            ctx.lock().params.push((key_s, ma::FsParam::Flag));
            0
        }
        ma::FSCONFIG_SET_STRING => {
            let key_s = match read_user_cstring(key) {
                Some(k) => k,
                None => return EFAULT,
            };
            let val = match read_user_cstring(value) {
                Some(v) => v,
                None => return EFAULT,
            };
            let mut g = ctx.lock();
            if key_s == "source" {
                g.source = Some(val.clone());
            }
            g.params.push((key_s, ma::FsParam::Str(val)));
            0
        }
        ma::FSCONFIG_SET_BINARY => {
            let key_s = match read_user_cstring(key) {
                Some(k) => k,
                None => return EFAULT,
            };
            if aux < 0 {
                return EINVAL;
            }
            let len = aux as usize;
            if len > 0 && !validate_user_read_range(value, len) {
                return EFAULT;
            }
            let mut bytes = alloc::vec![0u8; len];
            if len > 0 {
                if let Err(e) = crate::memory::uaccess::copy_from_user(&mut bytes, value) {
                    return e;
                }
            }
            ctx.lock().params.push((key_s, ma::FsParam::Binary(bytes)));
            0
        }
        ma::FSCONFIG_SET_PATH | ma::FSCONFIG_SET_PATH_EMPTY => {
            let key_s = match read_user_cstring(key) {
                Some(k) => k,
                None => return EFAULT,
            };
            let val = match read_user_cstring(value) {
                Some(v) => v,
                None => return EFAULT,
            };
            ctx.lock().params.push((key_s, ma::FsParam::Path(val, aux)));
            0
        }
        ma::FSCONFIG_SET_FD => {
            let key_s = match read_user_cstring(key) {
                Some(k) => k,
                None => return EFAULT,
            };
            if aux < 0 {
                return EBADF;
            }
            if let Err(e) = ma::fd_vnode_and_path(aux) {
                return e;
            }
            ctx.lock().params.push((key_s, ma::FsParam::Fd(aux)));
            0
        }
        _ => EINVAL,
    }
}

/// `fsmount(int fsfd, unsigned int flags, unsigned int attr_flags)`.
pub(crate) fn sys_fsmount(fsfd: i32, flags: u32, attr_flags: u32) -> u64 {
    if flags & !ma::FSMOUNT_CLOEXEC != 0 {
        return EINVAL;
    }
    let attr = attr_flags as u64;
    if let Err(e) = ma::validate_mount_attr(attr, 0) {
        return e;
    }
    if let Some(e) = ma::require_cap_sys_admin() {
        return e;
    }
    let ctx = match ma::fd_vnode_and_path(fsfd) {
        Ok((VNode::FsContext(c), _)) => c,
        Ok(_) => return EBADF,
        Err(e) => return e,
    };
    let (root_opt, picked, fs_name, source) = {
        let g = ctx.lock();
        (g.root.clone(), g.reconfigure.clone(), g.fs_name, g.source.clone())
    };
    let (mount_root, fstype, mnt_source) = match (root_opt, picked) {
        (Some(r), _) => (crate::fs::mount::mount_root_for(fs_name, r), fs_name, source),
        (None, Some(m)) => (m.root.clone(), m.fstype, source.or_else(|| m.source.clone())),
        // Neither configured nor picked: the context has nothing to mount.
        (None, None) => return EBUSY,
    };
    let mnt = Arc::new(crate::fs::mount::Mount {
        mountpoint: alloc::string::String::new(),
        root: mount_root,
        fstype,
        source: mnt_source,
        flags: ma::ms_from_attr(attr),
        open_count: core::sync::atomic::AtomicUsize::new(0),
        layer: 0,
        id: crate::fs::mount::alloc_mount_id(),
    });
    {
        // Linux semantics: fsmount consumes the created root and leaves the
        // context pointing at the new mount for a later RECONFIGURE.
        let mut g = ctx.lock();
        g.root = None;
        g.reconfigure = Some(Arc::clone(&mnt));
    }
    let mfd = Arc::new(SpinLock::new(ma::MountFd {
        mount: mnt,
        attr_set: attr,
        attr_clr: 0,
    }));
    let fd_flags = if flags & ma::FSMOUNT_CLOEXEC != 0 { 0o2000000 } else { 0 };
    match crate::syscalls::epoll::alloc_fd_for_vnode(VNode::MountFd(mfd), fd_flags) {
        Ok((_, fd)) => fd as u64,
        Err(e) => e,
    }
}

/// `fspick(int dfd, const char *path, unsigned int flags)`.
pub(crate) fn sys_fspick(dfd: i32, path: u64, flags: u32) -> u64 {
    const VALID: u32 =
        ma::FSPICK_CLOEXEC | ma::FSPICK_SYMLINK_NOFOLLOW | ma::FSPICK_NO_AUTOMOUNT | ma::FSPICK_EMPTY_PATH;
    if flags & !VALID != 0 {
        return EINVAL;
    }
    if let Some(e) = ma::require_cap_sys_admin() {
        return e;
    }
    let path_s = match read_user_cstring(path) {
        Some(p) => p,
        None => return EFAULT,
    };
    let canonical = match ma::resolve_at(dfd, &path_s, flags & ma::FSPICK_EMPTY_PATH != 0) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let m = match crate::fs::mount::resolve_mount_current(&canonical) {
        Some((m, _)) => m,
        None => return ENOENT,
    };
    let ctx = Arc::new(SpinLock::new(ma::FsContext {
        fs_name: m.fstype,
        params: Vec::new(),
        source: m.source.clone(),
        root: None,
        reconfigure: Some(m),
    }));
    let fd_flags = if flags & ma::FSPICK_CLOEXEC != 0 { 0o2000000 } else { 0 };
    match crate::syscalls::epoll::alloc_fd_for_vnode(VNode::FsContext(ctx), fd_flags) {
        Ok((_, fd)) => fd as u64,
        Err(e) => e,
    }
}

/// `open_tree(int dfd, const char *path, unsigned int flags)`.
pub(crate) fn sys_open_tree(dfd: i32, path: u64, flags: u32) -> u64 {
    const VALID: u32 = ma::OPEN_TREE_CLONE
        | ma::OPEN_TREE_CLOEXEC
        | ma::AT_SYMLINK_NOFOLLOW
        | ma::AT_NO_AUTOMOUNT
        | ma::AT_EMPTY_PATH
        | ma::AT_RECURSIVE;
    if flags & !VALID != 0 {
        return EINVAL;
    }
    if flags & ma::AT_RECURSIVE != 0 {
        if flags & ma::OPEN_TREE_CLONE == 0 {
            return EINVAL;
        }
        // Recursive cloning needs a mount tree; the table is flat.
        return EOPNOTSUPP;
    }
    let path_s = match read_user_cstring(path) {
        Some(p) => p,
        None => return EFAULT,
    };
    let canonical = match ma::resolve_at(dfd, &path_s, flags & ma::AT_EMPTY_PATH != 0) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let fd_flags = if flags & ma::OPEN_TREE_CLOEXEC != 0 { 0o2000000 } else { 0 };
    if flags & ma::OPEN_TREE_CLONE == 0 {
        // O_PATH-equivalent: an ordinary fd remembering the path. v1
        // divergence (documented): it is not a real O_PATH fd.
        let vnode = match crate::fs::lookup(&canonical) {
            Some(v) => v,
            None => return ENOENT,
        };
        return match ma::alloc_fd_with_path(vnode, fd_flags, &canonical) {
            Ok(fd) => {
                // An O_PATH-style fd pins the mount it names, like any open
                // file: account it so umount2 sees EBUSY until close.
                crate::fs::mount::record_open(&canonical);
                fd
            }
            Err(e) => e,
        };
    }
    if let Some(e) = ma::require_cap_sys_admin() {
        return e;
    }
    let (m, rel) = match crate::fs::mount::resolve_mount_current(&canonical) {
        Some(x) => x,
        None => return ENOENT,
    };
    let root = if rel.is_empty() {
        // The path IS the mount point: clone the whole mount identity
        // (root representation included -- Proc/Dev must stay themselves).
        m.root.clone()
    } else {
        match m.resolve(&rel, |_| Ok(())) {
            crate::fs::mount::MountResolve::Found(v) => crate::fs::mount::MountRoot::VNode(v),
            _ => return ENOENT,
        }
    };
    let mnt = Arc::new(crate::fs::mount::Mount {
        mountpoint: alloc::string::String::new(),
        root,
        fstype: m.fstype,
        source: m.source.clone(),
        flags: m.flags,
        open_count: core::sync::atomic::AtomicUsize::new(0),
        layer: 0,
        id: crate::fs::mount::alloc_mount_id(),
    });
    let mfd = Arc::new(SpinLock::new(ma::MountFd {
        mount: mnt,
        attr_set: 0,
        attr_clr: 0,
    }));
    match crate::syscalls::epoll::alloc_fd_for_vnode(VNode::MountFd(mfd), fd_flags) {
        Ok((_, fd)) => fd as u64,
        Err(e) => e,
    }
}

/// `move_mount(int from_dfd, const char *from_path, int to_dfd, const char *to_path, unsigned int flags)`.
#[allow(unused_assignments)]
pub(crate) fn sys_move_mount(
    from_dfd: i32,
    from_path: u64,
    to_dfd: i32,
    to_path: u64,
    flags: u32,
) -> u64 {
    if flags & !ma::MOVE_MOUNT__MASK != 0 {
        return EINVAL;
    }
    // No propagation model: SET_GROUP and BENEATH cannot be honoured.
    if flags & (ma::MOVE_MOUNT_SET_GROUP | ma::MOVE_MOUNT_BENEATH) != 0 {
        return EINVAL;
    }
    if let Some(e) = ma::require_cap_sys_admin() {
        return e;
    }
    let from_s = match read_user_cstring(from_path) {
        Some(p) => p,
        None => return EFAULT,
    };
    let to_s = match read_user_cstring(to_path) {
        Some(p) => p,
        None => return EFAULT,
    };

    // ── Source ────────────────────────────────────────────────────────────
    let mut src_mount: Option<Arc<crate::fs::mount::Mount>> = None;
    let mut src_old_mp: Option<alloc::string::String> = None;
    let mut src_fd: Option<i32> = None;
    let mut src_attr = (0u64, 0u64);
    if from_s.is_empty() {
        if flags & ma::MOVE_MOUNT_F_EMPTY_PATH == 0 {
            return ENOENT;
        }
        if from_dfd == ma::AT_FDCWD {
            return EBADF;
        }
        let (vnode, base) = match ma::fd_vnode_and_path(from_dfd) {
            Ok(x) => x,
            Err(e) => return e,
        };
        match vnode {
            VNode::MountFd(mfd) => {
                let g = mfd.lock();
                src_mount = Some(Arc::clone(&g.mount));
                src_attr = (g.attr_set, g.attr_clr);
                drop(g);
                if !base.is_empty() {
                    src_old_mp = Some(base);
                }
                src_fd = Some(from_dfd);
            }
            _ => {
                // Attached source named by fd: same rules as a path source.
                if base.is_empty() || !base.starts_with('/') {
                    return EBADF;
                }
                let (m, rel) = match crate::fs::mount::resolve_mount_current(&base) {
                    Some(x) => x,
                    None => return ENOENT,
                };
                if !rel.is_empty() || m.layer != 0 {
                    return EINVAL;
                }
                src_mount = Some(m);
                src_old_mp = Some(base);
            }
        }
    } else {
        let canonical = match ma::resolve_at(from_dfd, &from_s, false) {
            Ok(p) => p,
            Err(e) => return e,
        };
        let (m, rel) = match crate::fs::mount::resolve_mount_current(&canonical) {
            Some(x) => x,
            None => return ENOENT,
        };
        // The source must be exactly a mount point, and never a stacked
        // layer (detaching one entry of a pivot_root layer would reveal
        // another layer at the same path instead of moving the mount).
        if !rel.is_empty() || m.layer != 0 {
            return EINVAL;
        }
        src_mount = Some(m);
        src_old_mp = Some(canonical);
    }

    // ── Target ────────────────────────────────────────────────────────────
    let target = if to_s.is_empty() {
        if flags & ma::MOVE_MOUNT_T_EMPTY_PATH == 0 {
            return ENOENT;
        }
        if to_dfd == ma::AT_FDCWD {
            return EBADF;
        }
        let (vnode, base) = match ma::fd_vnode_and_path(to_dfd) {
            Ok(x) => x,
            Err(e) => return e,
        };
        // A mount fd is not a directory to attach onto.
        if matches!(vnode, VNode::MountFd(_)) {
            return EINVAL;
        }
        if base.is_empty() || !base.starts_with('/') {
            return EBADF;
        }
        base
    } else {
        match ma::resolve_at(to_dfd, &to_s, false) {
            Ok(p) => p,
            Err(e) => return e,
        }
    };

    let tv = match crate::fs::lookup(&target) {
        Some(v) => v,
        None => return ENOENT,
    };
    if !vnode_is_dir(&tv) {
        return ENOTDIR;
    }

    let src = match src_mount {
        Some(m) => m,
        None => return EINVAL,
    };
    if let Some(old) = &src_old_mp {
        if *old == target {
            return EINVAL;
        }
    }

    // Detach the old entry by id: a plain mount_remove would cascade the
    // whole subtree (MNT_DETACH) instead of moving it.
    if src_old_mp.is_some() {
        let ns = crate::fs::mount::current_ns();
        ns.mounts.lock().retain(|m| m.id != src.id);
    }

    let new_mnt = crate::fs::mount::Mount {
        mountpoint: target.clone(),
        root: src.root.clone(),
        fstype: src.fstype,
        source: src.source.clone(),
        // MountFd carries MOUNT_ATTR_* bits (fsmount / mount_setattr on a
        // detached fd); convert them to MS_* before merging.
        flags: (src.flags | ma::ms_from_attr(src_attr.0)) & !ma::ms_from_attr(src_attr.1),
        open_count: core::sync::atomic::AtomicUsize::new(0),
        layer: 0,
        // Identity is preserved across the move (the mount object moved, it
        // was not recreated).
        id: src.id,
    };
    if let Err(e) = crate::fs::mount::mount_add(new_mnt) {
        return e;
    }
    // Rebind the moved fd's remembered path (dup'ed fds share this OpenFile).
    if let Some(fd) = src_fd {
        let _ = ma::set_fd_path(fd, &target);
    }
    0
}

/// Read and validate a `struct mnt_id_req` from userspace.
fn read_mnt_id_req(req: u64) -> Result<ma::MntIdReq, u64> {
    if !validate_user_read_range(req, ma::MNT_ID_REQ_SIZE_VER0) {
        return Err(EFAULT);
    }
    // SAFETY: the range was checked PRESENT+USER above; MntIdReq is repr(C)
    // plain-old-data, so a plain unaligned copy is sound.
    let r = unsafe { core::ptr::read_unaligned(req as *const ma::MntIdReq) };
    if r.size as usize > ma::MOUNT_API_PAGE_SIZE {
        return Err(E2BIG);
    }
    if (r.size as usize) < ma::MNT_ID_REQ_SIZE_VER0 || r.spare != 0 {
        return Err(EINVAL);
    }
    Ok(r)
}

/// `statmount(const struct mnt_id_req *req, struct statmount *buf, size_t bufsize, unsigned int flags)`.
pub(crate) fn sys_statmount(req: u64, buf: u64, bufsize: usize, flags: u32) -> u64 {
    if flags != 0 {
        return EINVAL;
    }
    let kreq = match read_mnt_id_req(req) {
        Ok(r) => r,
        Err(e) => return e,
    };
    let mnt_ns = crate::fs::mount::current_ns();
    let mounts: Vec<Arc<crate::fs::mount::Mount>> = mnt_ns.mounts.lock().clone();
    if mounts.is_empty() {
        return ENOENT;
    }
    let idx = if kreq.mnt_id == ma::LSMT_ROOT {
        crate::fs::mount::root_index(&mounts)
    } else {
        match crate::fs::mount::find_by_id(&mounts, kreq.mnt_id) {
            Some(i) => i,
            None => return ENOENT,
        }
    };
    let m = &mounts[idx];
    let parent = crate::fs::mount::parent_index(&mounts, idx);

    // Request mask: 0 means "everything supported". Echo what we filled.
    let mask = if kreq.param == 0 { ma::STATMOUNT_MNT_ALL } else { kreq.param & ma::STATMOUNT_MNT_ALL };

    let mut sm = ma::Statmount::default();
    sm.mask = mask;
    sm.sb_dev_major = 0; // no superblock device identity (pseudo filesystems)
    sm.sb_dev_minor = 0;
    sm.sb_magic = crate::fs::mount_api::magic_for_fstype(m.fstype);
    sm.sb_flags = (m.flags
        & (crate::fs::mount::MS_RDONLY
            | crate::fs::mount::MS_SYNCHRONOUS
            | crate::fs::mount::MS_MANDLOCK
            | crate::fs::mount::MS_DIRSYNC)) as u32;
    sm.mnt_id = m.id;
    sm.mnt_parent_id = mounts[parent].id;
    // Legacy 32-bit ids: the mountinfo index+1 is what /proc/self/mountinfo
    // reports as field 1, so a client can correlate the two interfaces.
    sm.mnt_id_old = (idx + 1) as u32;
    sm.mnt_parent_id_old = (parent + 1) as u32;
    sm.mnt_attr = ma::attr_from_ms(m.flags);
    let (prop, peer, master, from) =
        crate::fs::mount::propagation_fields(mnt_ns.id, m.id);
    sm.mnt_propagation = prop;
    sm.mnt_peer_group = peer;
    sm.mnt_master = master;
    sm.propagate_from = from;

    // Strings live after the 512-byte header in fs_type, mnt_root, mnt_point
    // order; each field is a byte offset from the start of the struct.
    let mut strings: Vec<u8> = Vec::new();
    let mut off_type = 0u32;
    let mut off_root = 0u32;
    let mut off_point = 0u32;
    if mask & ma::STATMOUNT_FS_TYPE != 0 {
        off_type = (512 + strings.len()) as u32;
        strings.extend_from_slice(m.fstype.as_bytes());
        strings.push(0);
    }
    if mask & ma::STATMOUNT_MNT_ROOT != 0 {
        off_root = (512 + strings.len()) as u32;
        strings.extend_from_slice(b"/");
        strings.push(0);
    }
    if mask & ma::STATMOUNT_MNT_POINT != 0 {
        off_point = (512 + strings.len()) as u32;
        strings.extend_from_slice(m.mountpoint.as_bytes());
        strings.push(0);
    }
    sm.fs_type = off_type;
    sm.mnt_root = off_root;
    sm.mnt_point = off_point;
    sm.size = (bufsize.min(512) + strings.len()) as u32;

    // Copy the header prefix (min(bufsize,512) bytes) first: a caller that
    // gets EOVERFLOW below can still read `size` and retry with that buffer.
    let hdr_n = bufsize.min(512);
    if hdr_n > 0 {
        if !validate_user_write_range(buf, hdr_n) {
            return EFAULT;
        }
        // SAFETY: Statmount is repr(C) POD; the slice covers exactly hdr_n
        // bytes of the local struct (hdr_n <= 512 == size_of::<Statmount>()).
        let hdr = unsafe {
            core::slice::from_raw_parts(&sm as *const ma::Statmount as *const u8, hdr_n)
        };
        if let Err(e) = crate::memory::uaccess::copy_to_user(buf, hdr) {
            return e;
        }
    }
    // A requested string that does not fit is EOVERFLOW.
    if !strings.is_empty() && bufsize < 512 + strings.len() {
        return EOVERFLOW;
    }
    if !strings.is_empty() {
        let dst = match buf.checked_add(512) {
            Some(d) => d,
            None => return EFAULT,
        };
        if !validate_user_write_range(dst, strings.len()) {
            return EFAULT;
        }
        if let Err(e) = crate::memory::uaccess::copy_to_user(dst, &strings) {
            return e;
        }
    }
    0
}

/// `listmount(const struct mnt_id_req *req, u64 *mnt_ids, size_t nr, unsigned int flags)`.
pub(crate) fn sys_listmount(req: u64, mnt_ids: u64, nr: usize, flags: u32) -> u64 {
    if flags != 0 {
        return EINVAL;
    }
    let kreq = match read_mnt_id_req(req) {
        Ok(r) => r,
        Err(e) => return e,
    };
    if nr == 0 {
        return 0;
    }
    let bytes = match nr.checked_mul(core::mem::size_of::<u64>()) {
        Some(b) => b,
        None => return EINVAL,
    };
    if !validate_user_write_range(mnt_ids, bytes) {
        return EFAULT;
    }
    let mounts: Vec<Arc<crate::fs::mount::Mount>> = crate::fs::mount::current_ns().mounts.lock().clone();
    if mounts.is_empty() {
        return ENOENT;
    }
    let parent = if kreq.mnt_id == ma::LSMT_ROOT {
        crate::fs::mount::root_index(&mounts)
    } else {
        match crate::fs::mount::find_by_id(&mounts, kreq.mnt_id) {
            Some(i) => i,
            None => return ENOENT,
        }
    };
    let parent_mp = mounts[parent].mountpoint.clone();
    // Children of the requested mount, in id order, strictly after the
    // caller's cursor (param = last id of the previous page; 0 = first page).
    // A cursor naming a mount that has since vanished simply skips ahead.
    let mut ids: Vec<u64> = Vec::new();
    for (i, m) in mounts.iter().enumerate() {
        if i == parent {
            continue;
        }
        if parent_mp == "/" || fs_core::path::covers(&parent_mp, &m.mountpoint) {
            if m.id > kreq.param {
                ids.push(m.id);
            }
        }
    }
    ids.sort_unstable();
    ids.truncate(nr);
    for (i, id) in ids.iter().enumerate() {
        match mnt_ids.checked_add((i as u64) * 8) {
            Some(dst) => {
                if let Err(e) = crate::memory::uaccess::write(dst, id) {
                    return e;
                }
            }
            None => return EFAULT,
        }
    }
    ids.len() as u64
}
