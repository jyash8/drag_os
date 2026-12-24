# DragOS vs Linux — Filesystem / VFS / Mount Differences

> Companion to `docs/linux-vs-dragos-compatibility.md`.
> **Reconciled:** 2026-12-21 against `artifacts/linux-gaps/AUDIT.md` and the live tree.
> Current paths live under `crates/kernel/src/syscalls/` and `crates/kernel/src/fs/`
> (replacing pre-refactor `arch/x86_64/syscalls/`).

## Summary

- **0 OPEN** entries remain from the original FS-C1 / FS-H1–H4 / FS-M1–M7 list.
- Post-audit fixes verified directly in the live tree: **FS-H3** (tmpfs timestamps),
  **xattr family** (188–199, 463–466), **mount propagation peer groups**, and
  **`sync_file_range` (277)**.

## Fixed (originally CRITICAL / HIGH / MEDIUM)

### FS-C1. fd access mode never enforced on read/write — **FIXED**
- **Evidence:** `crates/kernel/src/fs/vfs.rs:1743-1751` (read), `:1813-1818` (write).
  `read` on `O_WRONLY` and `write` on `O_RDONLY` return `EBADF`; `O_PATH` has `f_mode == 0`.
- *was: `sys_read`/`sys_write` called `read_at`/`write_at` without checking `FMODE_READ`/`FMODE_WRITE`.*

### FS-H1. `O_CLOEXEC` ignored on `open()`/`openat()` — **FIXED**
- **Evidence:** `crates/kernel/src/syscalls/fsio.rs:1122`, install `:1473-1483`.
  `O_CLOEXEC` is read from `flags` and stored per fd.
- *was: `open_path` pushed `false` into `fd_cloexec`.*

### FS-H2. `access(2)`/`faccessat` ignore mode — **FIXED**
- **Evidence:** `crates/kernel/src/syscalls/fsio.rs:3926-4000`.
  Real DAC check against fsuid creds; `AT_EACCESS`, `AT_EMPTY_PATH`, `AT_SYMLINK_NOFOLLOW` honored.
- *was: `sys_faccessat` discarded `_mode`/`_flags` and checked existence only.*

### FS-H3. Timestamps never maintained — **FIXED** *(post-audit; AUDIT.md listed OPEN)*
- **Evidence:** `crates/kernel/src/syscalls/fsio.rs:3329` (`utimensat` real);
  `crates/kernel/src/fs/tmpfs.rs:119-153,176` (inodes store and initialize `atime`/`mtime`/`ctime`
  on creation, rather than zero-init). Note: tree wins over `AUDIT.md` (which predated the tmpfs
  timestamp update; see `initrd/tmpfs_ts_probe.c`).
- *was: `utimensat` was a no-op and `TmpFsNode` reported zero timestamps.*

### FS-H4. `AT_SYMLINK_NOFOLLOW` (lstat) ignored — **FIXED**
- **Evidence:** `crates/kernel/src/syscalls/fsio/stat.rs:428`.
  `fstatat`/`statx` route to the nofollow lookup variant when `AT_SYMLINK_NOFOLLOW` is set.
- *was: `lstat` followed symlinks and returned the target's stat.*

### FS-M1. `getcwd` drops leading slash after `chroot` — **FIXED**
- **Evidence:** `crates/kernel/src/syscalls/fsio.rs:2487-2525`.
  Root-aware relative path; `ERANGE` checked before `EFAULT`.
- *was: `&cwd[root.len()..]` stripped the leading `/`.*

### FS-M2. Deep symlink loops → `ENOENT` not `ELOOP` — **FIXED**
- **Evidence:** `crates/kernel/src/fs/mod.rs:309`, `crates/kernel/src/syscalls/fsio.rs:923,1377,3298,3538`, `crates/kernel/src/fs/inotify.rs:527`.
  `LookupError::Loop` maps to `ELOOP` across lookup sites.
- *was: depth ≥ 40 returned `LookupError::NotFound` (`ENOENT`).*

### FS-M3. `d_type` wrong for symlinks — **FIXED**
- **Evidence:** `crates/kernel/src/fs/tmpfs.rs:761-774`, `crates/kernel/src/fs/vfs.rs:42-46,218-221`.
  tmpfs reports `DT_LNK`; trait default returns `DT_UNKNOWN` instead of `DT_REG`.
- *was: trait default mapped non-directories to `DT_REG`.*

### FS-M4. tmpfs `st_ino == 0`, `st_nlink` unset — **FIXED**
- **Evidence:** `crates/kernel/src/fs/tmpfs.rs:680-689`.
  `st_ino = cache_id`, `st_nlink` derived from children.
- *was: tmpfs filled neither `st_ino` nor `st_nlink`.*

### FS-M5. `statfs`/`fstatfs` return fabricated constants — **FIXED**
- **Evidence:** `crates/kernel/src/syscalls/fsio/stat.rs:513-531`.
  Geometry pulled from the mount covering the path; fd form falls back to node kind.
- *was: hard-coded `f_blocks`/`f_bfree` constants.*

### FS-M6. `MS_REMOUNT` → `ENOTSUP` — **FIXED**
- **Evidence:** `crates/kernel/src/syscalls/fsio/mount.rs:65`, `crates/kernel/src/fs/mount.rs:584-684`.
  Full and `MS_BIND` remount implemented.
- *was: `sys_mount` rejected `MS_REMOUNT`.*

### FS-M7. `lseek` on fd 0/1/2 → `EBADF` — **FIXED**
- **Evidence:** `crates/kernel/src/syscalls/fsio.rs:1897-1917`.
  Uses the fd table; only `O_PATH` returns `EBADF`.
- *was: `sys_lseek` rejected `fd <= 2`.*

## Post-audit FS fixes (previously missing / open)

- **xattr family (188–199, 463–466) — FIXED** *(post-audit; AUDIT.md listed OPEN)*:
  dispatched at `crates/kernel/src/syscalls/mod.rs:1481-1492,1650-1653`.
- **Mount propagation peer groups (`MS_SHARED`/`MS_SLAVE`/`MS_PRIVATE`) — FIXED / wired**
  *(post-audit; AUDIT.md listed OPEN)*: `crates/kernel/src/fs/mount.rs:47-49,158-260,323`
  (note: flat table keeps `propagate_from = 0`).
- **`sync_file_range` (277) — FIXED** *(post-audit; AUDIT.md listed OPEN ENOSYS stub)*:
  `crates/kernel/src/syscalls/misc.rs:3768`, dispatched at `crates/kernel/src/syscalls/mod.rs:1584`.
- **vfat directory listing — FIXED**: `crates/kernel/src/fs/vfat.rs:2098-2125`
  parses the directory image (no longer an empty shim).

## Deliberate divergences

- **Flat mount table `propagate_from = 0`** (`crates/kernel/src/fs/mount.rs:257`):
  peer groups and master ids are tracked, while `propagate_from` stays `0` because
  DragOS uses a flat mount table rather than a full tree walk.

## Verified-correct

- **File offset shared across dup/dup2/fork**: dup clones the `Arc` to the same `OpenFile`, matching Linux OFD semantics.
- `O_APPEND` sets cursor to EOF before each write (non-atomic but correct for a single writer).
- `O_TRUNC`/`O_EXCL`/`O_CREAT`/`O_DIRECTORY` handled; `O_TRUNC` counts as write intent; `O_TRUNC` on a device is a no-op.
- Per-component `x` traversal check, sticky-bit protection, owner/group/other classification (`perm.rs`).
- `pread64`/`pwrite64` ignore `O_APPEND` (like Linux).
- **Mount namespace**: bind mounts, `pivot_root(".", ".")` stacking + `umount2(MNT_DETACH)`, longest-match/last-wins resolution.
