use super::*;

pub(crate) fn sys_mount(source: u64, target: u64, fstype: u64, flags: u64, _data: u64) -> u64 {
    let mut src = if source == 0 {
        alloc::string::String::new()
    } else {
        match read_user_cstring(source) {
            Some(s) => s,
            None => return crate::arch::x86_64::syscalls::EFAULT,
        }
    };
    // Linux treats mount source "none" as equivalent to NULL for bind mounts.
    if src == "none" {
        src.clear();
    }
    let tgt_raw = match read_user_cstring(target) {
        Some(s) => s,
        None => return crate::arch::x86_64::syscalls::EFAULT,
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
            None => return crate::arch::x86_64::syscalls::EFAULT,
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
        return if crate::fs::lookup(&tgt).is_some() {
            0
        } else {
            crate::arch::x86_64::syscalls::ENOENT
        };
    }

    // ── Bind mount ────────────────────────────────────────────────────────
    if flags & crate::fs::mount::MS_BIND != 0 {
        // Resolve the source path to a vnode.
        let src_vnode = if src.is_empty() {
            return crate::arch::x86_64::syscalls::EINVAL;
        } else {
            match crate::fs::lookup(&src) {
                Some(v) => v,
                None => return crate::arch::x86_64::syscalls::ENOENT,
            }
        };

        // The mount target must exist.
        if crate::fs::lookup(&tgt).is_none() {
            return crate::arch::x86_64::syscalls::ENOENT;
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
        };

        return match crate::fs::mount::mount_add(mnt) {
            Ok(()) => 0,
            Err(e) => e,
        };
    }

    // ── Remount (readonly) ────────────────────────────────────────────────
    if flags & crate::fs::mount::MS_REMOUNT != 0 {
        // Remount-notify is not yet supported; bwrap's basic flow doesn't need it.
        return crate::arch::x86_64::syscalls::ENOTSUP;
    }

    // ── The mount point must exist (for new mounts) ───────────────────────
    if crate::fs::lookup(&tgt).is_none() {
        return crate::arch::x86_64::syscalls::ENOENT;
    }

    // An ext4/ext2 source names a block device or a loopback file; every
    // other filesystem is mounted without one.
    let mount_source = if src.is_empty() {
        if ft == "ext4" || ft == "ext2" {
            crate::fs::mount::MountSource::Block
        } else {
            crate::fs::mount::MountSource::None
        }
    } else if ft == "ext4" || ft == "ext2" {
        match crate::fs::lookup(&src) {
            Some(crate::fs::vfs::VNode::FsNode { node, .. }) => {
                crate::fs::mount::MountSource::File(node)
            }
            _ => return crate::arch::x86_64::syscalls::ENOENT,
        }
    } else {
        crate::fs::mount::MountSource::None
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
        _ => "unknown",
    };

    // procfs is served by the kernel's synthetic resolver, not by the empty
    // `TmpFsNode` that `ProcFs::mount` hands back. Wrapping that node in
    // `MountRoot::Fs` would make this mount the longest match for `/proc/...`
    // and then return NotFound for every entry (`/proc/self` included), because
    // a non-root `MountRoot::Fs` mount does not fall through to the legacy
    // synthetic arms. `MountRoot::Proc` keeps `mount -t proc` behaving like the
    // boot-time pseudo mount instead of shadowing it with an empty directory.
    let mount_root = if fstype_static == "proc" {
        crate::fs::mount::MountRoot::Proc
    } else {
        crate::fs::mount::MountRoot::Fs(root)
    };

    let mnt = crate::fs::mount::Mount {
        mountpoint: tgt.clone(),
        root: mount_root,
        fstype: fstype_static,
        source: if src.is_empty() { None } else { Some(src) },
        flags,
        open_count: core::sync::atomic::AtomicUsize::new(0),
        layer: 0,
    };

    match crate::fs::mount::mount_add(mnt) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

pub(crate) fn sys_umount2(target: u64, flags: u64) -> u64 {
    let tgt_raw = match read_user_cstring(target) {
        Some(s) => s,
        None => return crate::arch::x86_64::syscalls::EFAULT,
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
        None => return crate::arch::x86_64::syscalls::EFAULT,
    };
    let put_old = match read_user_cstring(put_old) {
        Some(s) => s,
        None => return crate::arch::x86_64::syscalls::EFAULT,
    };

    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return crate::arch::x86_64::syscalls::ESRCH,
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
        return crate::arch::x86_64::syscalls::ENOENT;
    }
    // put_old must exist.
    if crate::fs::lookup(&put_old).is_none() {
        return crate::arch::x86_64::syscalls::ENOENT;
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
/// a smaller buffer get `EINVAL`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct MountAttr {
    pub attr_set: u64,
    pub attr_clr: u64,
    pub propagation: u64,
    pub userns_fd: u64,
}

/// Mount attribute flags (Linux values from `<linux/mount_attr.h>`).
pub const MOUNT_ATTR_RDONLY: u64 = 0x0000_0001;
pub const MOUNT_ATTR_NOSUID: u64 = 0x0000_0002;
pub const MOUNT_ATTR_NODEV: u64 = 0x0000_0004;
pub const MOUNT_ATTR_NOEXEC: u64 = 0x0000_0008;

/// `mount_setattr(dfd, path, flags, uattr, usize)` — syscall #442.
///
/// Atomically changes mount attributes on the mountpoint covering `path`.
/// Supports `AT_EMPTY_PATH` (operate on the fd itself) and relative path
/// resolution against `dfd`.
pub(crate) fn sys_mount_setattr(
    dfd: i32,
    path_ptr: u64,
    flags: u32,
    uattr: u64,
    usize: usize,
) -> u64 {
    const AT_FDCWD: i32 = -100;
    const AT_EMPTY_PATH: u32 = 0x1000;

    // Size check: buffer must be at least sizeof(struct mount_attr).
    if usize < core::mem::size_of::<MountAttr>() {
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
    let attr = unsafe { core::ptr::read(uattr as *const MountAttr) };
    // propagation and userns_fd are copied for ABI compatibility but not
    // acted on yet (DragOS has no mount propagation or idmapped mounts).
    let _ = attr.propagation;
    let _ = attr.userns_fd;

    // Resolve the path.
    let canonical = if flags & AT_EMPTY_PATH != 0 {
        // AT_EMPTY_PATH: operate on the fd itself.
        if dfd == AT_FDCWD {
            // No fd — operate on root.
            alloc::string::String::from("/")
        } else {
            let thread = match crate::tasks::current_thread() {
                Some(t) => t,
                None => return ESRCH,
            };
            let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
            if dfd < 0 || dfd as usize >= p.fd_table.len() {
                return EBADF;
            }
            let slot = match p.fd_table[dfd as usize].as_ref() {
                Some(s) => s,
                None => return EBADF,
            };
            let file = slot.lock();
            let base = file.path.clone();
            drop(file);
            drop(p);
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

    // Convert DragOS mount_attr flags to MS_* flags.
    let mut set_flags: u64 = 0;
    let mut clr_flags: u64 = 0;
    if attr.attr_set & MOUNT_ATTR_RDONLY != 0 {
        set_flags |= crate::fs::mount::MS_RDONLY;
    }
    if attr.attr_set & MOUNT_ATTR_NOSUID != 0 {
        set_flags |= crate::fs::mount::MS_NOSUID;
    }
    if attr.attr_set & MOUNT_ATTR_NODEV != 0 {
        set_flags |= crate::fs::mount::MS_NODEV;
    }
    if attr.attr_set & MOUNT_ATTR_NOEXEC != 0 {
        set_flags |= crate::fs::mount::MS_NOEXEC;
    }
    if attr.attr_clr & MOUNT_ATTR_RDONLY != 0 {
        clr_flags |= crate::fs::mount::MS_RDONLY;
    }
    if attr.attr_clr & MOUNT_ATTR_NOSUID != 0 {
        clr_flags |= crate::fs::mount::MS_NOSUID;
    }
    if attr.attr_clr & MOUNT_ATTR_NODEV != 0 {
        clr_flags |= crate::fs::mount::MS_NODEV;
    }
    if attr.attr_clr & MOUNT_ATTR_NOEXEC != 0 {
        clr_flags |= crate::fs::mount::MS_NOEXEC;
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
pub(crate) fn sys_mknodat(dirfd: i32, pathname: u64, mode: u32, _dev: u64) -> u64 {
    let pathname = match read_user_cstring(pathname) {
        Some(s) => s,
        None => return crate::arch::x86_64::syscalls::EFAULT,
    };

    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return crate::arch::x86_64::syscalls::ESRCH,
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
        None => return crate::arch::x86_64::syscalls::EPERM,
    };

    let last_slash = clean.rfind('/');
    let (parent_path, name) = if let Some(idx) = last_slash {
        let parent = if idx == 0 { "/" } else { &clean[..idx] };
        (parent, &clean[idx + 1..])
    } else {
        ("/", clean)
    };

    if name.is_empty() {
        return crate::arch::x86_64::syscalls::EINVAL;
    }

    // Resolve parent directory.
    let parent_vnode = match crate::fs::lookup(parent_path) {
        Some(v) => v,
        None => return crate::arch::x86_64::syscalls::ENOENT,
    };
    if !vnode_is_dir(&parent_vnode) {
        return crate::arch::x86_64::syscalls::ENOTDIR;
    }

    // Check parent has write+execute.
    let parent_perms = match &parent_vnode {
        crate::fs::vfs::VNode::FsNode { node, .. } => crate::fs::perm::perms_of(node.as_ref()),
        _ => return crate::arch::x86_64::syscalls::ENOTDIR,
    };
    if !crate::fs::perm::check(&parent_perms, &creds, crate::fs::perm::Access::Write).is_allow()
        || !crate::fs::perm::check(&parent_perms, &creds, crate::fs::perm::Access::Execute).is_allow()
    {
        return crate::arch::x86_64::syscalls::EACCES;
    }

    // Only regular files supported here (device nodes via mknodat are ENOTSUP).
    let is_reg = (mode & 0o170000) == 0o100000 || (mode & 0o170000) == 0;
    if !is_reg {
        return crate::arch::x86_64::syscalls::ENOTSUP;
    }

    // Regular file creation under tmpfs.
    crate::fs::create(&path, false, mode);
    0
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
