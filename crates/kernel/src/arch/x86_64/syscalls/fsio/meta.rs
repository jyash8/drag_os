//! Filesystem administration, metadata and page-cache syscalls.
//!
//! This module is the "syscall-next" fs batch: `readahead` (187),
//! `remap_file_pages` (216), `ustat` (136), `sysfs` (139), `quotactl` (179),
//! `quotactl_fd` (443), `name_to_handle_at` (303), `open_by_handle_at` (304),
//! `file_getattr` (468) and `file_setattr` (469).
//!
//! Every ABI number comes from `/usr/include/asm/unistd_64.h` and every
//! payload struct is `repr(C)` with a compile-time size assert; errno order
//! follows the Linux implementation (or, where this kernel has no subsystem
//! to implement, the exact Linux `sys_ni_syscall` / no-config answer). Where
//! the operation is supported by the VFS it is really performed; where it is
//! not, the errno Linux itself would produce for that filesystem is returned
//! (never a fabricated success).

use super::*;

use crate::arch::x86_64::syscalls::{
    AT_FDCWD, E2BIG, EBADF, EFAULT, EINVAL, ENOENT, ENOSYS, ENOTDIR, EOPNOTSUPP, EPERM, Stat,
    with_current_process,
};
use crate::fs::vfs::VNode;
use crate::memory::FRAME_ALLOCATOR;
use crate::memory::space::{
    current_proc_arc, flush_then_free, free_frame_batch, map_demand_range, read_user_cstring,
    split_huge_range, unmap_user_range, validate_user_read_range, validate_user_write_range,
};
use crate::memory::vma::{MAP_SHARED, USER_TOP, Vma, VmaKind};
use alloc::sync::Arc;
use shared::boot::boot_info::HHDM_BASE;
use shared::memory::address::PAGE_SIZE;
use shared::memory::flags::prot_to_flags;

use super::{readable_prefix, stat_internal, stat_internal_nofollow};

// ── readahead(2) ───────────────────────────────────────────────────────────

/// `readahead(2)` (187): prefetch `[offset, offset+count)` of an open file
/// into the page cache, without changing the file offset and without
/// touching any page table.
///
/// Reuses the demand-fault prefetcher (`filemmap::prefetch_file_range`,
/// which fills the DSO cache only -- the same path `MADV_WILLNEED` uses).
pub(crate) fn sys_readahead(fd: usize, offset: i64, count: usize) -> u64 {
    const O_ACCMODE: u64 = 0o3;
    const O_WRONLY: u64 = 0o1;

    let file = match crate::fs::mount_api::fd_open_file(fd as i32) {
        Ok(f) => f,
        Err(e) => return e,
    };
    let (readable, is_file) = {
        let of = file.lock();
        // ksys_readahead: EBADF unless f_mode has FMODE_READ. An O_PATH
        // handle has f_mode == 0; O_WRONLY has no read mode either.
        let readable = !of.is_path_handle() && (of.flags & O_ACCMODE) != O_WRONLY;
        // ksys_readahead only continues for regular files and block
        // devices whose mapping has a readahead operation; FIFOs,
        // sockets, char devices and directories are EINVAL (man page:
        // "fd does not refer to a file type to which readahead() can be
        // applied"). The DSO prefetcher is a no-op for kinds without a
        // cache id, so this classification is the whole gate.
        let is_file = match &of.vnode {
            VNode::FsNode { node, .. } => !node.is_dir(),
            VNode::InitrdFile { .. } | VNode::BlockFile { .. } | VNode::UsbBlockDevice { .. } => {
                true
            }
            _ => false,
        };
        (readable, is_file)
    };
    if !readable {
        return EBADF;
    }
    // Historical ksys_readahead rejects a negative offset with EINVAL
    // (the 7.3.6 host no longer spells the check out, but a negative
    // offset can only name bytes before the file).
    if offset < 0 {
        return EINVAL;
    }
    if !is_file {
        return EINVAL;
    }
    crate::memory::filemmap::prefetch_file_range(&file, offset as u64, count as u64);
    0
}

// ── remap_file_pages(2) ────────────────────────────────────────────────────

/// `remap_file_pages(2)` (216): create a non-linear file mapping.
///
/// Deprecated since Linux 3.16 and emulated since 4.0 (mm/mmap.c): validate
/// the address range against a `MAP_SHARED` file mapping, then re-map that
/// range `MAP_FIXED|MAP_SHARED|MAP_POPULATE` at the requested page offset of
/// the same file. This implementation does the same at the VMA level: the
/// covered range is replaced by one VMA with the new file offset, its PTEs
/// are torn down and demand placeholders reinstalled, then the range is
/// prefaulted. Read-only w.r.t. the file (only page-table work).
pub(crate) fn sys_remap_file_pages(
    start: u64,
    size: u64,
    prot: u64,
    pgoff: u64,
    flags: u64,
) -> u64 {
    // Linux: `if (prot) return -EINVAL;` -- the emulation derives the
    // protection from the existing VMA, the argument must be 0.
    if prot != 0 {
        return EINVAL;
    }
    let start = start & !(PAGE_SIZE - 1);
    let size = size & !(PAGE_SIZE - 1);
    let end = match start.checked_add(size) {
        Some(end) if end > start => end,
        // `start + size <= start` (zero size or wrap) is EINVAL.
        _ => return EINVAL,
    };
    // Does pgoff wrap? (Linux: pgoff + (size >> PAGE_SHIFT) < pgoff.)
    if pgoff.checked_add(size >> 12).is_none() {
        return EINVAL;
    }
    let file_off = match pgoff.checked_mul(PAGE_SIZE) {
        Some(o) => o,
        None => return EINVAL,
    };
    // Only MAP_NONBLOCK is honoured by Linux, and it only affects how
    // eagerly the populate below reads; the rest of `flags` is ignored.
    let _ = flags;

    // mm-write is outermost (AGENTS.md §1) and excludes every VMA writer,
    // so the snapshot taken below cannot change before it is replaced.
    let mm_arc = with_current_process(|p| p.mm_lock.clone());
    let _mm_guard = mm_arc.write();
    let cr3 = with_current_process(|p| p.cr3);

    // Validate the target exactly like Linux's recheck loop: `start` is in
    // a shared mapping, and every VMA spanning the range is contiguous,
    // backed by the same file and carries identical flags.
    let (vma_prot, vma_flags, new_kind) =
        match with_current_process(|p| -> Result<(u64, u64, VmaKind), u64> {
            let vg = p.mm.vmas.lock();
            let v0 = match vg.find(start) {
                Some(v) => v,
                None => return Err(EINVAL),
            };
            if v0.flags & MAP_SHARED == 0 {
                return Err(EINVAL);
            }
            let mut cur = start;
            while cur < end {
                let v = match vg.vmas.iter().find(|v| v.start <= cur && cur < v.end) {
                    Some(v) => v,
                    None => return Err(EINVAL),
                };
                if v.flags != v0.flags {
                    return Err(EINVAL);
                }
                let same_backing = match (&v.kind, &v0.kind) {
                    (VmaKind::File { file: a, .. }, VmaKind::File { file: b, .. }) => {
                        Arc::ptr_eq(a, b)
                    }
                    (
                        VmaKind::MappedFile { inode: a, .. },
                        VmaKind::MappedFile { inode: b, .. },
                    ) => a == b,
                    _ => false,
                };
                if !same_backing {
                    return Err(EINVAL);
                }
                cur = v.end;
            }
            // mseal: replacing a sealed mapping is EPERM (can_modify_vma).
            if vg.range_sealed(start, end) {
                return Err(EPERM);
            }
            let kind = match &v0.kind {
                VmaKind::File { file, .. } => VmaKind::File {
                    file: file.clone(),
                    offset: file_off,
                },
                VmaKind::MappedFile { inode, .. } => VmaKind::MappedFile {
                    inode: *inode,
                    offset: file_off,
                },
                // The range check above only passes for the two file-backed
                // kinds; anonymous/shared shm mappings have no file identity
                // to remap (Linux's shmem vm_file case is not modelled).
                _ => return Err(EINVAL),
            };
            Ok((v0.prot, v0.flags, kind))
        }) {
            Ok(v) => v,
            Err(e) => return e,
        };

    // Unreachable (the covering VMAs live below USER_TOP), kept so the huge
    // split below can never walk the shared kernel page tables.
    if end > USER_TOP {
        return ENOMEM;
    }
    // MAP_FIXED replaces a user range and the reinstall below is a 4K demand
    // walk: split huge PMDs first, while failure can still leave the VMA
    // table untouched (AGENTS.md §16.14).
    if !split_huge_range(cr3, start, end, HHDM_BASE.0) {
        return ENOMEM;
    }

    if let Err(e) = with_current_process(|p| {
        let mut vg = p.mm.vmas.lock();
        let removed = vg.remove_range(start, end);
        if vg
            .insert(Vma {
                start,
                end,
                prot: vma_prot,
                flags: vma_flags,
                kind: new_kind,
            })
            .is_err()
        {
            // Restore the pieces we just removed: a failed insert must not
            // leave a hole that the old PTEs still point into.
            for v in removed {
                let _ = vg.insert(v);
            }
            vg.validate();
            return Err(ENOMEM);
        }
        vg.validate();
        Ok(())
    }) {
        return e;
    }

    // mm-write already held; flush-before-free so no stale translation
    // outlives the frames (the unmap_user_range contract).
    let to_free = unmap_user_range(start, end, HHDM_BASE.0);
    match current_proc_arc() {
        Some(p) => { let _ = flush_then_free(&p, &to_free); },
        None => free_frame_batch(&to_free),
    }
    let mut alloc = FRAME_ALLOCATOR.lock();
    map_demand_range(cr3, start, end, prot_to_flags(vma_prot), &mut *alloc);
    drop(alloc);
    drop(_mm_guard);
    // MAP_POPULATE is always set by the emulation: prefault the new mapping
    // (errors ignored, as for mmap). Faults take mm-read, hence after the
    // guard above is dropped.
    let _ = validate_user_read_range(start, (end - start) as usize);
    0
}

// ── ustat(2) ──────────────────────────────────────────────────────────────

/// `struct ustat` as x86_64 Linux lays it out (`include/linux/types.h`):
/// `__kernel_daddr_t f_tfree` (int), padding, `unsigned long f_tinode`,
/// `char f_fname[6]`, `char f_fpack[6]` -- 32 bytes, alignment 8.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Ustat {
    pub f_tfree: i32,
    pub __pad: u32,
    pub f_tinode: u64,
    pub f_fname: [u8; 6],
    pub f_fpack: [u8; 6],
}
const _: () = assert!(core::mem::size_of::<Ustat>() == 32);
const _: () = assert!(core::mem::offset_of!(Ustat, f_tinode) == 8);
const _: () = assert!(core::mem::offset_of!(Ustat, f_fname) == 16);
const _: () = assert!(core::mem::offset_of!(Ustat, f_fpack) == 22);

/// `ustat(2)` (136): legacy filesystem statistics by device number.
///
/// Linux (`fs/statfs.c`) resolves `dev` to a mounted superblock first and
/// answers EINVAL when there is none; only a resolved superblock reaches
/// the `ubuf` copy (EFAULT). This VFS has no dev_t-indexed superblock
/// registry -- a `Mount` is (mountpoint, root, fstype) (`fs/mount.rs:66`)
/// and `st_dev` is a per-vnode-kind constant, not an inode device -- so no
/// `dev` can resolve and EINVAL is the truthful answer Linux gives for an
/// unmounted device. Not a stub: there is nothing to fill `ubuf` from.
pub(crate) fn sys_ustat(dev: u32, ubuf: u64) -> u64 {
    let _ = (dev, ubuf);
    EINVAL
}

// ── sysfs(2) ─────────────────────────────────────────────────────────────

/// `sysfs(2)` (139): filesystem type information.
///
/// `option` 1 translates `arg1` (name) to an index, 2 copies the name of
/// index `arg1` to `arg2` (NUL-terminated), 3 returns the number of types
/// (man-pages sysfs(2)). The registry is this kernel's real one:
/// `fs::mount::FILESYSTEMS`, the same list `mount(2)` resolves fstypes
/// against, indexed in registration order.
pub(crate) fn sys_sysfs(option: i32, arg1: u64, arg2: u64) -> u64 {
    match option {
        1 => {
            // fs_index(): getname first (EFAULT), then the search (EINVAL).
            let name = match read_user_cstring(arg1) {
                Some(n) => n,
                None => return EFAULT,
            };
            let fs = crate::fs::mount::FILESYSTEMS.lock();
            for (i, f) in fs.iter().enumerate() {
                if f.name() == name.as_str() {
                    return i as u64;
                }
            }
            EINVAL
        }
        2 => {
            // fs_name(): out-of-range index is EINVAL, then copy_to_user.
            // The index argument is an int in Linux.
            let index = arg1 as u32 as usize;
            let name: &'static str = {
                let fs = crate::fs::mount::FILESYSTEMS.lock();
                match fs.get(index) {
                    Some(f) => f.name(),
                    None => return EINVAL,
                }
            };
            let bytes = name.as_bytes();
            let len = bytes.len() + 1; // include the NUL
            if !validate_user_write_range(arg2, len) {
                return EFAULT;
            }
            // SAFETY: [arg2, arg2+len) was just validated as writable user
            // memory; the source is a NUL-terminated static string slice.
            unsafe {
                core::ptr::copy_nonoverlapping(bytes.as_ptr(), arg2 as *mut u8, bytes.len());
                core::ptr::write_volatile((arg2 + bytes.len() as u64) as *mut u8, 0);
            }
            0
        }
        3 => crate::fs::mount::FILESYSTEMS.lock().len() as u64,
        _ => EINVAL,
    }
}

// ── quotactl(2) / quotactl_fd(2) ──────────────────────────────────────────

/// `quotactl(2)` (179) and `quotactl_fd(2)` (443): disk quota control.
///
/// This kernel has no quota subsystem (no dquot structures, quota inodes or
/// per-superblock quota state), exactly Linux built with CONFIG_QUOTA=n:
/// `kernel/sys_ni.c` routes both numbers to `sys_ni_syscall`, which returns
/// ENOSYS for every argument. Probing clients degrade cleanly on it. Not
/// EINVAL: that would claim the arguments were judged.
pub(crate) fn sys_quotactl(_cmd: u32, _special: u64, _id: i32, _addr: u64) -> u64 {
    ENOSYS
}

/// `quotactl_fd(2)` (443): fd-addressed form of `quotactl(2)`; see
/// [`sys_quotactl`] for why the exact Linux answer is ENOSYS here.
pub(crate) fn sys_quotactl_fd(_fd: u32, _cmd: u32, _id: i32, _addr: u64) -> u64 {
    ENOSYS
}

// ── name_to_handle_at(2) / open_by_handle_at(2) ──────────────────────────

/// Linux `MAX_HANDLE_SZ` (uapi linux/fcntl.h).
const MAX_HANDLE_SZ: u32 = 128;

/// `struct file_handle` header (uapi linux/fcntl.h): the variable
/// `f_handle[]` follows it.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct FileHandle {
    pub handle_bytes: u32,
    pub handle_type: i32,
}
const _: () = assert!(core::mem::size_of::<FileHandle>() == 8);

const AT_SYMLINK_NOFOLLOW: u32 = 0x100;
const AT_SYMLINK_FOLLOW: u32 = 0x400;
const AT_EMPTY_PATH: u32 = 0x1000;
const AT_HANDLE_FID: u32 = 0x200;
const AT_HANDLE_MNT_ID_UNIQUE: u32 = 0x1;
const AT_HANDLE_CONNECTABLE: u32 = 0x2;

/// Linux `ESTALE` (116): the filesystem cannot decode the handle.
const ESTALE: u64 = (-116i64) as u64;

/// Resolve an at-style path argument with Linux's `path_init` checks.
///
/// Returns `Ok(None)` when the target is the fd (or cwd) object itself --
/// the `AT_EMPTY_PATH` empty-path case, which needs no lookup -- and
/// `Ok(Some(canonical path))` for a named target. Errors: EFAULT for the
/// path pointer, ENOENT for an empty path without `empty_ok`, EBADF for a
/// bad dirfd, ENOTDIR when a non-empty relative path is resolved against a
/// non-directory. `null_is_empty` selects the `filename_maybe_null`
/// behaviour (file_getattr/setattr accept a NULL path under AT_EMPTY_PATH);
/// name_to_handle_at uses `filename_uflags`, where NULL is always EFAULT.
fn resolve_at_path(
    dfd: i32,
    path_ptr: u64,
    empty_ok: bool,
    null_is_empty: bool,
) -> Result<Option<alloc::string::String>, u64> {
    let name = if path_ptr == 0 {
        if null_is_empty && empty_ok {
            alloc::string::String::new()
        } else {
            return Err(EFAULT);
        }
    } else {
        match read_user_cstring(path_ptr) {
            Some(n) => n,
            None => return Err(EFAULT),
        }
    };
    if name.is_empty() {
        if !empty_ok {
            return Err(ENOENT);
        }
        if dfd == AT_FDCWD {
            return Ok(None); // the cwd object
        }
        crate::fs::mount_api::fd_vnode_and_path(dfd)?; // EBADF unless open
        return Ok(None);
    }
    // Only a relative path resolves against the dirfd, so only then must it
    // be an open directory (`path_init`: d_can_lookup -> ENOTDIR).
    if dfd >= 0 && !name.starts_with('/') {
        let (vnode, _) = crate::fs::mount_api::fd_vnode_and_path(dfd)?;
        let is_dir = match &vnode {
            VNode::Directory { .. } => true,
            VNode::FsNode { node, .. } => node.is_dir(),
            _ => false,
        };
        if !is_dir {
            return Err(ENOTDIR);
        }
    }
    match crate::fs::mount_api::resolve_at(dfd, &name, false) {
        Ok(p) => Ok(Some(p)),
        Err(e) => Err(e),
    }
}

/// Resolve the path argument of a metadata syscall and prove it names a
/// file. `nofollow` resolves the final component like `lstat` (the
/// default of the handle syscalls), otherwise like `stat`.
///
/// Returns 0 when the target is valid, else the first error Linux's lookup
/// would produce.
fn check_attr_path(
    dfd: i32,
    path_ptr: u64,
    empty_ok: bool,
    nofollow: bool,
    null_is_empty: bool,
) -> u64 {
    let full = match resolve_at_path(dfd, path_ptr, empty_ok, null_is_empty) {
        Ok(Some(p)) => p,
        Ok(None) => return 0, // fd/cwd object: already a valid target
        Err(e) => return e,
    };
    let mut st = Stat::default();
    if nofollow {
        stat_internal_nofollow(&full, &mut st)
    } else {
        stat_internal(&full, &mut st)
    }
}

/// `name_to_handle_at(2)` (303): get an opaque file handle and mount id.
///
/// No filesystem in this kernel implements `export_operations` (the VFS has
/// no `encode_fh`/`fh_to_dentry`, and paths are the only way in:
/// `fs/mod.rs` `lookup_checked`), so after the path resolves Linux's
/// `do_sys_name_to_handle` returns EOPNOTSUPP *before* reading the caller's
/// `file_handle` -- the handle/mnt_id pointers are deliberately not
/// validated on this path (the man page's EFAULT only applies to filesystems
/// that can encode). Bad `flags` is EINVAL first, exactly as Linux checks.
pub(crate) fn sys_name_to_handle_at(
    dfd: i32,
    name_ptr: u64,
    handle_ptr: u64,
    mnt_id_ptr: u64,
    flags: u32,
) -> u64 {
    let _ = (handle_ptr, mnt_id_ptr);
    const FLAGS_VALID: u32 = AT_SYMLINK_FOLLOW
        | AT_EMPTY_PATH
        | AT_HANDLE_FID
        | AT_HANDLE_MNT_ID_UNIQUE
        | AT_HANDLE_CONNECTABLE;
    if flags & !FLAGS_VALID != 0 {
        return EINVAL;
    }
    if flags & AT_HANDLE_CONNECTABLE != 0 && flags & (AT_HANDLE_FID | AT_EMPTY_PATH) != 0 {
        return EINVAL;
    }
    let r = check_attr_path(
        dfd,
        name_ptr,
        flags & AT_EMPTY_PATH != 0,
        flags & AT_SYMLINK_FOLLOW == 0,
        false,
    );
    if r != 0 {
        return r;
    }
    EOPNOTSUPP
}

/// `open_by_handle_at(2)` (304): open a file by a handle from
/// `name_to_handle_at`.
///
/// The validation order mirrors Linux `do_handle_open`/`handle_to_path`:
/// handle header (EFAULT), handle_bytes (EINVAL), handle_type (EINVAL),
/// mount fd (EBADF), capability (EPERM), full handle copy (EFAULT), then
/// decode. No superblock has export operations here, so decoding always
/// fails with ESTALE -- Linux's answer for a handle the filesystem cannot
/// decode.
pub(crate) fn sys_open_by_handle_at(mount_fd: i32, handle_ptr: u64, flags: i32) -> u64 {
    let _ = flags; // only the O_DIRECTORY capability relaxation reads it
    if !validate_user_read_range(handle_ptr, core::mem::size_of::<FileHandle>()) {
        return EFAULT;
    }
    // SAFETY: the 8-byte header was validated readable above.
    let fh = unsafe { core::ptr::read_unaligned(handle_ptr as *const FileHandle) };
    if fh.handle_bytes == 0 || fh.handle_bytes > MAX_HANDLE_SZ {
        return EINVAL;
    }
    // FILEID_USER_FLAGS_MASK 0xffff0000, valid user flags 0x30000
    // (include/linux/exportfs.h); a negative type is EINVAL too.
    let ty = fh.handle_type as u32;
    if fh.handle_type < 0 || (ty & 0xffff_0000) & !0x0003_0000 != 0 {
        return EINVAL;
    }
    // get_path_anchor(): fd must be open (O_PATH allowed); AT_FDCWD is the
    // cwd; any other negative value is EBADF.
    if mount_fd >= 0 {
        if let Err(e) = crate::fs::mount_api::fd_open_file(mount_fd) {
            return e;
        }
    } else if mount_fd != AT_FDCWD {
        return EBADF;
    }
    // may_decode_fh(): without CAP_DAC_READ_SEARCH this is EPERM in every
    // branch (the O_DIRECTORY relaxation still ends in the same capability
    // check in this single-user-namespace model).
    match crate::fs::perm::current_creds() {
        Some(c) if c.cap_effective & crate::fs::perm::CAP_DAC_READ_SEARCH != 0 => {}
        _ => return EPERM,
    }
    // copy_from_user of f_handle[] beyond the header.
    if !validate_user_read_range(handle_ptr + 8, fh.handle_bytes as usize) {
        return EFAULT;
    }
    ESTALE
}

// ── file_getattr(2) / file_setattr(2) ────────────────────────────────────

/// `struct file_attr` (uapi linux/fs.h): versioned variable-size payload of
/// `file_getattr`/`file_setattr`. VER0 is 24 bytes.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct FileAttr {
    pub fa_xflags: u64,
    pub fa_extsize: u32,
    pub fa_nextents: u32,
    pub fa_projid: u32,
    pub fa_cowextsize: u32,
}
const FILE_ATTR_SIZE_VER0: usize = 24;
const _: () = assert!(core::mem::size_of::<FileAttr>() == FILE_ATTR_SIZE_VER0);

/// `fa_xflags` bits a caller may pass to `file_setattr` (7.3.6
/// `__do_sys_file_setattr`: `fa_xflags & ~0x800ffffb` is EINVAL).
const FS_XFLAGS_USER_MASK: u64 = 0x800f_fffb;

/// at_flags accepted by both calls (7.3.6 checks `at_flags & ~0x1100`):
/// AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH.
const FILE_ATTR_AT_FLAGS: u32 = AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH;

/// `file_getattr(2)` (468): query `struct file_attr` for a path.
///
/// Order (7.3.6): at_flags EINVAL -> size (E2BIG above a page, EINVAL below
/// VER0) -> path lookup -> `vfs_fileattr_get`. No inode in this VFS
/// implements `->fileattr_get` (there is no fileattr inode operation at
/// all), so the VFS answer is EOPNOTSUPP; the attr buffer is not touched
/// before that in Linux either (its `copy_to_user` runs after the
/// filesystem call), so it is not validated here.
pub(crate) fn sys_file_getattr(
    dfd: i32,
    filename_ptr: u64,
    _attr_ptr: u64,
    attr_size: usize,
    at_flags: u32,
) -> u64 {
    if at_flags & !FILE_ATTR_AT_FLAGS != 0 {
        return EINVAL;
    }
    if attr_size as u64 > PAGE_SIZE {
        return E2BIG;
    }
    if attr_size < FILE_ATTR_SIZE_VER0 {
        return EINVAL;
    }
    let r = check_attr_path(
        dfd,
        filename_ptr,
        at_flags & AT_EMPTY_PATH != 0,
        at_flags & AT_SYMLINK_NOFOLLOW != 0,
        true,
    );
    if r != 0 {
        return r;
    }
    EOPNOTSUPP
}

/// `file_setattr(2)` (469): set `struct file_attr` on a path.
///
/// Order (7.3.6): at_flags EINVAL -> size (E2BIG/EINVAL) -> `copy_from_user`
/// of VER0 (EFAULT) -> tail must be zero (E2BIG when a newer-ABI byte is set,
/// EFAULT when unreadable) -> xflags mask EINVAL -> path lookup -> write
/// access -> `vfs_fileattr_set`. No inode implements `->fileattr_set`, so
/// the VFS answer here is EOPNOTSUPP.
pub(crate) fn sys_file_setattr(
    dfd: i32,
    filename_ptr: u64,
    attr_ptr: u64,
    attr_size: usize,
    at_flags: u32,
) -> u64 {
    if at_flags & !FILE_ATTR_AT_FLAGS != 0 {
        return EINVAL;
    }
    if attr_size as u64 > PAGE_SIZE {
        return E2BIG;
    }
    if attr_size < FILE_ATTR_SIZE_VER0 {
        return EINVAL;
    }
    // check_zeroed_user() of the tail runs before the VER0 copy in Linux:
    // a non-zero tail means the caller speaks a newer ABI (E2BIG), an
    // unreadable one EFAULT.
    if attr_size > FILE_ATTR_SIZE_VER0 {
        let tail_len = attr_size - FILE_ATTR_SIZE_VER0;
        let readable =
            readable_prefix(attr_ptr + FILE_ATTR_SIZE_VER0 as u64, tail_len).unwrap_or(0);
        if readable > 0 {
            // SAFETY: readable_prefix proved these bytes readable.
            let tail = unsafe {
                core::slice::from_raw_parts(
                    (attr_ptr + FILE_ATTR_SIZE_VER0 as u64) as *const u8,
                    readable,
                )
            };
            if tail.iter().any(|&b| b != 0) {
                return E2BIG;
            }
        }
        if readable < tail_len {
            return EFAULT;
        }
    }
    if !validate_user_read_range(attr_ptr, FILE_ATTR_SIZE_VER0) {
        return EFAULT;
    }
    // SAFETY: [attr_ptr, attr_ptr+24) was validated readable; FileAttr is
    // repr(C) and Copy, read_unaligned tolerates any alignment.
    let fa = unsafe { core::ptr::read_unaligned(attr_ptr as *const FileAttr) };
    if fa.fa_xflags & !FS_XFLAGS_USER_MASK != 0 {
        return EINVAL;
    }
    let r = check_attr_path(
        dfd,
        filename_ptr,
        at_flags & AT_EMPTY_PATH != 0,
        at_flags & AT_SYMLINK_NOFOLLOW != 0,
        true,
    );
    if r != 0 {
        return r;
    }
    // mnt_want_write(path) (EROFS on a read-only mount) has no analogue:
    // this VFS's mounts do not gate writes. vfs_fileattr_set then answers
    // EOPNOTSUPP for every inode here.
    EOPNOTSUPP
}
