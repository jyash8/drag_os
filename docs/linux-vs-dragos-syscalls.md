# DragOS vs Linux — Syscall Table Completeness Audit

> **Reconciliation note (2026-12-21):** the auto-scraped table below is an
> older snapshot (241 implemented / 145 missing). Re-checking the live dispatch
> table (`crates/kernel/src/syscalls/mod.rs`) shows **348 match arms** (including
> private DragOS numbers). See `docs/missing_syscalls.md` for the reconciled
> post-audit delta (xattr, xattrat, `mq_*`, `sync_file_range`, `restart_syscall`,
> `recvmmsg`/`sendmmsg`, new mount API, `process_madvise`, `cachestat`, `mseal`,
> `fchmodat2`, `futex_waitv`, `futex_{wake,wait,requeue}`, `fchroot`) and
> deliberate divergences (`swapon`/`swapoff`, `kexec_*`, `pkey_*`, `rseq`,
> `map_shadow_stack`, and deferred `aarch64`).

> Companion to `docs/linux-vs-dragos-compatibility.md`.
> Reference: Linux `arch/x86/entry/syscalls/syscall_64.tbl` (v6.12/v6.13).
> Method: scrapped the dispatch table in `crates/kernel/src/arch/x86_64/syscalls/mod.rs`
> and diffed against `/usr/include/asm/unistd_64.h` on this host (kernel 6.x).
> Regenerated with `/tmp/opencode/regen_syscalls.py` (not committed).

## Summary

- DragOS implements **241** Linux syscall numbers (auto-scraped from the dispatch table).
- **145** Linux numbers are not handled (return ENOSYS via the catch-all).
- Of those, most are newer kernel API (io_uring, pidfd, mount API, landlock,
  futex_waitv) or obsolete/legacy aliases. The classic POSIX core is covered.
- Note (2026-12-06): 425–427 (io_uring) are implemented to the Linux 6.12
  opcode surface (Hybrid C workers + SQPOLL, SINGLE_MMAP/CQE32, full
  register audit; `io_uring_probe` guest test green). This audit counts
  syscall *numbers*, so the totals above are unchanged by that work.

## Implemented syscalls (non-trivial handlers)

The following Linux numbers are dispatched to a real handler (not a bare ENOSYS
or zero stub). This is scraped from `mod.rs` and is authoritative for this tree.

| Nr | Name | Handler source |
|----|------|----------------|
| 0 | `read` | `handler` |
| 1 | `write` | `handler` |
| 2 | `open` | `sys_open(arg1, arg2, arg3),` |
| 3 | `close` | `handler` |
| 4 | `stat` | `sys_stat_path(arg1, arg2 as *mut Stat),` |
| 5 | `fstat` | `sys_fstat_fd(arg1 as usize, arg2 as *mut Stat),` |
| 6 | `lstat` | `sys_lstat_path(arg1, arg2 as *mut Stat),` |
| 7 | `poll` | `handler` |
| 8 | `lseek` | `sys_lseek(arg1 as usize, arg2 as isize, arg3 as usize),` |
| 9 | `mmap` | `handler` |
| 10 | `mprotect` | `sys_mprotect(arg1, arg2 as usize, arg3),` |
| 11 | `munmap` | `sys_munmap(arg1, arg2 as usize),` |
| 12 | `brk` | `sys_brk(arg1),` |
| 13 | `rt_sigaction` | `sys_rt_sigaction(` |
| 14 | `rt_sigprocmask` | `sys_rt_sigprocmask(` |
| 15 | `rt_sigreturn` | `sys_rt_sigreturn(),` |
| 16 | `ioctl` | `sys_ioctl(arg1 as usize, arg2, arg3),` |
| 17 | `pread64` | `sys_pread64(arg1 as usize, arg2, arg3 as usize, arg4 as u64),` |
| 18 | `pwrite64` | `sys_pwrite64(arg1 as usize, arg2, arg3 as usize, arg4 as u64),` |
| 19 | `readv` | `sys_readv(arg1 as usize, arg2 as *const [u64; 2], arg3),` |
| 20 | `writev` | `sys_writev(arg1 as usize, arg2 as *const [u64; 2], arg3),` |
| 21 | `access` | `sys_access(arg1, arg2 as u32),` |
| 22 | `pipe` | `sys_pipe(arg1 as *mut i32, false, false),` |
| 23 | `select` | `fsio::sys_select(arg1 as usize, arg2, arg3, arg4, arg5),` |
| 24 | `sched_yield` | `sys_sched_yield(),` |
| 25 | `mremap` | `sys_mremap(arg1, arg2 as usize, arg3 as usize, arg4, arg5),` |
| 28 | `madvise` | `sys_madvise(arg1, arg2 as usize, arg3 as i32),` |
| 29 | `shmget` | `sys_shmget(arg1 as i32, arg2 as usize, arg3 as i32),` |
| 30 | `shmat` | `sys_shmat(arg1 as i32, arg2, arg3 as i32),` |
| 31 | `shmctl` | `sys_shmctl(arg1 as i32, arg2 as i32, arg3),` |
| 32 | `dup` | `sys_dup(arg1 as usize),` |
| 33 | `dup2` | `sys_dup2(arg1 as usize, arg2 as usize),` |
| 34 | `pause` | `sys_pause(),` |
| 35 | `nanosleep` | `sys_nanosleep(arg1, arg2),` |
| 38 | `setitimer` | `sys_setitimer(arg1 as u32, arg2, arg3),` |
| 39 | `getpid` | `sys_getpid(),` |
| 40 | `sendfile` | `sys_sendfile(arg1 as usize, arg2 as usize, arg3, arg4 as usize),` |
| 41 | `socket` | `net::sys_socket(arg1, arg2, arg3),` |
| 42 | `connect` | `handler` |
| 43 | `accept` | `net::sys_accept4(arg1, arg2, arg3, 0),` |
| 44 | `sendto` | `net::sys_sendto(arg1, arg2, arg3, arg4, arg5, arg6),` |
| 45 | `recvfrom` | `net::sys_recvfrom(arg1, arg2, arg3, arg4, arg5, arg6),` |
| 46 | `sendmsg` | `net::sys_sendmsg(arg1, arg2, arg3 as u64),` |
| 47 | `recvmsg` | `net::sys_recvmsg(arg1, arg2, arg3 as u64),` |
| 48 | `shutdown` | `net::sys_shutdown(arg1, arg2),` |
| 49 | `bind` | `net::sys_bind(arg1, arg2, arg3),` |
| 50 | `listen` | `net::sys_listen(arg1, arg3 as i32),` |
| 51 | `getsockname` | `net::sys_getsockname(arg1, arg2, arg3),` |
| 52 | `getpeername` | `net::sys_getpeername(arg1, arg2, arg3),` |
| 53 | `socketpair` | `net::sys_socketpair(arg1, arg2, arg3, arg4),` |
| 54 | `setsockopt` | `net::sys_setsockopt(arg1, arg2, arg3, arg4, arg5),` |
| 55 | `getsockopt` | `net::sys_getsockopt(arg1, arg2, arg3, arg4, arg5),` |
| 56 | `clone` | `sys_clone(56, arg1, arg2, arg3, arg4, arg5, arg6, regs),` |
| 57 | `fork` | `sys_fork(regs),` |
| 58 | `vfork` | `sys_fork(regs),` |
| 59 | `execve` | `sys_execve(arg1, arg2, arg3),` |
| 60 | `exit` | `sys_exit(arg1 as i32),` |
| 61 | `wait4` | `sys_wait4(arg1 as i64, arg2 as *mut i32, arg3 as u32),` |
| 62 | `kill` | `sys_kill(arg1 as i64, arg2 as i32),` |
| 63 | `uname` | `sys_uname(arg1 as *mut u8),` |
| 64 | `semget` | `sys_semget(arg1 as i32, arg2 as i32, arg3 as i32),` |
| 65 | `semop` | `sys_semop(arg1 as i32, arg2, arg3 as usize),` |
| 66 | `semctl` | `sys_semctl(arg1 as i32, arg2 as i32, arg3 as i32, arg4),` |
| 67 | `shmdt` | `sys_shmdt(arg1),` |
| 68 | `msgget` | `sys_msgget(arg1 as i32, arg2 as i32),` |
| 69 | `msgsnd` | `sys_msgsnd(arg1 as i32, arg2, arg3 as usize, arg4 as i32),` |
| 70 | `msgrcv` | `sys_msgrcv(arg1 as i32, arg2, arg3 as usize, arg4 as i64, arg5 as i32),` |
| 71 | `msgctl` | `sys_msgctl(arg1 as i32, arg2 as i32, arg3),` |
| 72 | `fcntl` | `sys_fcntl(arg1 as usize, arg2, arg3),` |
| 73 | `flock` | `sys_flock(arg1 as usize, arg2 as i32),` |
| 74 | `fsync` | `sys_fsync(arg1 as usize),` |
| 75 | `fdatasync` | `sys_fsync(arg1 as usize),` |
| 76 | `truncate` | `sys_truncate(arg1, arg2),` |
| 77 | `ftruncate` | `sys_ftruncate(arg1 as usize, arg2),` |
| 79 | `getcwd` | `sys_getcwd(arg1 as *mut u8, arg2 as usize),` |
| 80 | `chdir` | `sys_chdir(arg1),` |
| 82 | `rename` | `fsio::sys_rename(arg1, arg2),` |
| 83 | `mkdir` | `sys_mkdir(arg1, arg2 as u32),` |
| 84 | `rmdir` | `sys_rmdir(arg1),` |
| 86 | `link` | `fsio::sys_link(arg1, arg2),` |
| 87 | `unlink` | `sys_unlink(arg1),` |
| 88 | `symlink` | `fsio::sys_symlink(arg1, arg2),` |
| 89 | `readlink` | `sys_readlink(arg1, arg2 as *mut u8, arg3 as usize),` |
| 90 | `chmod` | `fsio::sys_chmod(arg1, arg2 as u32),` |
| 91 | `fchmod` | `fsio::sys_fchmod(arg1 as usize, arg2 as u32),` |
| 92 | `chown` | `fsio::sys_chown(arg1, arg2 as u32, arg3 as u32),` |
| 93 | `fchown` | `fsio::sys_fchown(arg1 as usize, arg2 as u32, arg3 as u32),` |
| 95 | `umask` | `sys_umask(arg1 as u32),` |
| 96 | `gettimeofday` | `sys_gettimeofday(arg1),` |
| 97 | `getrlimit` | `sys_getrlimit(arg1 as usize, arg2 as *mut crate::tasks::RLimit),` |
| 98 | `getrusage` | `sys_getrusage(arg1 as i32, arg2),` |
| 99 | `sysinfo` | `sys_sysinfo(arg1 as *mut u8),` |
| 100 | `times` | `sys_times(arg1),` |
| 101 | `ptrace` | `misc::sys_ptrace(arg1 as i32, arg2 as i64, arg3, arg4),` |
| 102 | `getuid` | `sys_getuid(),` |
| 104 | `getgid` | `sys_getgid(),` |
| 105 | `setuid` | `sys_setuid(arg1 as u32),` |
| 106 | `setgid` | `sys_setgid(arg1 as u32),` |
| 107 | `geteuid` | `sys_geteuid(),` |
| 108 | `getegid` | `sys_getegid(),` |
| 109 | `setpgid` | `sys_setpgid(arg1 as i64, arg2 as i64),` |
| 110 | `getppid` | `sys_getppid(),` |
| 111 | `getpgrp` | `sys_getpgrp(),` |
| 112 | `setsid` | `sys_setsid(),` |
| 113 | `setreuid` | `sys_setreuid(arg1 as u32, arg2 as u32),` |
| 114 | `setregid` | `sys_setregid(arg1 as u32, arg2 as u32),` |
| 115 | `getgroups` | `sys_getgroups(arg1 as i32, arg2 as *mut u32),` |
| 116 | `setgroups` | `sys_setgroups(arg1 as usize, arg2 as *const u32),` |
| 117 | `setresuid` | `sys_setresuid(arg1 as u32, arg2 as u32, arg3 as u32),` |
| 118 | `getresuid` | `sys_getresuid(arg1 as *mut u32, arg2 as *mut u32, arg3 as *mut u32),` |
| 119 | `setresgid` | `sys_setresgid(arg1 as u32, arg2 as u32, arg3 as u32),` |
| 120 | `getresgid` | `sys_getresgid(arg1 as *mut u32, arg2 as *mut u32, arg3 as *mut u32),` |
| 121 | `getpgid` | `sys_getpgid(arg1 as i64),` |
| 124 | `getsid` | `sys_getsid(arg1 as i64),` |
| 125 | `capget` | `misc::sys_capget(arg1 as *const u64, arg2 as *mut u64),` |
| 126 | `capset` | `sys_capset(arg1 as *const u64, arg2 as usize),` |
| 129 | `rt_sigqueueinfo` | `sys_rt_sigqueueinfo(arg1 as i64, arg2 as i32, arg3),` |
| 130 | `rt_sigsuspend` | `sys_rt_sigsuspend(arg1, arg2 as usize),` |
| 131 | `sigaltstack` | `sys_sigaltstack(arg1, arg2),` |
| 137 | `statfs` | `sys_statfs(arg1, arg2 as *mut Statfs),` |
| 138 | `fstatfs` | `sys_fstatfs(arg1 as usize, arg2 as *mut Statfs),` |
| 140 | `getpriority` | `sys_getpriority(arg1 as i32, arg2 as i32),` |
| 141 | `setpriority` | `sys_setpriority(arg1 as i32, arg2 as i32, arg3 as i32),` |
| 142 | `sched_setparam` | `misc::sys_sched_setparam(arg1 as i32, arg2),` |
| 143 | `sched_getparam` | `misc::sys_sched_getparam(arg1 as i32, arg2),` |
| 144 | `sched_setscheduler` | `misc::sys_sched_setscheduler(arg1 as i32, arg2 as i32, arg3),` |
| 145 | `sched_getscheduler` | `misc::sys_sched_getscheduler(arg1 as i32),` |
| 146 | `sched_get_priority_max` | `misc::sys_sched_get_priority_max(arg1 as i32),` |
| 147 | `sched_get_priority_min` | `misc::sys_sched_get_priority_min(arg1 as i32),` |
| 148 | `sched_rr_get_interval` | `misc::sys_sched_rr_get_interval(arg1 as i32, arg2),` |
| 149 | `mlock` | `misc::sys_mlock(arg1, arg2 as usize),` |
| 150 | `munlock` | `misc::sys_munlock(arg1, arg2 as usize),` |
| 151 | `mlockall` | `misc::sys_mlockall(arg1 as i32),` |
| 152 | `munlockall` | `misc::sys_munlockall(),` |
| 155 | `pivot_root` | `sys_pivot_root(arg1, arg2),` |
| 157 | `prctl` | `misc::sys_prctl(arg1 as i32, arg2, arg3, arg4, arg5),` |
| 158 | `arch_prctl` | `sys_arch_prctl(arg1, arg2),` |
| 160 | `setrlimit` | `sys_setrlimit(arg1 as usize, arg2 as *const crate::tasks::RLimit),` |
| 161 | `chroot` | `sys_chroot(arg1),` |
| 162 | `sync` | `sys_sync(),` |
| 165 | `mount` | `sys_mount(arg1, arg2, arg3, arg4, arg5),` |
| 166 | `umount2` | `sys_umount2(arg1, arg2),` |
| 169 | `reboot` | `sys_reboot(arg1 as usize, arg2 as usize, arg3 as usize, arg4 as usize),` |
| 170 | `sethostname` | `sys_sethostname(arg1, arg2 as usize),` |
| 171 | `setdomainname` | `sys_setdomainname(arg1, arg2 as usize),` |
| 175 | `init_module` | `module::sys_init_module(arg1, arg2 as usize, arg3),` |
| 186 | `gettid` | `sys_gettid(),` |
| 200 | `tkill` | `sys_tkill(arg1 as i64, arg2 as i32),` |
| 202 | `futex` | `handler` |
| 203 | `sched_setaffinity` | `misc::sys_sched_setaffinity(arg1 as i32, arg2 as usize, arg3),` |
| 204 | `sched_getaffinity` | `misc::sys_sched_getaffinity(arg1 as i32, arg2 as usize, arg3),` |
| 213 | `epoll_create` | `sys_epoll_create1(0),` |
| 217 | `getdents64` | `sys_getdents64(arg1 as usize, arg2 as *mut u8, arg3 as usize),` |
| 218 | `set_tid_address` | `sys_set_tid_address(arg1),` |
| 220 | `semtimedop` | `sys_semtimedop(arg1 as i32, arg2, arg3 as usize, arg4),` |
| 222 | `timer_create` | `sys_timer_create(arg1 as i32, arg2 as *const u8, arg3 as *mut i32),` |
| 223 | `timer_settime` | `sys_timer_settime(` |
| 224 | `timer_gettime` | `sys_timer_gettime(arg1 as i32, arg2 as *mut epoll::Itimerspec),` |
| 225 | `timer_getoverrun` | `sys_timer_getoverrun(arg1 as i32),` |
| 226 | `timer_delete` | `sys_timer_delete(arg1 as i32),` |
| 228 | `clock_gettime` | `sys_clock_gettime(arg1 as i32, arg2),` |
| 229 | `clock_getres` | `sys_clock_getres(arg1 as i32, arg2),` |
| 230 | `clock_nanosleep` | `sys_clock_nanosleep(arg1 as i32, arg2 as i32, arg3, arg4),` |
| 231 | `exit_group` | `sys_exit_group(arg1 as i32),` |
| 232 | `epoll_wait` | `sys_epoll_wait(` |
| 233 | `epoll_ctl` | `sys_epoll_ctl(` |
| 234 | `tgkill` | `sys_tgkill(arg1 as i64, arg2 as i64, arg3 as i32),` |
| 240 | `mq_open` | `sys_mq_open(arg1, arg2 as i32, arg3 as u32, arg4),` |
| 241 | `mq_unlink` | `sys_mq_unlink(arg1),` |
| 242 | `mq_timedsend` | `sys_mq_timedsend(arg1 as i32, arg2, arg3 as usize, arg4 as u32, arg5),` |
| 243 | `mq_timedreceive` | `sys_mq_timedreceive(arg1 as i32, arg2, arg3 as usize, arg4 as u32, arg5),` |
| 244 | `mq_notify` | `sys_mq_notify(arg1 as i32, arg2),` |
| 245 | `mq_getsetattr` | `sys_mq_getsetattr(arg1 as i32, arg2, arg3),` |
| 253 | `inotify_init` | `epoll::sys_inotify_init1(0),` |
| 254 | `inotify_add_watch` | `epoll::sys_inotify_add_watch(arg1 as i32, arg2, arg3 as u32),` |
| 255 | `inotify_rm_watch` | `epoll::sys_inotify_rm_watch(arg1 as i32, arg2 as i32),` |
| 257 | `openat` | `sys_openat(arg1 as i32, arg2, arg3, arg4),` |
| 258 | `mkdirat` | `sys_mkdirat(arg1 as i32, arg2, arg3 as u32),` |
| 259 | `mknodat` | `sys_mknodat(arg1 as i32, arg2, arg3 as u32, arg4),` |
| 260 | `fchownat` | `fsio::sys_fchownat(arg1 as i32, arg2, arg3 as u32, arg4 as u32, arg5 as u32),` |
| 262 | `newfstatat` | `sys_fstatat(arg1 as i32, arg2, arg3 as *mut Stat, arg4 as u32),` |
| 263 | `unlinkat` | `sys_unlinkat(arg1 as i32, arg2, arg3 as u32),` |
| 264 | `renameat` | `fsio::sys_renameat(arg1 as i32, arg2, arg3 as i32, arg4),` |
| 266 | `symlinkat` | `sys_symlinkat(arg1, arg2 as i32, arg3),` |
| 267 | `readlinkat` | `sys_readlinkat(arg1 as i32, arg2, arg3 as *mut u8, arg4 as usize),` |
| 268 | `fchmodat` | `sys_fchmodat(arg1 as i32, arg2, arg3 as u32),` |
| 269 | `faccessat` | `sys_faccessat(arg1 as i32, arg2, arg3 as u32, arg4 as u32),` |
| 270 | `pselect6` | `fsio::sys_pselect6(arg1 as usize, arg2, arg3, arg4, arg5, arg6),` |
| 271 | `ppoll` | `sys_ppoll(arg1 as *mut PollFd, arg2 as usize, arg3, arg4),` |
| 272 | `unshare` | `misc::sys_unshare(arg1 as i32),` |
| 273 | `set_robust_list` | `sys_set_robust_list(arg1, arg2 as usize),` |
| 274 | `get_robust_list` | `sys_get_robust_list(arg1 as i32, arg2, arg3),` |
| 277 | `sync_file_range` | `misc::sys_sync_file_range(arg1 as i32, arg2, arg3, arg4 as u32),` |
| 280 | `utimensat` | `fsio::sys_utimensat(arg1 as i32, arg2, arg3, arg4 as u32),` |
| 281 | `epoll_pwait` | `epoll::sys_epoll_pwait(` |
| 282 | `signalfd` | `epoll::sys_signalfd(arg1 as i32, arg2, arg3 as i32),` |
| 283 | `timerfd_create` | `sys_timerfd_create(arg1 as i32, arg2 as i32),` |
| 284 | `eventfd` | `sys_eventfd(arg1 as u32, arg2 as i32),` |
| 285 | `fallocate` | `sys_fallocate(arg1 as usize, arg2 as i32, arg3, arg4),` |
| 286 | `timerfd_settime` | `handler` |
| 287 | `timerfd_gettime` | `epoll::sys_timerfd_gettime(arg1 as i32, arg2 as *mut epoll::Itimerspec),` |
| 288 | `accept4` | `net::sys_accept4(arg1, arg2, arg3, arg4),` |
| 289 | `signalfd4` | `epoll::sys_signalfd(arg1 as i32, arg2, arg3 as i32),` |
| 290 | `eventfd2` | `sys_eventfd(arg1 as u32, arg2 as i32),` |
| 291 | `epoll_create1` | `sys_epoll_create1(arg1 as i32),` |
| 292 | `dup3` | `fsio::sys_dup3(arg1 as usize, arg2 as usize, arg3 as i32),` |
| 293 | `pipe2` | `sys_pipe(` |
| 294 | `inotify_init1` | `epoll::sys_inotify_init1(arg1 as i32),` |
| 297 | `rt_tgsigqueueinfo` | `sys_rt_tgsigqueueinfo(arg1 as i64, arg2 as i64, arg3 as i32, arg4),` |
| 302 | `prlimit64` | `sys_prlimit64(` |
| 308 | `setns` | `misc::sys_setns(arg1 as i32, arg2 as i32),` |
| 309 | `getcpu` | `sys_getcpu(arg1 as *mut u32, arg2 as *mut u32, arg3 as *mut u8),` |
| 313 | `finit_module` | `module::sys_finit_module(arg1 as i32, arg2, arg3 as i32),` |
| 316 | `renameat2` | `fsio::sys_renameat2(arg1 as i32, arg2, arg3 as i32, arg4, arg5 as u32),` |
| 317 | `seccomp` | `misc::sys_seccomp(arg1 as i32, arg2 as i32, arg3),` |
| 318 | `getrandom` | `sys_getrandom(arg1, arg2 as usize, arg3 as u32),` |
| 319 | `memfd_create` | `sys_memfd_create(arg1, arg2 as u32),` |
| 324 | `membarrier` | `sys_membarrier(arg1 as i32, arg2 as u32),` |
| 325 | `mlock2` | `misc::sys_mlock2(arg1, arg2 as usize, arg3 as i32),` |
| 332 | `statx` | `sys_statx(arg1 as i32, arg2, arg3 as u32, arg4 as u32, arg5 as *mut fsio::Statx),` |
| 334 | `rseq` | `sys_rseq(arg1, arg2 as u32, arg3 as i32, arg4 as u32),` |
| 425 | `io_uring_setup` | `sys_io_uring_setup(arg1 as u32, arg2),` |
| 426 | `io_uring_enter` | `sys_io_uring_enter(` |
| 427 | `io_uring_register` | `sys_io_uring_register(` |
| 435 | `clone3` | `sys_clone(435, arg1, arg2, arg3, arg4, arg5, arg6, regs),` |
| 436 | `close_range` | `sys_close_range(arg1 as u32, arg2 as u32, arg3 as u32),` |
| 442 | `mount_setattr` | `fsio::sys_mount_setattr(` |

## Handled as ENOSYS / zero stub

These Linux numbers are recognized but not implemented; they return ENOSYS
(or are no-op/`=> 0` stubs).

| Nr | Name | Disposition |
|----|------|-------------|
| 27 | `mincore` | ENOSYS |
| 172 | `iopl` | ENOSYS |
| 173 | `ioperm` | ENOSYS |
| 174 | `create_module` | ENOSYS |
| 178 | `query_module` | ENOSYS |
| 256 | `migrate_pages` | ENOSYS |
| 299 | `recvmmsg` | ENOSYS |
| 300 | `fanotify_init` | ENOSYS |
| 301 | `fanotify_mark` | ENOSYS |
| 330 | `pkey_alloc` | ENOSYS |
| 333 | `io_pgetevents` | ENOSYS |
| 452 | `fchmodat2` | ENOSYS |
| 453 | `map_shadow_stack` | ENOSYS |
| 454 | `futex_wake` | ENOSYS |

## Not handled at all (ENOSYS via catch-all)

**145** Linux numbers have no dispatch arm:

| Nr | Name |
|----|------|
| 26 | `msync` |
| 36 | `getitimer` |
| 37 | `alarm` |
| 78 | `getdents` |
| 81 | `fchdir` |
| 85 | `creat` |
| 94 | `lchown` |
| 103 | `syslog` |
| 122 | `setfsuid` |
| 123 | `setfsgid` |
| 127 | `rt_sigpending` |
| 128 | `rt_sigtimedwait` |
| 132 | `utime` |
| 133 | `mknod` |
| 134 | `uselib` |
| 135 | `personality` |
| 136 | `ustat` |
| 139 | `sysfs` |
| 153 | `vhangup` |
| 154 | `modify_ldt` |
| 156 | `_sysctl` |
| 159 | `adjtimex` |
| 163 | `acct` |
| 164 | `settimeofday` |
| 167 | `swapon` |
| 168 | `swapoff` |
| 176 | `delete_module` |
| 177 | `get_kernel_syms` |
| 179 | `quotactl` |
| 180 | `nfsservctl` |
| 181 | `getpmsg` |
| 182 | `putpmsg` |
| 183 | `afs_syscall` |
| 184 | `tuxcall` |
| 185 | `security` |
| 187 | `readahead` |
| 188 | `setxattr` |
| 189 | `lsetxattr` |
| 190 | `fsetxattr` |
| 191 | `getxattr` |
| 192 | `lgetxattr` |
| 193 | `fgetxattr` |
| 194 | `listxattr` |
| 195 | `llistxattr` |
| 196 | `flistxattr` |
| 197 | `removexattr` |
| 198 | `lremovexattr` |
| 199 | `fremovexattr` |
| 201 | `time` |
| 205 | `set_thread_area` |
| 206 | `io_setup` |
| 207 | `io_destroy` |
| 208 | `io_getevents` |
| 209 | `io_submit` |
| 210 | `io_cancel` |
| 211 | `get_thread_area` |
| 212 | `lookup_dcookie` |
| 214 | `epoll_ctl_old` |
| 215 | `epoll_wait_old` |
| 216 | `remap_file_pages` |
| 219 | `restart_syscall` |
| 221 | `fadvise64` |
| 227 | `clock_settime` |
| 235 | `utimes` |
| 236 | `vserver` |
| 237 | `mbind` |
| 238 | `set_mempolicy` |
| 239 | `get_mempolicy` |
| 246 | `kexec_load` |
| 247 | `waitid` |
| 248 | `add_key` |
| 249 | `request_key` |
| 250 | `keyctl` |
| 251 | `ioprio_set` |
| 252 | `ioprio_get` |
| 261 | `futimesat` |
| 265 | `linkat` |
| 275 | `splice` |
| 276 | `tee` |
| 278 | `vmsplice` |
| 279 | `move_pages` |
| 295 | `preadv` |
| 296 | `pwritev` |
| 298 | `perf_event_open` |
| 303 | `name_to_handle_at` |
| 304 | `open_by_handle_at` |
| 305 | `clock_adjtime` |
| 306 | `syncfs` |
| 307 | `sendmmsg` |
| 310 | `process_vm_readv` |
| 311 | `process_vm_writev` |
| 312 | `kcmp` |
| 314 | `sched_setattr` |
| 315 | `sched_getattr` |
| 320 | `kexec_file_load` |
| 321 | `bpf` |
| 322 | `execveat` |
| 323 | `userfaultfd` |
| 326 | `copy_file_range` |
| 327 | `preadv2` |
| 328 | `pwritev2` |
| 329 | `pkey_mprotect` |
| 331 | `pkey_free` |
| 335 | `uretprobe` |
| 336 | `uprobe` |
| 424 | `pidfd_send_signal` |
| 428 | `open_tree` |
| 429 | `move_mount` |
| 430 | `fsopen` |
| 431 | `fsconfig` |
| 432 | `fsmount` |
| 433 | `fspick` |
| 434 | `pidfd_open` |
| 437 | `openat2` |
| 438 | `pidfd_getfd` |
| 439 | `faccessat2` |
| 440 | `process_madvise` |
| 441 | `epoll_pwait2` |
| 443 | `quotactl_fd` |
| 444 | `landlock_create_ruleset` |
| 445 | `landlock_add_rule` |
| 446 | `landlock_restrict_self` |
| 447 | `memfd_secret` |
| 448 | `process_mrelease` |
| 449 | `futex_waitv` |
| 450 | `set_mempolicy_home_node` |
| 451 | `cachestat` |
| 455 | `futex_wait` |
| 456 | `futex_requeue` |
| 457 | `statmount` |
| 458 | `listmount` |
| 459 | `lsm_get_self_attr` |
| 460 | `lsm_set_self_attr` |
| 461 | `lsm_list_modules` |
| 462 | `mseal` |
| 463 | `setxattrat` |
| 464 | `getxattrat` |
| 465 | `listxattrat` |
| 466 | `removexattrat` |
| 467 | `open_tree_attr` |
| 468 | `file_getattr` |
| 469 | `file_setattr` |
| 470 | `listns` |
| 471 | `rseq_slice_yield` |
| 472 | `fchroot` |

## Notable dispatches fixed in the nginx/ABI work

The following rows were previously misrouted (a wrong handler ran under a Linux
number, or a number was missing). They now dispatch correctly; each is covered by
`initrd/abi_probe` and/or the `nginx_server` acceptance test.

| Nr | Syscall | Disposition |
|----|---------|-------------|
| 40 | `sendfile` | handled |
| 130 | `rt_sigsuspend` | handled |
| 287 | `timerfd_gettime` | handled (timerfd_gettime→handled) |
| 282 | `signalfd` | handled (282|289) |
| 289 | `signalfd4` | handled (282|289) |
| 317 | `seccomp` | handled |
| 172 | `iopl` | ENOSYS |
| 173 | `ioperm` | ioperm→ENOSYS — was misrouted to getpgrp |
| 125 | `capget` | handled |
| 178 | `query_module` | ENOSYS |
| 111 | `getpgrp` | handled (getpgrp→handled) |
| 150 | `munlock` | handled |
| 151 | `mlockall` | handled |
| 152 | `munlockall` | handled |
| 6 | `lstat` | handled (lstat→handled) |
| 316 | `renameat2` | handled (renameat2→handled) |
| 300 | `fanotify_init` | ENOSYS (300|301) |
| 301 | `fanotify_mark` | ENOSYS (300|301) |
| 333 | `io_pgetevents` | ENOSYS; private fb ioctl moved to 501 |
| 256 | `migrate_pages` | ENOSYS |
| 27 | `mincore` | ENOSYS |
| 281 | `epoll_pwait` | handled (epoll_pwait→handled) |
| 299 | `recvmmsg` | ENOSYS |

The private framebuffer ioctl previously at 333 is now at **501** (the 500 arm is
`beep`); `initrd/fbtest.c`, `player.c` and `player_musl.c` were updated to match.

## Still missing, by real-world impact

### HIGH — commonly used by desktop/glibc software

| Nr | Syscall | Why it matters |
|----|---------|----------------|
| 295/296 | `preadv`/`pwritev` | vectored positioned I/O (databases, I/O libraries). |
| 326 | `copy_file_range` | `cp --reflink`, package managers. |
| 327/328 | `preadv2`/`pwritev2` | same, with flags; `io_uring`-era glibc. |
| 188–199 | `setxattr`…`fremovexattr` | extended attributes: Flatpak, bubblewrap, git, security.capability. Real feature (no VFS xattr storage). |
| 247 | `waitid` | full `siginfo` for supervisors/runtimes beyond `wait4`/`waitpid`. |
| 321 | `bpf` | requested by some sandbox/tracing tooling. |
| 322 | `execveat` | exec-with-fd contexts; sandboxes. |
| 435 | `clone3` | newer process/thread creation; glibc prefers it when available. |

### MEDIUM — specific apps / newer kernel features

| Nr | Syscall | Note |
|----|---------|------|
| 127/128 | `rt_sigpending`/`rt_sigtimedwait` | signal-query APIs (`sigwait`-style daemons). 130 (`sigsuspend`) is implemented. |
| 275/276/278 | `splice`/`tee`/`vmsplice` | fast pipe/file splicing (proxies, `pv`). |
| 81 | `fchdir` | daemons that `chdir` to a directory they hold open. |
| 265 | `linkat` | hardlink-at (package managers, atomic installs). |
| 133 | `mknod` | legacy alias; `mknodat` (259) exists. |
| 221 | `fadvise64` | `posix_fadvise` (Postgres/Redis startup). |
| 26 | `msync` | shared-file synchronization. |
| 36/37 | `getitimer`/`alarm` | legacy timers. |
| 227 | `clock_settime` | setting the clock. |
| 235 | `utimes` | legacy mtime setter (`utimensat` 280 implemented). |
| 279 | `move_pages`; 237–239 `mbind`/`mempolicy`; 256 `migrate_pages` | NUMA policies. |
| 298 | `perf_event_open` | profiling. |
| 303/304 | `name_to_handle_at`/`open_by_handle_at` | file handles. |
| 306 | `syncfs` | flush a specific fs. |
| 307 | `sendmmsg` | batched sendmsg. |
| 310/311 | `process_vm_readv`/`process_vm_writev` | cross-process memory I/O. |
| 314/315 | `sched_setattr`/`sched_getattr` | new sched API. |
| 335 | `io_pgetevents` | async I/O completion. |
| 338–346 | `open_tree`…`openat2`, `faccessat2`, `pidfd_open`/`getfd`, `epoll_pwait2`, `process_madvise` | new fs/pidfd/mount API (slated with P1/P2). |
| 434/424/438 | `pidfd_open`/`pidfd_send_signal`/`pidfd_getfd` | pidfd supervision (P1). |
| 437 | `openat2` | `RESOLVE_*` resolution (P2). |
| 444–446 | landlock | sandboxing (P2). |
| 449 | `futex_waitv` | Wine/Proton and some runtimes. |

### LOW / obsolete / rarely needed

`creat` (85, glibc uses `open`), `lchown` (94), `syslog` (103),
`setfsuid`/`setfsgid` (122/123), `utime` (132), `uselib` (134), `personality` (135),
`ustat` (136), `sysfs` (139), `vhangup` (153), `modify_ldt` (154), `_sysctl` (156),
`adjtimex` (159), `acct` (163), `settimeofday` (164), `swapon`/`swapoff` (167/168),
`create_module`/`delete_module`/`get_kernel_syms` (174/176/177), `quotactl` (179),
`getpmsg`/`putpmsg` (181/182), `readahead` (187), `time` (201),
`set_thread_area` (205), `io_setup`…`io_cancel` (206–210), `lookup_dcookie` (212),
`restart_syscall` (219), `kexec_load` (246), `add_key`/`request_key`/`keyctl` (248–250),
`ioprio_set`/`ioprio_get` (251/252), `futimesat` (261), `eventfd` (282, old; `eventfd2` 290 is live),
`move_pages` (279), `perf_event_open` (298), `name_to_handle_at`/`open_by_handle_at`
(303/304), `clock_adjtime` (305), `syncfs` (306), `sendmmsg` (307),
`sched_setattr`/`sched_getattr` (314/315), `bpf` (320), `execveat` (321),
`userfaultfd` (322), `preadv2`/`pwritev2` (326/327), `pkey_mprotect`/`pkey_alloc`
(328/329), `io_pgetevents` (335), the new mount/pidfd API (338–352 partial), and
most post-422 syscalls (io_uring, futex_waitv, etc.).

## Notes

- The large gap is mostly **newer** kernel API (io_uring, pidfd, mount API,
  landlock, futex_waitv) and legacy/obsolete syscalls — not the classic POSIX core.
- The nginx milestone removed the two highest-impact server gaps: **`sendfile` (40)**
  and **`rt_sigsuspend` (130)**. **`preadv/pwritev`**, **`copy_file_range`**, and
  **xattrs (188–199)** are the next server-relevant targets.
- POSIX per-process timers (222–226), `getcpu` (309), `getrandom` (318), `memfd_create`
  (319), and `membarrier` (324) are already implemented.
