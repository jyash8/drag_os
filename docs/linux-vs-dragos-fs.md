# DragOS vs Linux — Filesystem / VFS / Mount Differences

> Companion to `docs/linux-vs-dragos-compatibility.md`.

## CRITICAL

### FS-C1. fd access mode never enforced on read/write
`sys_read`/`sys_write` (`fsio.rs` 114–200) call `OpenFile::read_file/write_file` directly. Neither checks whether the fd was opened for that direction. In `vfs.rs`, the FsNode path calls `node.read_at/write_at` unconditionally. So:
- a write to an fd opened O_RDONLY succeeds (modifying a file the caller failed the write check for at open time);
- a read from an fd opened O_WRONLY returns file data.

Linux: `fs/read_write.c` — `if (unlikely(!(file->f_mode & FMODE_READ))) return -EBADF;` (and `FMODE_WRITE`).

> Note: `perm.rs` documents the invariant "a write to an fd opened O_RDONLY is refused by the fd's own mode" — documented but **not implemented**.

## HIGH

### FS-H1. O_CLOEXEC ignored on open()/openat()
`open_path` (`fsio.rs` 237–390) allocates the fd with `fd_cloexec.push(false)` and never reads the O_CLOEXEC bit (0o2000000) from `flags`. Only `dup3` and socket creation honor it. glibc opens nearly everything with O_CLOEXEC (default since 2.27), so every fd leaks across `execve`: inherited fd keeps a `/dev` node, lock, or pipe open in the child; keeps a mount busy (EBUSY on `umount2`); reopens a sensitive file in a dropped-privilege child.

### FS-H2. access(2)/faccessat ignore mode
`sys_faccessat` (`fsio.rs` 1486) discards `_mode`/`_flags` and returns 0 whenever lookup finds the path. `access(W_OK)` on read-only, `access(X_OK)` on non-executable all succeed. Linux does the real DAC check (`do_faccessat` → `generic_permission`).

### FS-H3. Timestamps never maintained
- `sys_utimensat` (fsio.rs 1292) is a no-op returning 0.
- `TmpFsNode::write_at`/`truncate`/`create` and the VFS write path never bump mtime/ctime.
- `TmpFsNode::stat` returns zero times; only mode/uid/gid/size filled.

Result: every file reports mtime 0 (or stale on-disk times). Breaks `make`/ninja/`cp -p`/tar/git mtime preservation, file managers.

### FS-H4. AT_SYMLINK_NOFOLLOW (lstat) ignored
`sys_fstatat`/`sys_statx` accept the flag but call `stat_internal`/`lookup`, which follow symlinks. `lstat` on a symlink returns the target's stat. Breaks `ls -l` arrow/symlink markers, `find -type l`, `git status` on linked worktrees.

## MEDIUM

### FS-M1. getcwd drops leading slash after chroot
`sys_getcwd` (fsio.rs 887) returns `&cwd[root.len()..]`; for root `/newroot` and cwd `/newroot/home` it returns `"home"` instead of `"/home"`. This is the "getcwd: cannot access parent directories" failure bash reports inside a chroot.

### FS-M2. Deep symlink loops → ENOENT not ELOOP
Both mount-path and legacy walks map depth≥40 to `LookupError::NotFound` → ENOENT (`fs/mod.rs` 313, 645). Linux returns ELOOP.

### FS-M3. d_type wrong for symlinks
`FileNode::list_dir_types` default (vfs.rs 49) maps "not a directory" → DT_REG, so symlinks report DT_REG, never DT_LNK. tmpfs uses the default, so this hits `/run`/`/tmp`.

### FS-M4. tmpfs st_ino == 0, st_nlink unset
`TmpFsNode::stat` fills neither inode nor link count. All tmpfs files report inode 0; hardlink/identity detection on `(st_dev, st_ino)` breaks.

### FS-M5. statfs/fstatfs return fabricated constants
`fsio/stat.rs` hard-codes f_blocks=1M, f_bfree=512K, etc., ignoring the actual mount. Free-space computations are wrong.

### FS-M6. MS_REMOUNT → ENOTSUP
`sys_mount` (fsio/mount.rs 72) rejects remount. systemd-style `mount -o remount,ro /` and sandbox setups use it. Bind/pivot_root flows are fine.

### FS-M7. lseek on fd 0/1/2 → EBADF
`sys_lseek` (fsio.rs 497) only handles fd > 2. Linux's lseek on a regular file dup2'd onto fd 0 works.

## Verified-correct

- **File offset shared across dup/dup2/fork**: dup clones the Arc to the same `OpenFile`, so `cursor` lives in one place — matches Linux OFD semantics.
- `O_APPEND` sets cursor to EOF before each write (non-atomic but correct for a single writer).
- `O_TRUNC`/`O_EXCL`/`O_CREAT`/`O_DIRECTORY` handled; `O_TRUNC` counts as write intent for the access check; O_TRUNC on a device is a no-op (Linux-correct).
- Per-component `x` traversal check, sticky-bit protection, owner/group/other classification (`perm.rs`).
- `pread64`/`pwrite64` ignore O_APPEND (like Linux).
- **Mount namespace** is the most Linux-faithful part: bind mounts, `pivot_root(".", ".")` stacking + `umount2(MNT_DETACH)`, longest-match/last-wins mount resolution.
