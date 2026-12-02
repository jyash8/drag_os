# DragOS vs Linux — Cross-Kernel Compatibility Report

> **Status:** Consolidated audit of the DragOS kernel against Linux v6.12/v6.13 semantics.
> **Audience:** anyone fixing desktop-app compatibility (Mesa, foot, mywima, dbus, Wayland, bubblewrap, glibc).
> **Scope:** only deviations likely to cause real problems running desktop apps; verified-correct areas are noted at the end.
> **Date:** 2026-12-01.

## Severity legend

| Level | Meaning |
|-------|---------|
| CRITICAL | crashes, silent corruption, deadlocks, permission bypass in ordinary desktop use |
| HIGH | app failures or hangs that a normal desktop session will hit |
| MEDIUM | edge-case or app-specific failures (mostly works) |
| LOW | cosmetic / rare / behavioral-only |

---

## CRITICAL

| # | Finding | Subsystem | Kernel ref | Linux ref |
|---|---------|-----------|------------|-----------|
| C1 | **Shared futexes never wake across processes.** `wake_futex_waiters` matches waiters by `pid == caller_pid`; `FUTEX_WAIT` in process A is never matched by `FUTEX_WAKE` from process B → waiter sleeps forever. Breaks every `MAP_SHARED` pthread mutex/condvar and shared-memory sync (DBus/Wayland/X). Intra-process works, which is why the test suite passes. | Signals/Threads | `crates/kernel/src/tasks/wait.rs` (228–269), `misc.rs` (158–206) | `ipc/futex.c` (`futex_wake` matches by futex word + key hash, not pid; `FUTEX_PRIVATE` only selects a hash bucket) |
| C2 | **The fd's open access mode (O_RDONLY/O_WRONLY/O_RDWR) is never enforced on read/write.** `sys_read`/`sys_write` call `OpenFile::read_file/write_file` directly; FsNode path never checks `FMODE_READ`/`FMODE_WRITE`. A write to an fd opened O_RDONLY succeeds; a read from O_WRONLY returns file data. Contradicts the invariant documented in `perm.rs`. | FS | `crates/kernel/src/arch/x86_64/syscalls/fsio.rs` (114–200), `crates/kernel/src/fs/vfs.rs` | `fs/read_write.c` (`vfs_read`/`vfs_write`: `if (unlikely(!(file->f_mode & FMODE_READ))) return -EBADF`) |
| C3 | **`DRM_IOCTL_MODE_OBJ_SETPROPERTY` missing.** No general set-property ioctl; the atomic handler parses property arrays but has no validation/apply infrastructure, so driver-specific properties (damage clips, etc.) silently no-op. | DRM ioctl | `crates/kernel/src/drivers/drm/mod.rs` (dispatch table) | `drivers/gpu/drm/drm_ioctl.c` (`drm_mode_obj_set_property_ioctl`) |
| C4 | **PRIME cross-process buffer sharing broken.** `handle_prime_handle_to_fd` creates a synthetic internal `VNode::DmaBuf`, **not** a real `dma_buf` file; it cannot be `sendmsg`/`SCM_RIGHTS`'d to another process (the receiving process's fd table has no entry). Multi-process Wayland buffer sharing, seatd, and sandboxing fail. | GEM | `crates/kernel/src/drivers/drm/mod.rs` (`handle_prime_handle_to_fd`) | `drivers/gpu/drm/drm_prime.c` (`drm_prime_fd_create` makes a real file with `dma_buf_ops`, refcount, attach/detach) |
| C5 | **`SO_REUSEADDR` is a no-op.** `sys_setsockopt(SO_REUSEADDR)` returns success but never enables port reuse on the smoltcp TCP socket → cannot rebind a port after close. Breaks dropbear/SSH restart, web servers. | Network | `crates/kernel/src/arch/x86_64/syscalls/net.rs` (2370–2372) | `net/ipv4/af_inet.c` (sets `sk->sk_reuse`) |

---

## HIGH

### Filesystem

| # | Finding | Kernel ref | Linux ref |
|---|---------|------------|-----------|
| H1 | **`O_CLOEXEC` ignored on `open()`/`openat()`.** The fd is allocated with `fd_cloexec.push(false)` and the bit is never read from `flags`; only `dup3` and socket creation honor it. glibc opens nearly everything with O_CLOEXEC, so every fd leaks across `execve` — leaking `/dev` nodes, locks, pipes; keeps mounts busy (`EBUSY` on umount); reopens sensitive files in dropped-privilege children. | `fsio.rs` (237–390) | `fs/open.c` (O_CLOEXEC honored in `do_sys_open`) |
| H2 | **`access(2)`/`faccessat` return success for any existing path regardless of mode.** `_mode`/`_flags` are discarded; only existence is checked. `access(W_OK)` on a read-only file, `access(X_OK)` on a non-executable file all succeed. Breaks `test -w`, installers, editor autosave probes. | `fsio.rs` (1486) | `fs/open.c` (`do_faccessat` → `generic_permission`) |
| H3 | **Timestamps are essentially never maintained.** `utimensat` is a no-op; tmpfs/VFS write/create/truncate never bump mtime/ctime; stat returns zeros. Breaks `make`/ninja rebuild decisions, `cp -p`, tar/git mtime preservation, file managers. | `fsio.rs` (1292), `fs/tmpfs.rs`, `fs/vfs.rs` | `fs/inode.c`, `fs/attr.c` |
| H4 | **`AT_SYMLINK_NOFOLLOW` (lstat) is not honored.** `fstatat`/`statx` accept the flag but call `lookup` which follows symlinks, so `lstat` returns the target's stat. Breaks `ls -l` arrow markers, `find -type l`, `git status` on linked worktrees. | `fsio.rs` (`sys_fstatat`) | `fs/stat.c` (`do_fstatat` honors AT_SYMLINK_NOFOLLOW) |

### Signals / Threads

| # | Finding | Kernel ref | Linux ref |
|---|---------|------------|-----------|
| H5 | **`kill(pid <= 0)` silently no-ops.** `kill(-pgid)`, `kill(0)`, `kill(-1)` all do nothing. Terminal job control (`kill -STOP -pgid`, `kill -TERM -pgid`) is a dead end even though `setpgid`/`tcsetpgrp` exist. | `proc.rs` (959–961) | `kernel/signal.c` (`kill_something_info`: group, caller's group, all) |
| H6 | **`SA_RESTART` is defined but never implemented.** poll/select/epoll_wait return `EINTR` on any pending signal regardless of the flag; other blocking syscalls' EINTR behavior is ad hoc. Programs relying on transparent restart of `read()`/`poll()` get `EINTR`; programs expecting EINTR may not get it. | `abi.rs` (6), `poll.rs` (266–279), `epoll.rs` (786–793) | `kernel/signal.c` + `arch/x86/kernel/signal.c` (per-flag restart) |

### DRM / Network

| # | Finding | Kernel ref | Linux ref |
|---|---------|------------|-----------|
| H7 | **Atomic `TEST_ONLY`/commit perform no validation.** `handle_atomic_commit` returns 0 for TEST_ONLY and commits without the equivalent of `drm_atomic_helper_check()` — no CRTC/plane bounds, format, connector binding, or mode-clock validation. Invalid state is committed silently → host rejects → garbage/black display. | `crates/kernel/src/drivers/drm/mod.rs` (1570–1766) | `drivers/gpu/drm/drm_atomic.c` (`drm_atomic_helper_check`) |
| H8 | **Missing `DRM_IOCTL_MODE_GETFB2`/`GETFB`/`CLOSEFB`.** Modern Mesa/Wayland compositors expect GETFB2 with modifiers and CLOSEFB for flicker-free multi-process handoff. | `mod.rs` dispatch | `drm_mode_getfb2_ioctl`, `drm_mode_closefb_ioctl` |
| H9 | **Page flip to `fb_id == 0` returns `ENOENT` instead of blanking.** `handle_page_flip` has no disable path; `handle_set_crtc` does. Compositor teardown leaves stale frame on screen. | `mod.rs` (2809) | `drm_mode_page_flip_ioctl` |
| H10 | **No netlink multicast group subscription.** No `NETLINK_ADD_MEMBERSHIP`/`DROP_MEMBERSHIP`; relies on a shared global `UEVENT_QUEUE` broadcast workaround → fragile/racy hotplug for seatd/libinput. | `net.rs` (114) | `net/netlink/af_netlink.c` |
| H11 | **No generic `GEM_CREATE` path; `gem_close` not called on fd release.** The `drm_release`/`drm_gem_release` hook is missing, so 2D buffers leak on process exit and generic-GEM clients fail. | `mod.rs` (`handle_gem_close`) | `drivers/gpu/drm/drm_gem.c` (`drm_gem_release`) |

---

## MEDIUM

| Finding | Subsystem | Note |
|---------|-----------|------|
| `SA_RESTART` label unused; EINTR inconsistent | Signals | glibc's EINTR retry loops mask much of this |
| `sigaltstack` stored but never used for delivery | Signals | crash handlers run on the overflowing stack instead of the alt stack |
| `sa_restorer == 0` → signal never delivered | Signals | glibc always sets one, so the common case works; minimal runtimes/seccomp-filtered binaries break |
| `clock_nanosleep` ignores `clockid` and `TIMER_ABSTIME` | Signals | absolute sleep becomes relative; event loops wake far too late |
| Real-time signals (33–64) unsupported | Signals | `sigactions: [SigAction; 32]`, `sigmask: u64`; user RT signals unusable |
| `sigcontext`/sigframe omit `uc_fpstate` and `__reserved1[8]` | Signals | handlers inspecting fpstate see NULL |
| `getcwd` drops leading `/` after `chroot` | FS | bash reports "getcwd: cannot access parent directories" inside a chroot |
| Deep symlink loops → `ENOENT` not `ELOOP` | FS | tools that special-case ELOOP mis-detect |
| `d_type` wrong for symlinks (`DT_REG` not `DT_LNK`) | FS | breaks `find -type l`, directory-type scanners |
| tmpfs `st_ino == 0`, `st_nlink` unset | FS | breaks identity/hardlink detection on `/run`, `/tmp` |
| `statfs`/`fstatfs` return fabricated constant values | FS | apps get misleading free-space numbers |
| `MS_REMOUNT` → `ENOTSUP` | FS | systemd-style remount, sandbox flows fail |
| `lseek` on fd 0/1/2 → `EBADF` | FS | dup2'ing a real file onto stdio then lseek fails |
| Missing `WAIT_VBLANK`, `CURSOR2` (hotspot), `SYNCOBJ_*` timeline/transfer/query | DRM ioctl | vblank-synced apps, hotspot-aware cursors, timeline syncobj workflows |
| `DRM_CAP_TIMESTAMP_MONOTONIC`/`VBLANK_HIGH_CRTC` misreported | DRM ioctl | clients get realtime timestamps; minor |
| TCP `shutdown(SHUT_WR)` closes whole socket, drops RX buffer | Network | SSH/web servers lose pending input after half-close |
| `bind()` lazy until `listen()`; port not released on close | Network | rebind after close may fail |
| No cursor plane via universal plane API | GEM | legacy `MODE_CURSOR` works; Wayland compositors using universal planes see no cursor |
| `set_plane` no format/bounds validation; no damage-clip property | DRM | malformed plane updates pass through undefined behavior |
| Fence cascade single-context monotonic only | GEM | cross-context dependencies unresolved |
| Synchronous `submit_3d` with interrupts masked → stutter | GEM | kernel can't preempt during long renders |
| `SCM_RIGHTS` passes clones, not OFD shares | Network | lseek/fcntl(F_SETFL) not shared across the two fds |
| `close_range(CLOSE_RANGE_CLOEXEC)` unsupported | Network/FS | bubblewrap `--share-net` path |
| virtio completion is CPU-spin poll (up to 100M iterations) vs interrupt-driven | Virtio | CPU burn; compounds the synchronous-submit stutter |
| `CLOCK_MONOTONIC` 1ms granularity; `CLOCK_PROCESS_CPUTIME_ID` unsupported | Signals/Time | coarse timers |
| Futex bitset (`val3`) not honored for `WAIT_BITSET`/`WAKE_BITSET` | Signals | edge case |
| No core dumps on fatal signals | Signals | death codes correct (128+sig); no core file |
| Round-robin timer-tick scheduling instead of CFS | Signals/Threads | no timeslice/quantum/virtual runtime; CPU-bound thread runs until 1ms tick |
| File-backed `mmap` via `MAP_FILE` not handled by generic `sys_mmap` | MM | handled by separate dispatch arm; `MAP_SHARED` vs `MAP_PRIVATE` COW distinction not at generic layer |
| `mprotect` lacks COW for private mappings becoming writable | MM | unconditionally sets protection; no copy-on-write on `PROT_WRITE` shared write |
| No automatic stack growth past initial VMA | MM | deep recursion/large stack frames fault SIGSEGV instead of expanding |
| `madvise` body not fully verified (`MADV_DONTNEED`/`MADV_FREE`/`MADV_WILLNEED`) | MM | suboptimal memory-pressure behavior in browsers/DBs |

---

## Verified-correct (no action needed)

- **sigset_t layout** (u64 matches glibc's 8-byte `_NSIG/8`), `CLONE_THREAD`/tgid model, `pthread_join` via `CLONE_CHILD_CLEARTID` + futex wake, signal frame register order, default death codes, `swapgs` on all user-mode interrupt entry/exit.
- **File offset shared across dup/fork** (OFD semantics); `O_APPEND`, `O_TRUNC`/`O_EXCL`/`O_CREAT`/`O_DIRECTORY`; `pread64`/`pwrite64` ignoring `O_APPEND`.
- **Per-component `x` traversal check, sticky-bit protection, owner/group/other classification** (`perm.rs`).
- **Mount namespace**: bind mounts, `pivot_root(".", ".")` stacking + `umount2(MNT_DETACH)`, longest-match/last-wins resolution (the most Linux-faithful part).
- **DRM ioctl number encoding** (full 32-bit `_IOC` via `drm-uapi`, pinned).
- **Virtio**: ring layout and memory barriers match Linux; feature negotiation via the unit-tested `negotiate()` (masks to what the device truly offers).

---

## Recommended fix order (practical impact)

1. **C1** — shared-futex pid matching (`tasks/wait.rs`) — likely real hang.
2. **C2** — fd access-mode enforcement (`fsio.rs`/`vfs.rs`) — permission/integrity.
3. **H1** — `O_CLOEXEC` on `open()` — breaks exec/umount.
4. **H5** — `kill(-pgid)` group kill — job control.
5. **H2** — real `access(2)` permission checks.
6. **C4/C5** — PRIME real dma-buf + `SO_REUSEADDR`.

---

## Related documents

- `docs/linux-vs-dragos-drm-kms.md` — DRM ioctl dispatch + KMS mode-setting detail.
- `docs/linux-vs-dragos-fs.md` — VFS/mount/permission detail.
- `docs/linux-vs-dragos-signals-threads.md` — signals/threads/futex detail.
- `docs/linux-vs-dragos-network.md` — UNIX/netlink/TCP detail.
- `docs/linux-vs-dragos-virtio.md` — Virtio/PCI transport detail.
- `docs/linux-vs-dragos-syscalls.md` — syscall table completeness audit.
- `docs/linux-vs-dragos-mm.md` — memory management / faults / mprotect detail.
- `docs/virgl-vs-linux.md` — existing virgl/virtio-gpu handoff notes.
