use super::*;
use crate::fs::vfs::decode_dev;

pub(crate) fn fill_stat_from_vnode(statbuf: *mut Stat, vnode: &VNode) {
    let mut st = Stat::default();
    // Synthetic VNodes with no filesystem instance: the reserved ids from
    // fs/vfs.rs. Every arm that has a distinct identity overwrites this.
    st.st_dev = crate::fs::vfs::DEV_ANON;
    match vnode {
        crate::fs::vfs::VNode::IoUring { .. } | crate::fs::vfs::VNode::SeccompListener(_) => {
            st.st_mode = 0o140000 | 0o600; // S_IFCHR | 0600
            st.st_nlink = 1;
            st.st_size = 0;
            st.st_blksize = 4096;
            st.st_blocks = 0;
        }
        crate::fs::vfs::VNode::UnixSocket(_) | crate::fs::vfs::VNode::InetSocket(_) | crate::fs::vfs::VNode::UdpSocket(_) => {
            st.st_mode = 0o140000 | 0o755;
            st.st_nlink = 1;
            st.st_ino = 100;
            st.st_dev = crate::fs::vfs::DEV_SOCK;
        }
        crate::fs::vfs::VNode::Directory { .. } => {
            st.st_mode = 0o040000 | 0o755;
            st.st_nlink = 2;
            st.st_size = 4096;
            st.st_blksize = 4096;
            st.st_blocks = 8;
            // Every initrd tar directory is (DEV_INITRD, 1); inotify keys
            // VNode::Directory by its canonical-path hash instead, so the
            // collision only affects stat consumers, as it did before.
            st.st_ino = 1;
            st.st_dev = crate::fs::vfs::DEV_INITRD;
        }
        crate::fs::vfs::VNode::InitrdFile { data, .. } => {
            st.st_mode = 0o100000 | 0o755;
            st.st_nlink = 1;
            st.st_size = data.len() as i64;
            st.st_blksize = 4096;
            st.st_blocks = ((data.len() + 511) / 512) as i64;
            st.st_ino = (data.as_ptr() as u64) | 1;
            st.st_dev = crate::fs::vfs::DEV_INITRD;
        }
        crate::fs::vfs::VNode::BlockFile { start_sector, size, .. } => {
            st.st_mode = 0o100000 | 0o755;
            st.st_nlink = 1;
            st.st_size = *size as i64;
            st.st_blksize = 512;
            st.st_blocks = ((*size + 511) / 512) as i64;
            st.st_ino = *start_sector | 2;
            st.st_dev = crate::fs::vfs::DEV_BLOCK;
        }
        crate::fs::vfs::VNode::UsbBlockDevice { index, .. } => {
            // Linux sd: major 8, whole-disk minor = 16 * index.
            let size = crate::drivers::usb::msc::capacity_bytes(*index);
            st.st_mode = 0o060000 | 0o660;
            st.st_nlink = 1;
            st.st_size = size as i64;
            st.st_blksize = 512;
            st.st_blocks = ((size + 511) / 512) as i64;
            st.st_ino = 0x5344_0000 | (*index as u64);
            st.st_dev = crate::fs::vfs::DEV_USB_BLOCK;
            st.st_rdev = (8 << 8) | ((*index as u64) * 16);
        }
        crate::fs::vfs::VNode::InputEventDevice { minor } => {
            // Char device 13:64+N — must match the sysfs entry so
            // udev-style devnum lookups (libinput path backend) resolve.
            st.st_mode = 0o020000 | 0o660;
            st.st_uid = 0;
            st.st_gid = 1000; // seatd/mywima run as uid/gid 1000; the group class
                              // lets them open input devices.
            st.st_rdev = (13 << 8) | (64 + *minor as u64); // makedev(13, 64+N)
            st.st_nlink = 1;
            st.st_blksize = 512;
        }
        crate::fs::vfs::VNode::InputMiceDevice { .. } => {
            // Char device 13:63 — Linux mouse multiplexer.
            st.st_mode = 0o020000 | 0o660;
            st.st_uid = 0;
            st.st_gid = 1000;
            st.st_rdev = (13 << 8) | 63; // makedev(13, 63)
            st.st_nlink = 1;
            st.st_blksize = 512;
        }
        crate::fs::vfs::VNode::DrmDevice { minor, .. } => {
            st.st_mode = 0o020000 | 0o666;
            st.st_uid = 0;
            st.st_gid = 1000; // the render node is group-accessible to uid 1000.
            st.st_rdev = (226 << 8) | (*minor as u64); // makedev(226, minor)
            st.st_nlink = 1;
            st.st_size = 0;
            st.st_blksize = 512;
            st.st_blocks = 0;
            st.st_ino = 2260 + (*minor as u64);
            st.st_dev = crate::fs::vfs::DEV_TTY;
        }
        crate::fs::vfs::VNode::TtyDevice { vt: _ } => {
            st.st_mode = 0o020000 | 0o666;
            st.st_rdev = (4 << 8) | 0; // makedev(4, 0) for tty0
            st.st_nlink = 1;
            st.st_size = 0;
            st.st_blksize = 512;
            st.st_blocks = 0;
            st.st_ino = 40;
            st.st_dev = crate::fs::vfs::DEV_TTY;
        }
        crate::fs::vfs::VNode::PtyMaster(_) => {
            st.st_mode = 0o020000 | 0o666; // S_IFCHR | 0666
            st.st_rdev = (5 << 8) | 2;     // makedev(5, 2) for /dev/ptmx
            st.st_nlink = 1;
            st.st_size = 0;
            st.st_blksize = 512;
            st.st_blocks = 0;
            st.st_ino = 52;
            st.st_dev = crate::fs::vfs::DEV_TTY;
        }
        crate::fs::vfs::VNode::PtySlave(pty) => {
            let p = pty.lock();
            let id = p.id;
            st.st_mode = 0o020000 | (p.mode & 0o7777); // S_IFCHR | stored perms
            st.st_uid = p.uid;
            st.st_gid = p.gid;
            st.st_rdev = (136 << 8) | (id as u64 & 0xFF); // makedev(136, id) for /dev/pts/<id>
            st.st_nlink = 1;
            st.st_size = 0;
            st.st_blksize = 512;
            st.st_blocks = 0;
            st.st_ino = 1360 + id as u64;
            st.st_dev = crate::fs::vfs::DEV_TTY;
        }
        crate::fs::vfs::VNode::NullDevice => {
            st.st_mode = 0o020000 | 0o666;
            st.st_rdev = (1 << 8) | 3; // makedev(1, 3) /dev/null
            st.st_nlink = 1;
            st.st_size = 0;
            st.st_blksize = 512;
            st.st_blocks = 0;
            st.st_ino = 13;
            st.st_dev = crate::fs::vfs::DEV_TTY;
        }
        crate::fs::vfs::VNode::ZeroDevice => {
            st.st_mode = 0o020000 | 0o666;
            st.st_rdev = (1 << 8) | 5; // makedev(1, 5) /dev/zero
            st.st_nlink = 1;
            st.st_size = 0;
            st.st_blksize = 512;
            st.st_blocks = 0;
            st.st_ino = 15;
            st.st_dev = crate::fs::vfs::DEV_TTY;
        }
        crate::fs::vfs::VNode::RandomDevice => {
            st.st_mode = 0o020000 | 0o666;
            st.st_rdev = (1 << 8) | 9; // makedev(1, 9) /dev/urandom
            st.st_nlink = 1;
            st.st_size = 0;
            st.st_blksize = 512;
            st.st_blocks = 0;
            st.st_ino = 19;
            st.st_dev = crate::fs::vfs::DEV_TTY;
        }
        crate::fs::vfs::VNode::DmaBuf(dma_buf) => {
            let dmabuf = dma_buf.lock();
            st.st_mode = 0o020000 | 0o666; // S_IFCHR | 0666
            st.st_nlink = 1;
            st.st_size = dmabuf.size as i64;
            st.st_blksize = 512;
            st.st_blocks = 0;
        }
        crate::fs::vfs::VNode::SyncFile { .. } | crate::fs::vfs::VNode::SyncObjFile { .. } => {
            // anon_inode-style: regular file, 0600 (Linux sync_file stat).
            st.st_mode = 0o100000 | 0o600;
            st.st_nlink = 1;
            st.st_size = 0;
            st.st_blksize = 512;
            st.st_blocks = 0;
        }
        crate::fs::vfs::VNode::PcSpeakerDevice | crate::fs::vfs::VNode::DspAudioDevice | crate::fs::vfs::VNode::FbDevice { .. } | crate::fs::vfs::VNode::Epoll(..) | crate::fs::vfs::VNode::EventFd(..) | crate::fs::vfs::VNode::TimerFd(..) | crate::fs::vfs::VNode::SignalFd(..) | crate::fs::vfs::VNode::Inotify(..) | crate::fs::vfs::VNode::FuseDevice | crate::fs::vfs::VNode::SerialDevice => {
            // Character device
            st.st_mode = 0o020000 | 0o666;
            st.st_nlink = 1;
            st.st_size = 0;
            st.st_blksize = 512;
            st.st_blocks = 0;
        }
        crate::fs::vfs::VNode::SndControlDevice { card } => {
            st.st_mode = 0o020000 | 0o666;
            st.st_nlink = 1;
            st.st_size = 0;
            st.st_blksize = 512;
            st.st_blocks = 0;
            // major 116, minor = card*32 + control(0)
            st.st_rdev = (116 << 8) | ((*card as u64) * 32 + crate::drivers::sound::MINOR_CONTROL);
        }
        crate::fs::vfs::VNode::SndPcmDevice { sub } => {
            st.st_mode = 0o020000 | 0o666;
            st.st_nlink = 1;
            st.st_size = 0;
            st.st_blksize = 512;
            st.st_blocks = 0;
            // major 116, minor = card*32 + (16 playback | 24 capture) + device
            let base = if sub.meta.stream == crate::drivers::sound::PLAYBACK {
                crate::drivers::sound::MINOR_PCM_PLAYBACK
            } else {
                crate::drivers::sound::MINOR_PCM_CAPTURE
            };
            st.st_rdev = (116 << 8) | ((sub.meta.card as u64) * 32 + base + sub.meta.device as u64);
        }
        // Mount-API object fds (fsopen/fspick/fsmount/open_tree): anonymous
        // kernel objects, stat as a char-like node with no backing file.
        crate::fs::vfs::VNode::FsContext(_) | crate::fs::vfs::VNode::MountFd(_) => {
            st.st_mode = 0o140000 | 0o600; // S_IFCHR | 0600
            st.st_nlink = 1;
            st.st_size = 0;
            st.st_blksize = 4096;
            st.st_blocks = 0;
        }
        crate::fs::vfs::VNode::Namespace(_) => {
            // Namespace file descriptors have no meaningful stat; report as
            // a character device with zero size.
            st.st_mode = 0o020000 | 0o666;
            st.st_nlink = 1;
            st.st_size = 0;
            st.st_blksize = 512;
            st.st_blocks = 0;
        }
        crate::fs::vfs::VNode::FsNode { node, .. } => {
            st = node.stat();
        }
        crate::fs::vfs::VNode::Pipe { .. } => {
            st.st_mode = 0o010000 | 0o666;
        }
    }
    unsafe {
        core::ptr::write(statbuf, st);
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct StatxTimestamp {
    pub tv_sec: i64,
    pub tv_nsec: u32,
    pub __reserved: i32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct Statx {
    pub stx_mask: u32,
    pub stx_blksize: u32,
    pub stx_attributes: u64,
    pub stx_nlink: u32,
    pub stx_uid: u32,
    pub stx_gid: u32,
    pub stx_mode: u16,
    pub __spare0: [u16; 1],
    pub stx_ino: u64,
    pub stx_size: u64,
    pub stx_blocks: u64,
    pub stx_attributes_mask: u64,
    pub stx_atime: StatxTimestamp,
    pub stx_btime: StatxTimestamp,
    pub stx_ctime: StatxTimestamp,
    pub stx_mtime: StatxTimestamp,
    pub stx_rdev_major: u32,
    pub stx_rdev_minor: u32,
    pub stx_dev_major: u32,
    pub stx_dev_minor: u32,
    pub stx_mnt_id: u64,
    pub stx_dio_mem_align: u32,
    pub stx_dio_offset_align: u32,
    pub stx_subvol: u64,
    pub stx_atomic_write_unit_min: u32,
    pub stx_atomic_write_unit_max: u32,
    pub stx_atomic_write_segments_max: u32,
    pub __spare2: [u32; 1],
    pub __spare3: [u64; 9],
}

pub(crate) fn stat_internal(path: &str, st: &mut Stat) -> u64 {
    match crate::fs::lookup(path) {
        Some(v) => {
            fill_stat_from_vnode(st as *mut Stat, &v);
            0
        }
        None => ENOENT,
    }
}

/// `stat` without following the final symlink (`lstat`, and `newfstatat` with
/// `AT_SYMLINK_NOFOLLOW`).
///
/// The whole-path lookup resolves symlinks at every component including the
/// last, so a link reports the target's inode and mode. Looking the leaf up in
/// its parent directory is the only route that yields the link itself. As in
/// `sys_readlinkat`, synthetic nodes that are only produced by whole-path
/// lookup (`/dev/input/event0`, `/proc/self`, ...) have no parent entry, so
/// fall back to the resolving lookup rather than reporting ENOENT.
pub(crate) fn stat_internal_nofollow(path: &str, st: &mut Stat) -> u64 {
    let trimmed = path.trim_end_matches('/');
    let (parent_path, leaf) = match trimmed.rfind('/') {
        Some(0) => ("/", &trimmed[1..]),
        Some(idx) => (&trimmed[..idx], &trimmed[idx + 1..]),
        None => ("/", trimmed),
    };
    if !leaf.is_empty() && leaf != "." && leaf != ".." {
        if let Ok(crate::fs::vfs::VNode::FsNode { node, .. }) = crate::fs::lookup_checked(parent_path) {
            if let Ok(entry) = node.lookup(leaf) {
                let vnode = crate::fs::vfs::VNode::FsNode { node: entry, cursor: 0 };
                fill_stat_from_vnode(st as *mut Stat, &vnode);
                return 0;
            }
        }
    }
    stat_internal(path, st)
}

/// `fstat(fd)`: stat the open file description behind `fd`.
///
/// The descriptor table is authoritative for every fd, 0-2 included. A
/// console fd reports the tty because the table holds a `TtyDevice` for it
/// (`fill_stat_from_vnode`); a redirected `prog < file` reports the file; a
/// closed fd is EBADF. There is no fd-number special case -- fabricating a
/// tty stat for fd<=2 made `fstat(0)` lie about a redirected stdin.
pub(crate) fn fstat_internal(fd: usize, st: &mut Stat) -> u64 {
    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return EBADF,
    };
    let arc_opt = {
        let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
        if fd < p.fd_table.len() {
            p.fd_table[fd].clone()
        } else {
            None
        }
    };
    if let Some(arc_vnode) = arc_opt {
        let open_file = arc_vnode.lock();
        fill_stat_from_vnode(st as *mut Stat, &open_file.vnode);
        0
    } else {
        EBADF
    }
}


pub(crate) fn sys_stat_path(path_ptr: u64, statbuf: *mut Stat) -> u64 {
    if !validate_user_write_range(statbuf as u64, core::mem::size_of::<Stat>()) {
        return EFAULT;
    }
    let path = match read_user_cstring(path_ptr) {
        Some(path) => path,
        None => return EFAULT,
    };
    let mut st = Stat::default();
    let ret = stat_internal(&path, &mut st);
    if ret == 0 {
        unsafe {
            core::ptr::write(statbuf, st);
        }
    }
    ret
}

/// `lstat(2)` (x86-64 6): stat the link itself, not what it points at.
pub(crate) fn sys_lstat_path(path_ptr: u64, statbuf: *mut Stat) -> u64 {
    if !validate_user_write_range(statbuf as u64, core::mem::size_of::<Stat>()) {
        return EFAULT;
    }
    let path = match read_user_cstring(path_ptr) {
        Some(path) => path,
        None => return EFAULT,
    };
    let mut st = Stat::default();
    let ret = stat_internal_nofollow(&path, &mut st);
    if ret == 0 {
        unsafe {
            core::ptr::write(statbuf, st);
        }
    }
    ret
}

pub(crate) fn sys_fstat_fd(fd: usize, statbuf: *mut Stat) -> u64 {
    if !validate_user_write_range(statbuf as u64, core::mem::size_of::<Stat>()) {
        return EFAULT;
    }
    let mut st = Stat::default();
    let ret = fstat_internal(fd, &mut st);
    if ret == 0 {
        unsafe {
            core::ptr::write(statbuf, st);
        }
    }
    ret
}

pub(crate) fn sys_statx(dirfd: i32, path_ptr: u64, flags: u32, mask: u32, statxbuf: *mut Statx) -> u64 {
    const AT_FDCWD: i32 = -100;
    const AT_SYMLINK_NOFOLLOW: u32 = 0x100;
    const AT_NO_AUTOMOUNT: u32 = 0x800;
    const AT_EMPTY_PATH: u32 = 0x1000;

    let valid_flags = AT_SYMLINK_NOFOLLOW | AT_NO_AUTOMOUNT | AT_EMPTY_PATH | 0x6000;
    if flags & !valid_flags != 0 {
        return EINVAL;
    }
    if !validate_user_write_range(statxbuf as u64, core::mem::size_of::<Statx>()) {
        return EFAULT;
    }
    let path = match read_user_cstring(path_ptr) {
        Some(p) => p,
        None => return EFAULT,
    };
    let mut st = Stat::default();
    let ret = if path.is_empty() && (flags & AT_EMPTY_PATH) != 0 {
        if dirfd == AT_FDCWD {
            stat_internal("/", &mut st)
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
        } else {
            stat_internal(&full_path, &mut st)
        }
    };

    if ret != 0 {
        #[cfg(feature = "dsp_verbose")]
        crate::dprintln!("sys_statx: dirfd={} path='{}' -> err={}", dirfd, path, ret);
        return ret;
    }

    // Honor the caller's mask: we fill every field below, so the
    // reported stx_mask is (fields filled) & (fields requested).
    // A zero mask means STATX_BASIC_STATS on Linux (the path glibc's
    // stat() wrapper takes is 0x7ff explicitly; 0 is what raw callers
    // that only want the basics pass). Unknown request bits are
    // dropped by the AND, matching Linux's `mask &= STATX_ALL_VALID`.
    const STATX_BASIC_STATS: u32 = 0x0000_07ff;
    const STATX_MNT_ID: u32 = 0x0000_1000;
    const STATX_MNT_ID_UNIQUE: u32 = 0x0000_4000;
    const STATX_ALL_VALID: u32 = 0x0000_0fff | STATX_MNT_ID | STATX_MNT_ID_UNIQUE;
    let request = if mask == 0 { STATX_BASIC_STATS } else { mask & STATX_ALL_VALID };
    let filled = STATX_BASIC_STATS | STATX_MNT_ID | STATX_MNT_ID_UNIQUE;
    let mut sx = Statx::default();
    sx.stx_mask = filled & request;
    sx.stx_blksize = if st.st_blksize > 0 { st.st_blksize as u32 } else { 4096 };
    sx.stx_nlink = st.st_nlink as u32;
    sx.stx_uid = st.st_uid;
    sx.stx_gid = st.st_gid;
    sx.stx_mode = st.st_mode as u16;
    sx.stx_ino = if st.st_ino != 0 { st.st_ino } else { 1 };
    sx.stx_size = if st.st_size >= 0 { st.st_size as u64 } else { 0 };
    sx.stx_blocks = if st.st_blocks >= 0 { st.st_blocks as u64 } else { 0 };
    // tv_nsec comes from the Stat nsec halves (tmpfs/ext4 populate
    // them); clamp defensively into [0, 1e9) for Stat sources that
    // only fill whole seconds.
    let nsec = |n: u64| -> u32 { (n.min(999_999_999)) as u32 };
    sx.stx_atime = StatxTimestamp { tv_sec: st.st_atime as i64, tv_nsec: nsec(st.st_atime_nsec), __reserved: 0 };
    sx.stx_mtime = StatxTimestamp { tv_sec: st.st_mtime as i64, tv_nsec: nsec(st.st_mtime_nsec), __reserved: 0 };
    sx.stx_ctime = StatxTimestamp { tv_sec: st.st_ctime as i64, tv_nsec: nsec(st.st_ctime_nsec), __reserved: 0 };
    let (rdev_major, rdev_minor) = decode_dev(st.st_rdev);
    sx.stx_rdev_major = rdev_major;
    sx.stx_rdev_minor = rdev_minor;
    // Real st_dev decoded with the Linux dev_t encoding — not the
    // old hardcoded (0, 1), which lied for every filesystem whose
    // Stat carries a different st_dev.
    let (dev_major, dev_minor) = decode_dev(st.st_dev);
    sx.stx_dev_major = dev_major;
    sx.stx_dev_minor = dev_minor;
    sx.stx_mnt_id = 1;

    unsafe {
        core::ptr::write(statxbuf, sx);
    }
    #[cfg(feature = "dsp_verbose")]
    crate::dprintln!("sys_statx: dirfd={} path='{}' -> OK (ino={}, mode={:#o})", dirfd, path, sx.stx_ino, sx.stx_mode);
    0
}

pub const SYSFS_MAGIC: u64 = 0x62656572;
pub const EXT4_SUPER_MAGIC: u64 = 0xef53;
pub const TMPFS_MAGIC: u64 = 0x01021994;
pub const PROC_SUPER_MAGIC: u64 = 0x9fa0;
pub const CGROUP2_SUPER_MAGIC: u64 = 0x63677270;
pub const MSDOS_SUPER_MAGIC: u64 = 0x4d44;

/// `statfs` magic for a mount's fstype, as Linux reports it. The mount
/// table is the authority — no path-prefix guessing.
fn magic_for_fstype(fstype: &str) -> u64 {
    match fstype {
        "tmpfs" | "devtmpfs" => TMPFS_MAGIC,
        "sysfs" => SYSFS_MAGIC,
        "proc" => PROC_SUPER_MAGIC,
        "cgroup2" => CGROUP2_SUPER_MAGIC,
        "vfat" => MSDOS_SUPER_MAGIC,
        _ => EXT4_SUPER_MAGIC,
    }
}

/// Magic for a path, resolved through the caller's mount namespace.
fn magic_for_path(path: &str) -> u64 {
    let cwd = crate::tasks::current_thread()
        .map(|t| crate::tasks::thread_process(&t).lock().cwd.clone())
        .unwrap_or_else(|| alloc::string::String::from("/"));
    let canonical = crate::fs::canonicalize_path(&cwd, path);
    match crate::fs::mount::resolve_mount_current(&canonical) {
        Some((mnt, _)) => magic_for_fstype(&mnt.fstype),
        None => EXT4_SUPER_MAGIC,
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct Statfs {
    pub f_type: u64,
    pub f_bsize: u64,
    pub f_blocks: u64,
    pub f_bfree: u64,
    pub f_bavail: u64,
    pub f_files: u64,
    pub f_ffree: u64,
    pub f_fsid: [i32; 2],
    pub f_namelen: u64,
    pub f_frsize: u64,
    pub f_flags: u64,
    pub f_spare: [u64; 4],
}

pub(crate) fn sys_statfs(path_ptr: u64, buf_ptr: *mut Statfs) -> u64 {
    if !validate_user_write_range(buf_ptr as u64, core::mem::size_of::<Statfs>()) {
        return EFAULT;
    }
    let path = match read_user_cstring(path_ptr) {
        Some(p) => p,
        None => return EFAULT,
    };
    let magic = magic_for_path(&path);
    let mut sf = Statfs::default();
    sf.f_type = magic;
    sf.f_bsize = 4096;
    sf.f_blocks = 1024 * 1024;
    sf.f_bfree = 512 * 1024;
    sf.f_bavail = 512 * 1024;
    sf.f_files = 100000;
    sf.f_ffree = 90000;
    sf.f_namelen = 255;
    sf.f_frsize = 4096;
    unsafe {
        core::ptr::write(buf_ptr, sf);
    }
    crate::dprintln!("sys_statfs: path='{}' magic={:#x}", path, magic);
    0
}

pub(crate) fn sys_fstatfs(fd: usize, buf_ptr: *mut Statfs) -> u64 {
    if !validate_user_write_range(buf_ptr as u64, core::mem::size_of::<Statfs>()) {
        return EFAULT;
    }
    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return EBADF,
    };
    let file_opt = {
        let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
        if fd < p.fd_table.len() {
            p.fd_table[fd].clone()
        } else {
            None
        }
    };
    let magic = if let Some(arc_vnode) = file_opt {
        let open_file = arc_vnode.lock();
        // Kind-based first: fds received via SCM_RIGHTS (Firefox IPC
        // shared memory) carry no path, so path prefixes miss them.
        // A tmpfs/memfd-backed node reports TMPFS_MAGIC like Linux.
        let is_tmpfs_kind = match &open_file.vnode {
            crate::fs::vfs::VNode::FsNode { node, .. } => node
                .as_any()
                .downcast_ref::<crate::fs::tmpfs::TmpFsNode>()
                .is_some(),
            _ => false,
        };
        if is_tmpfs_kind {
            TMPFS_MAGIC
        } else if !open_file.path.is_empty() {
            magic_for_path(&open_file.path)
        } else {
            EXT4_SUPER_MAGIC
        }
    } else {
        EXT4_SUPER_MAGIC
    };
    let mut sf = Statfs::default();
    sf.f_type = magic;
    sf.f_bsize = 4096;
    sf.f_blocks = 1024 * 1024;
    sf.f_bfree = 512 * 1024;
    sf.f_bavail = 512 * 1024;
    sf.f_files = 100000;
    sf.f_ffree = 90000;
    sf.f_namelen = 255;
    sf.f_frsize = 4096;
    unsafe {
        core::ptr::write(buf_ptr, sf);
    }
    crate::dprintln!("sys_fstatfs: fd={} magic={:#x}", fd, magic);
    0
}

