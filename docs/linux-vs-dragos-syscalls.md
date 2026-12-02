# DragOS vs Linux — Syscall Table Completeness Audit

> Companion to `docs/linux-vs-dragos-compatibility.md`.
> Reference: Linux `arch/x86/entry/syscalls/syscall_64.tbl` (v6.12/v6.13).
> Method: scrapped the dispatch table in `crates/kernel/src/arch/x86_64/syscalls/mod.rs`
> (231 syscall arms, including multi-arm `|` patterns) and diffed against the Linux
> x86-64 table.

## Summary

- DragOS implements **231** syscall numbers.
- **184** Linux numbers are not handled (return ENOSYS via the catch-all).
- Of those, ~155 have known names; the rest are obsolete/legacy aliases.

**Important corrections to earlier drafts:** the following ARE implemented (verified by
number and handler): `getrandom` (318), `close_range` (436), `statx` (332), `rseq` (334),
`membarrier` (324), `seccomp` (172), `pipe2` (293), `prlimit64` (302), `renameat2` (316),
`epoll_create1` (291), `memfd_create` (319),
`copy_file_range` (325), `prctl` (157), `arch_prctl` (158), `unshare` (272),
`set/get_robust_list` (273/274), `futex` (202), `sched_set/getaffinity` (203/204),
`timerfd_*` (283/286/287), `eventfd2` (290), `signalfd` (287), `accept4` (288),
`pselect6` (270), `ppoll` (271), `pivot_root` (155), `mount`/`umount2` (165/166),
`mount_setattr` (352).

## Missing syscalls by real-world impact

### HIGH — commonly used by desktop/glibc software

| Nr | Syscall | Why it matters |
|----|---------|----------------|
| 222–226 | `timer_create`/`timer_settime`/`timer_gettime`/`timer_getoverrun`/`timer_delete` | POSIX per-process timers used by many apps (media, profiling, event loops). glibc's `timer_create` fails with ENOSYS. |
| 40 | `sendfile` | zero-copy file⊗ socket transfer (web servers, DB, file servers). |
| 295/296 | `preadv`/`pwritev` | vectored positioned I/O (databases, I/O libraries). |
| 326/327 | `preadv2`/`pwritev2` | same, with flags; also used via `io_uring`-era glibc. |
| 309 | `getcpu` | `sched_getcpu()` in glibc — used by OpenMP, TBB, some allocators. Missing → returns ENOSYS. |
| 247 | `waitid` | used by some supervisors/runtimes beyond `wait4`/`waitpid`. |
| 188–199 | `setxattr`…`fremovexattr` | extended attributes: used by Flatpak, bubblewrap, git, SELinux-ish tooling, mount option checks. |
| 321 | `execveat` | used by sandboxes and by glibc in exec-with-fd contexts. |
| 322 | `userfaultfd` | used by JITs/VMs (some language runtimes, VMs). |
| 344/434 | `clone3` | newer process/thread creation; glibc prefers it when available (falls back to `clone`). |
| 320 | `bpf` | requested by some sandbox/tracing tooling. |

### MEDIUM — specific apps / newer kernel features

| Nr | Syscall | Note |
|----|---------|------|
| 26 | `msync` | shared-file synchronization; some DBs/emulators use it. |
| 36/37 | `getitimer`/`alarm` | legacy timers. |
| 201 | `time` | trivial; app can use `clock_gettime` (229, implemented). |
| 227 | `clock_settime` | setting the clock (NTP-ish daemons). |
| 235 | `utimes` | legacy mtime setter (modern path is `utimensat` 280, implemented). |
| 265 | `linkat` | hardlink-at (used by some package managers). |
| 275/276/278 | `splice`/`tee`/`vmsplice` | fast pipe/file splicing (some servers, `pv`). |
| 279 | `move_pages`, 237–239 `mbind`/`mempolicy` | NUMA policies. |
| 298 | `perf_event_open` | profiling. |
| 301 | `fanotify_init` | filesystem notification (some editors/CI). |
| 303/304 | `name_to_handle_at`/`open_by_handle_at` | file handles (backup tools, NFS-ish). |
| 306 | `syncfs` | flush a specific fs. |
| 307 | `sendmmsg` | batched sendmsg (network daemons). |
| 310/311 | `process_vm_readv`/`process_vm_writev` | cross-process memory I/O (debuggers, some VMs). |
| 312 | `kcmp` | kernel compare (some sandboxes). |
| 314/315 | `sched_setattr`/`sched_getattr` | new sched API. |
| 335 | `io_pgetevents` | async I/O completion. |
| 338–352 | `open_tree`, `move_mount`, `fsopen`, `fsmount`, `fspick`, `pidfd_open`, `openat2`, `pidfd_getfd`, `faccessat2`, `process_madvise`, `epoll_pwait2`, `mount_setattr` | the new filesystem/pidfd/mount API surface. `mount_setattr` is implemented; the rest are not. |
| 358/448 | `futex_waitv` | new futex vector syscall. |
| 424–427 | `pidfd_send_signal`, `io_uring_*` | io_uring + pidfd signaling (new runtimes). |

### LOW / obsolete / rarely needed

`getdents` (78, old; modern `getdents64` 217 implemented), `creat` (85, glibc uses `open`),
`lchown` (94), `syslog` (103), `setfsuid`/`setfsgid` (122/123), `capget` (125),
`rt_sigpending`/`rt_sigtimedwait`/`rt_sigsuspend` (127/128/130), `utime` (132),
`mknod` (133), `uselib` (134), `personality` (135), `ustat` (136), `sysfs` (139),
`munlockall` (152), `vhangup` (153), `modify_ldt` (154), `_sysctl` (156),
`adjtimex` (159), `acct` (163), `settimeofday` (164), `swapon`/`swapoff` (167/168),
`create_module`/`delete_module`/`get_kernel_syms` (174/176/177), `quotactl` (179),
`getpmsg`/`putpmsg` (181/182), `readahead` (187), `time` (201),
`set_thread_area` (205), `io_setup`/`io_destroy`/`io_getevents`/`io_submit`/`io_cancel`
(206–210), `lookup_dcookie` (212), `restart_syscall` (219), `fadvise64` (221),
`utimes` (235), `kexec_load` (246), `add_key`/`request_key`/`keyctl` (248–250),
`ioprio_set`/`ioprio_get` (251/252), `futimesat` (261), `linkat` (265),
`eventfd` (282, old), `signalfd4` (289, old), `move_pages` (279),
`perf_event_open` (298), `fanotify_init` (301), `name_to_handle_at`/`open_by_handle_at`
(303/304), `clock_adjtime` (305), `syncfs` (306), `sendmmsg` (307),
`process_vm_readv`/`process_vm_writev` (310/311), `kcmp` (312),
`sched_setattr`/`sched_getattr` (314/315), `bpf` (320), `execveat` (321),
`userfaultfd` (322), `preadv2`/`pwritev2` (326/327), `pkey_mprotect`/`pkey_alloc`
(328/329), `io_pgetevents` (335), the new mount/pidfd API (338–352), and all
post-422 syscalls (io_uring, landlock, memfd_secret, futex_waitv, etc.).

> The q "catch-all" arm returns ENOSYS for everything not listed, so missing
> syscalls fail loudly rather than silently — good, but clients that lack a fallback
> break.

## Notes

- The large gap is mostly *newer* kernel API (io_uring, pidfd, mount API, landlock,
  futex_waitv) and legacy/obsolete syscalls — not the classic POSIX core, which is
  well-covered.
- The most likely to matter in a desktop session: **POSIX timers (222–226)**,
  **`sendfile`**, **`preadv/pwritev`**, **`getcpu`**, and **xattrs (188–199)**.
- `sched_getcpu()` (via `getcpu` 309) failing can break OpenMP-style parallelism and
  some allocators; worth adding.
