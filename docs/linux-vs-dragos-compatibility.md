# DragOS vs Linux — Cross-Kernel Compatibility Report

> **Status:** Reconciled 2026-12-21 against `artifacts/linux-gaps/AUDIT.md` and the live tree.
> **Audience:** anyone fixing desktop-app compatibility (Mesa, foot, mywima, dbus, Wayland, bubblewrap, glibc).
> **Scope:** deviations likely to affect desktop apps, verified directly against current kernel source
> (`crates/kernel/src/syscalls/`, `tasks/`, `fs/`, `memory/`, `drivers/drm/`).

## Summary

- **CRITICAL (C1–C5):** 5 FIXED, **0 OPEN**.
- **HIGH (H1–H11):** 11 FIXED (including post-audit **H3** tmpfs timestamps and **H9** `page_flip(fb_id=0)`), **0 OPEN**.
- **MEDIUM:** 24 FIXED / partial, **4 OPEN** (`DRM_CAP_*` remaining caps, universal-plane cursor, `set_plane` validation/damage clip, synchronous `submit_3d`/virtio poll), **1 IN PROGRESS** (global fence cascade), **1 OPEN (low)** (generic `sys_mmap` rejects non-anonymous flags).

---

## CRITICAL (all FIXED)

| # | Finding | Status | Evidence (file:line) | History |
|---|---------|--------|----------------------|---------|
| C1 | Shared futexes never wake across processes | **FIXED** | `tasks/wait.rs:989` | *was: pid gate applied to all futexes.* Residual: matches by `uaddr`, not `(inode, offset)`. |
| C2 | fd open access mode not enforced on read/write | **FIXED** | `fs/vfs.rs:1743-1751` (read), `:1813-1818` (write) | *was: unchecked `read_at`/`write_at`.* |
| C3 | `DRM_IOCTL_MODE_OBJ_SETPROPERTY` missing | **FIXED** | `drivers/drm/mod.rs:1139,1367` | *was: unimplemented.* |
| C4 | PRIME cross-process buffer sharing broken | **FIXED** | `drivers/drm/types.rs:319` (`DmaBufFile`), `syscalls/net.rs:5192,5810` | *was: synthetic `VNode::DmaBuf` not transferable.* |
| C5 | `SO_REUSEADDR` is a no-op | **FIXED** | `syscalls/net.rs:6641-6649`, `:407-416`, `:468` | *was: returned 0 without storing flag.* |

---

## HIGH (all FIXED)

| # | Finding | Status | Evidence (file:line) | History |
|---|---------|--------|----------------------|---------|
| H1 | `O_CLOEXEC` ignored on `open()`/`openat()` | **FIXED** | `syscalls/fsio.rs:1122,1473-1483` | *was: pushed `false` into `fd_cloexec`.* |
| H2 | `access(2)`/`faccessat` ignore mode | **FIXED** | `syscalls/fsio.rs:3926-4000` | *was: existence-only check.* |
| H3 | Timestamps never maintained | **FIXED** *(post-audit; AUDIT.md listed OPEN)* | `syscalls/fsio.rs:3329`, `fs/tmpfs.rs:119-153,176` | *was: no-op `utimensat` and zero tmpfs times.* |
| H4 | `AT_SYMLINK_NOFOLLOW` not honored | **FIXED** | `syscalls/fsio/stat.rs:428` | *was: `lstat` followed symlinks.* |
| H5 | `kill(pid <= 0)` silently no-ops | **FIXED** | `syscalls/proc.rs:2390-2440` | *was: returned 0 for `pid <= 0`.* |
| H6 | `SA_RESTART` never implemented | **FIXED** | `tasks/signal.rs:508-536`, `syscalls/mod.rs:1716` | *was: unused constant.* |
| H7 | Atomic `TEST_ONLY`/commit perform no validation | **FIXED (residual)** | `drivers/drm/mod.rs:2364-2445` | *was: unvalidated commit.* Residual: no plane-format or mode-clock check. |
| H8 | Missing `MODE_GETFB2`/`GETFB`/`CLOSEFB` | **FIXED** | `drivers/drm/mod.rs:1148-1152` | *was: missing from dispatch.* |
| H9 | Page flip to `fb_id == 0` → `ENOENT` | **FIXED** *(post-audit; AUDIT.md listed OPEN)* | `drivers/drm/mod.rs:5054-5079` | *was: fell through to fb lookup.* |
| H10 | No netlink multicast group subscription | **FIXED** | `syscalls/net.rs:6578-6612` | *was: global `UEVENT_QUEUE` only.* |
| H11 | No generic `GEM_CREATE` / exit cleanup | **FIXED** | `drivers/drm/mod.rs:5609,5687,6875`, `tasks.rs:2503` | *was: no `GEM_CREATE` or `drm_gem_release`.* |

---

## MEDIUM

| Finding | Subsystem | Status | Evidence (file:line) / Note |
|---------|-----------|--------|-----------------------------|
| `sigaltstack` stored but never used | Signals | **FIXED** | `tasks.rs:3889-3964` |
| `sa_restorer == 0` → signal never delivered | Signals | **FIXED** | `tasks.rs:3987-4015` (synthesized restorer) |
| `clock_nanosleep` ignores `clockid`/`TIMER_ABSTIME` | Signals | **FIXED** | `syscalls/time.rs:690-722` |
| Real-time signals (33–64) unsupported | Signals | **FIXED** | `tasks.rs:580-584` (`NSIG = 64`) |
| `sigcontext` omits `uc_fpstate`/`__reserved1[8]` | Signals | **FIXED** | `tasks.rs:4100-4129`, `syscalls/sig.rs:155-180`, `arch/x86_64/abi.rs:54-83` |
| `getcwd` drops leading `/` after `chroot` | FS | **FIXED** | `syscalls/fsio.rs:2487-2525` |
| Deep symlink loops → `ENOENT` not `ELOOP` | FS | **FIXED** | `fs/mod.rs:309`, `syscalls/fsio.rs:923,1377,3298,3538`, `fs/inotify.rs:527` |
| `d_type` wrong for symlinks | FS | **FIXED** | `fs/tmpfs.rs:761-774`, `fs/vfs.rs:42-46,218-221` |
| tmpfs `st_ino == 0`, `st_nlink` unset | FS | **FIXED** | `fs/tmpfs.rs:680-689` |
| `statfs`/`fstatfs` fabricated | FS | **FIXED** | `syscalls/fsio/stat.rs:513-531` |
| `MS_REMOUNT` → `ENOTSUP` | FS | **FIXED** | `syscalls/fsio/mount.rs:65`, `fs/mount.rs:584-684` |
| `lseek` on fd 0/1/2 → `EBADF` | FS | **FIXED** | `syscalls/fsio.rs:1897-1917` |
| Missing `WAIT_VBLANK`/`CURSOR2`/`SYNCOBJ_*` timeline | DRM ioctl | **FIXED** | `drivers/drm/mod.rs:1156,1189-1196`, `drivers/drm/virtgpu.rs:3957` (non-blocking `WAIT_VBLANK`) |
| `DRM_CAP_TIMESTAMP_MONOTONIC`/`VBLANK_HIGH_CRTC` wrong | DRM ioctl | **FIXED (partial)** *(post-audit)* | `drivers/drm/mod.rs:3797` (`VBLANK_HIGH_CRTC => 1`), `:3805` (`TIMESTAMP_MONOTONIC => 1`), `:3810` (`CURSOR_WIDTH`); `ASYNC_PAGE_FLIP`/`ADDFB2_MODIFIERS`/`PAGE_FLIP_TARGET` report `0` (`:3808,3814,3816`) |
| TCP `shutdown(SHUT_WR)` closes whole socket | Network | **FIXED** | `syscalls/net.rs:6745-6785` |
| `bind()` lazy until `listen()`; port not released | Network | **FIXED** | `syscalls/net.rs:406-410,468-521,1774-1802` |
| No cursor plane via universal plane API | GEM | **OPEN** | `drivers/drm/mod.rs:1899-2073` (legacy `MODE_CURSOR`/`CURSOR2` drive cursor) |
| `set_plane` no format/bounds validation; no damage-clip | DRM | **OPEN** | `drivers/drm/mod.rs:1899-2073` |
| Fence cascade single-context monotonic only | GEM | **IN PROGRESS** | `drivers/drm/sync_file.rs`, `syncobj.rs`, `virtgpu_submit.rs:185-218` |
| Synchronous `submit_3d` with IRQs masked | GEM | **OPEN** | `drivers/virtio/gpu.rs:2995-3002` (`SUBMIT_SPIN_BUDGET = 300_000_000`) |
| `SCM_RIGHTS` passes clones, not OFD shares | Network | **FIXED** | `syscalls/net.rs:5192,5810` |
| `close_range(CLOSE_RANGE_CLOEXEC)` unsupported | Network/FS | **FIXED** | `syscalls/fsio.rs:4154-4178` |
| virtio completion is CPU-spin poll | Virtio | **OPEN** | `drivers/virtio/gpu.rs:2995-3002` |
| `CLOCK_MONOTONIC` 1ms; CPU-time clocks unsupported | Signals/Time | **FIXED** | `time.rs:244-449`, `syscalls/time.rs:70-100` |
| Futex bitset (`val3`) not honored | Signals | **FIXED** | `syscalls/misc.rs:931,975`, `tasks/wait.rs:962` |
| No core dumps on fatal signals | Signals | **FIXED** | `tasks/signal.rs:1041-1399` (`try_core_dump`) |
| Round-robin instead of CFS | Signals/Threads | **FIXED** | `sched.rs:560-572`, `sched_rq.rs:7,170-180` |
| File-backed `mmap` not in generic `sys_mmap` | MM | **OPEN (low)** | `syscalls/mem.rs:72-74`; dedicated arm handles `MAP_SHARED`/`MAP_PRIVATE` (`memory/filemmap.rs:698-729`) |
| `mprotect` lacks COW for private mappings | MM | **FIXED** | `syscalls/mem.rs:348-520` |
| No automatic stack growth | MM | **FIXED** | `memory/space.rs:3992,4205` (`stack_demand_fault`) |
| `madvise` not fully verified | MM | **FIXED (partial)** | `syscalls/mem.rs:1273-1350` (`DONTNEED`/`_LOCKED` real; hints validated) |

---

## Post-audit fixes landed after `AUDIT.md`

- **`PTRACE_SINGLESTEP` (`#DB`/TF)** — `syscalls/misc.rs:3268,3322,3436-3464`, `interrupts.rs:266-287,478-496`.
- **xattr family (188–199, 463–466)** — `syscalls/mod.rs:1481-1492,1650-1653`.
- **POSIX `mq_*` (240–245)** — `ipc/mqueue.rs:585,689,718,806,895,943`.
- **`sync_file_range` (277)** — `syscalls/misc.rs:3768`, `syscalls/mod.rs:1584`.
- **`restart_syscall` (219)** — `syscalls/mod.rs:1466` (`restart_block_take`).
- **Mount propagation peer groups** — `fs/mount.rs:47-49,158-260,323`.
- **DRM `MODE_SETPROPERTY` / `MODE_GETGAMMA` / `MODE_SETGAMMA`** — `drivers/drm/mod.rs:1351,1361-1362,4011,4052`.
- **V2 in-place `0xFE` TLB shootdown service** — `smp.rs:4434,4522`, `interrupts.rs:1113`.
- **PML4-key deferred `FILE_CACHE` put ABA fix** — `memory/space.rs:861,888-899,5409-5413`.
- **Diag frame poison quarantine** — `memory/frame.rs:1970-1985,2134`.

---

## Deliberate divergences

- **`rseq` (334)** returns `ENOSYS` (`syscalls/mod.rs:1696`), matching Linux `CONFIG_RSEQ=n`.
- **No swap (`swapon`/`swapoff`), no `kexec_*`, no MPK (`pkey_*`), no CET (`map_shadow_stack`)**, and **no NUMA subsystem**.
- **aarch64 port** (`arch/aarch64/mod.rs:128-331`) is deferred by project decision (scaffold only; not part of the x86-64 ABI).
- **Single virtio-gpu output**, no IOMMU, self-describing `DmaBufFile` instead of `sg_table`.

## Verified-correct (no action needed)

- **sigset_t layout**, `CLONE_THREAD`/tgid model, `pthread_join` via `CLONE_CHILD_CLEARTID` + futex wake, signal frame register order, default death codes, `swapgs` on user-mode interrupt entry/exit.
- **File offset shared across dup/fork** (OFD semantics); `O_APPEND`, `O_TRUNC`/`O_EXCL`/`O_CREAT`/`O_DIRECTORY`; `pread64`/`pwrite64`.
- **Per-component `x` traversal check, sticky-bit protection, owner/group/other classification** (`perm.rs`).
- **Mount namespace**: bind mounts, `pivot_root(".", ".")` + `umount2(MNT_DETACH)`, longest-match/last-wins resolution.
- **DRM ioctl number encoding** (full 32-bit `_IOC` via `drm-uapi`, pinned).
- **Virtio**: ring layout, memory barriers, and feature negotiation (`negotiate()`).

## Related documents

- `docs/linux-vs-dragos-drm-kms.md` — DRM ioctl dispatch + KMS mode-setting detail.
- `docs/linux-vs-dragos-fs.md` — VFS/mount/permission detail.
- `docs/linux-vs-dragos-signals-threads.md` — signals/threads/futex detail.
- `docs/linux-vs-dragos-network.md` — UNIX/netlink/TCP detail.
- `docs/linux-vs-dragos-virtio.md` — Virtio/PCI transport detail.
- `docs/linux-vs-dragos-syscalls.md` — syscall table completeness audit.
- `docs/linux-vs-dragos-mm.md` — memory management / faults / mprotect detail.
- `docs/missing_syscalls.md` — missing-syscall tracker.
- `docs/ferrite-ports.md` — Ferrite-derived ports and deliberate divergences.

---
**See also:** [`README.md`](README.md) · [`architecture.md`](architecture.md) · [`tooling.md`](tooling.md) · [`missing_syscalls.md`](missing_syscalls.md) · [`ferrite-ports.md`](ferrite-ports.md) · [`debugging-and-audits.md`](debugging-and-audits.md)
