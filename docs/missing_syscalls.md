# Missing syscalls (Linux x86_64 vs DragOS)

> Generated from the live dispatch table in
> `crates/kernel/src/arch/x86_64/syscalls/mod.rs` diffed against the
> host's `/usr/include/asm/unistd_64.h` (386 Linux numbers). Numbers
> whose arm is a bare `ENOSYS` stub count as missing. Private DragOS
> numbers (500/501 framebuffer ioctls) are excluded. Regenerate by
> re-running the scrape — do not hand-edit counts.

**152 Linux syscall numbers are not implemented** (of 386; the rest dispatch to a real handler). They return `ENOSYS` via the catch-all (or an explicit stub arm).

Grouped by category. *Future module* is where the implementation
belongs under the current `crates/kernel/src/arch/x86_64/syscalls/`
layout (`(new)` = proposed new file). The older snapshot audit in
[`linux-vs-dragos-syscalls.md`](linux-vs-dragos-syscalls.md) predates
several implementations (msync, mincore, waitid, clone3, io_uring);
this file supersedes its missing list.

## Timers & clocks — `time`

| Nr | Syscall | Future module | What it does |
|----|---------|---------------|--------------|
| 36 | `getitimer` | `time` | Get a legacy interval timer (ITIMER_REAL/PROF/VIRTUAL). |
| 37 | `alarm` | `time` | Legacy per-process SIGALRM timer in whole seconds. |
| 159 | `adjtimex` | `time` | Get/set detailed kernel clock parameters (drift, slew). |
| 164 | `settimeofday` | `time` | Set the system wall clock (legacy form of `clock_settime`). |
| 201 | `time` | `time` | Legacy get-seconds-since-epoch. |
| 227 | `clock_settime` | `time` | Set a clock's time by id. |
| 305 | `clock_adjtime` | `time` | Adjust a clock (offset/slew) by id. |

## File I/O & data transfer — `fsio`

| Nr | Syscall | Future module | What it does |
|----|---------|---------------|--------------|
| 78 | `getdents` | `fsio` | Read directory entries (legacy unformatted form; `getdents64` is implemented). |
| 85 | `creat` | `fsio` | Legacy create+open for writing; glibc uses `open` instead. |
| 133 | `mknod` | `fsio` | Legacy node creation; `mknodat` (259) is implemented. |
| 187 | `readahead` | `fsio` | Prefetch file pages into the page cache. |
| 216 | `remap_file_pages` | `fsio` | Create non-linear (`remap_file_pages`) shared mappings; rare/obsolete. |
| 221 | `fadvise64` | `fsio` | `posix_fadvise`: hints (sequential/random/will-need/dont-need) for a file range. |
| 265 | `linkat` | `fsio` | Hard-link relative to dirfds (AT_SYMLINK_FOLLOW etc.). |
| 275 | `splice` | `fsio` | Move data between two fds (usually pipe→file) without entering userspace. |
| 276 | `tee` | `fsio` | Duplicate pipe data between two pipes without consuming it. |
| 278 | `vmsplice` | `fsio` | Splice user-memory pages into a pipe. |
| 295 | `preadv` | `fsio` | Vectored positioned read (scatter into iovec array at an offset). |
| 296 | `pwritev` | `fsio` | Vectored positioned write (gather from iovec array at an offset). |
| 306 | `syncfs` | `fsio` | Flush all dirty data and metadata of one filesystem to disk. |
| 326 | `copy_file_range` | `fsio` | Copy a byte range between two files in-kernel (reflink where supported). |
| 327 | `preadv2` | `fsio` | `preadv` plus per-call flags (e.g. `RWF_HIPRI`, `RWF_NOWAIT`). |
| 328 | `pwritev2` | `fsio` | `pwritev` plus per-call flags. |

## Metadata, timestamps & quotas — `fsio::stat`

| Nr | Syscall | Future module | What it does |
|----|---------|---------------|--------------|
| 94 | `lchown` | `fsio::stat` | Change ownership without following symlinks (`fchown` is implemented). |
| 132 | `utime` | `fsio::stat` | Legacy set access/modification times. |
| 136 | `ustat` | `fsio::stat` | Legacy filesystem-status query (superseded by `statfs`). |
| 139 | `sysfs` | `fsio::stat` | Legacy sysfs query by fs type/index; obsolete. |
| 179 | `quotactl` | `fsio::stat` | Disk quota administration (get/set quotas, limits). |
| 235 | `utimes` | `fsio::stat` | Set times with microsecond precision (`utimensat` is implemented). |
| 261 | `futimesat` | `fsio::stat` | Legacy dirfd-relative form of `utimes`. |
| 303 | `name_to_handle_at` | `fsio::stat` | Get an opaque file handle for a path (open-by-handle companion). |
| 304 | `open_by_handle_at` | `fsio::stat` | Open a file given its handle from `name_to_handle_at`. |
| 443 | `quotactl_fd` | `fsio::stat` | fd-based form of `quotactl`. |
| 452 | `fchmodat2` | `fsio::stat` | chmod relative to a dirfd, with follow-symlink control (stub ENOSYS). |
| 468 | `file_getattr` | `fsio::stat` | New VFS file-attributes query (mask-based). |
| 469 | `file_setattr` | `fsio::stat` | New VFS file-attributes setter (mask-based, incl. `AT_`). |

## Security, keys & tracing

| Nr | Syscall | Future module | What it does |
|----|---------|---------------|--------------|
| 103 | `syslog` | `misc` | Read/control the kernel printk log buffer (privileged). |
| 248 | `add_key` | `keyring (new)` | Add an object to a kernel keyring (request-key subsystem). |
| 249 | `request_key` | `keyring (new)` | Request a key by type/description, invoking upcall helpers. |
| 250 | `keyctl` | `keyring (new)` | Operate on keyrings (join session, revoke, read payloads). |
| 298 | `perf_event_open` | `perf (new)` | Create a perf event (counters, tracepoints, sampling). |
| 321 | `bpf` | `bpf (new)` | The eBPF syscall: program load, maps, links, helpers (blocked on verifier/JIT design). |
| 444 | `landlock_create_ruleset` | `landlock (new)` | Create a Landlock sandbox ruleset (stub ENOSYS). |
| 445 | `landlock_add_rule` | `landlock (new)` | Add a Landlock access rule to a ruleset (stub ENOSYS). |
| 446 | `landlock_restrict_self` | `landlock (new)` | Apply a Landlock ruleset to the calling thread (stub ENOSYS). |
| 459 | `lsm_get_self_attr` | `seccomp` | Get the caller's LSM security attributes. |
| 460 | `lsm_set_self_attr` | `seccomp` | Set the caller's LSM security attributes. |
| 461 | `lsm_list_modules` | `seccomp` | List active LSM modules. |

## Process, threads & credentials — `proc`

| Nr | Syscall | Future module | What it does |
|----|---------|---------------|--------------|
| 122 | `setfsuid` | `proc` | Set fsuid (used only for filesystem permission checks). |
| 123 | `setfsgid` | `proc` | Set fsgid (used only for filesystem permission checks). |
| 134 | `uselib` | `proc` | Legacy: load a shared library as the process image; obsolete. |
| 135 | `personality` | `proc` | Get/set execution-domain personality flags (legacy compat). |
| 153 | `vhangup` | `proc` | Hang up the controlling terminal of the calling session. |
| 154 | `modify_ldt` | `proc` | Read/write x86 LDT entries (TLS segments on 32-bit compat). |
| 163 | `acct` | `proc` | BSD process accounting: enable/write per-process records. |
| 172 | `iopl` | `proc` | Set IOPL ring level for port I/O (privileged legacy; stub ENOSYS). |
| 173 | `ioperm` | `proc` | Grant access to an I/O port range (privileged legacy; stub ENOSYS). |
| 205 | `set_thread_area` | `proc` | Install a TLS descriptor (32-bit compat; 64-bit uses arch_prctl). |
| 211 | `get_thread_area` | `proc` | Read back a TLS descriptor (32-bit compat). |
| 251 | `ioprio_set` | `proc` | Set per-process/thread I/O priority class and level. |
| 252 | `ioprio_get` | `proc` | Read I/O priority class and level. |
| 310 | `process_vm_readv` | `proc` | Read another process's memory into local buffers (ptrace-permission-gated). |
| 311 | `process_vm_writev` | `proc` | Write local buffers into another process's memory (ptrace-permission-gated). |
| 312 | `kcmp` | `proc` | Compare two processes' kernel objects (fds, files, VMAs…). |
| 314 | `sched_setattr` | `proc` | Set scheduling attributes (policy, priority, runtime limits). |
| 315 | `sched_getattr` | `proc` | Read scheduling attributes. |
| 322 | `execveat` | `proc` | Execute a program relative to a dirfd (or an fd), with a path for argv[0]. |
| 424 | `pidfd_send_signal` | `proc` | Send a signal via pidfd. |
| 434 | `pidfd_open` | `proc` | Open a pidfd handle for a process (supervision without pid races; stub ENOSYS). |
| 438 | `pidfd_getfd` | `proc` | Duplicate an fd out of another process via its pidfd. |
| 448 | `process_mrelease` | `proc` | Reap a dead process's memory and report its size (oom-reaper). |

## Signals — `sig`

| Nr | Syscall | Future module | What it does |
|----|---------|---------------|--------------|
| 127 | `rt_sigpending` | `sig` | Query the calling thread's pending-signal mask. |
| 128 | `rt_sigtimedwait` | `sig` | Synchronously wait for a pending signal with timeout + siginfo. |

## Miscellaneous & legacy

| Nr | Syscall | Future module | What it does |
|----|---------|---------------|--------------|
| 156 | `_sysctl` | `misc` | Legacy sysctl table access (superseded by /proc/sys files). |
| 180 | `nfsservctl` | `misc` | Legacy NFS server control; obsolete. |
| 183 | `afs_syscall` | `misc` | Placeholder for the AFS filesystem syscall; never implemented upstream. |
| 184 | `tuxcall` | `misc` | Placeholder for the defunct TUX web-server syscall. |
| 185 | `security` | `misc` | Placeholder in the reserved security-syscall range. |
| 214 | `epoll_ctl_old` | `epoll` | Pre-2.6.9 epoll_ctl ABI; obsolete. |
| 215 | `epoll_wait_old` | `epoll` | Pre-2.6.9 epoll_wait ABI; obsolete. |
| 219 | `restart_syscall` | `misc` | Kernel-internal restart stub (never called directly by userspace). |
| 236 | `vserver` | `misc` | Linux-VServer context switching; never merged upstream. |
| 335 | `uretprobe` | `perf (new)` | User-space return probes (uprobe family; not a stable userspace ABI). |
| 336 | `uprobe` | `perf (new)` | User-space probes (uprobe family; not a stable userspace ABI). |
| 470 | `listns` | `proc` | List namespace ids (newer namespace introspection). |
| 472 | `fchroot` | `proc` | chroot relative to an open directory fd. |

## Mount & filesystem administration — `fsio::mount`

| Nr | Syscall | Future module | What it does |
|----|---------|---------------|--------------|
| 167 | `swapon` | `fsio::mount` | Enable a swap device/file. |
| 168 | `swapoff` | `fsio::mount` | Disable a swap device/file. |
| 428 | `open_tree` | `fsio::mount` | Clone a mount tree into a detached fd (new mount API; stub ENOSYS). |
| 429 | `move_mount` | `fsio::mount` | Attach/move a detached mount tree (new mount API; stub ENOSYS). |
| 430 | `fsopen` | `fsio::mount` | Open a filesystem for mounting by name (new mount API; stub ENOSYS). |
| 431 | `fsconfig` | `fsio::mount` | Set parameters on an fsopen context (stub ENOSYS). |
| 432 | `fsmount` | `fsio::mount` | Turn an fsopen context into a detached mount (stub ENOSYS). |
| 433 | `fspick` | `fsio::mount` | Open a superblock by path for reuse (new mount API; stub ENOSYS). |
| 457 | `statmount` | `fsio::mount` | Query mount-tree metadata by id (pairs with `listmount`). |
| 458 | `listmount` | `fsio::mount` | List mount ids in a mount namespace. |
| 467 | `open_tree_attr` | `fsio::mount` | `open_tree` with mount attributes (idmapped/bind options). |

## Kernel modules & kexec — `module`

| Nr | Syscall | Future module | What it does |
|----|---------|---------------|--------------|
| 174 | `create_module` | `module` | Legacy loadable-module creation (pre-create_module era; stub ENOSYS). |
| 176 | `delete_module` | `module` | Unload a loadable kernel module by name. |
| 177 | `get_kernel_syms` | `module` | Dump kernel symbols (legacy module query). |
| 178 | `query_module` | `module` | Query loaded-module metadata (stub ENOSYS). |
| 246 | `kexec_load` | `module` | Load a new kernel for kexec reboot (old entry point). |
| 320 | `kexec_file_load` | `module` | Load a kernel image file for kexec (fd-based). |

## Sockets & networking — `net`

| Nr | Syscall | Future module | What it does |
|----|---------|---------------|--------------|
| 181 | `getpmsg` | `net` | Legacy STREAMS get-message; obsolete. |
| 182 | `putpmsg` | `net` | Legacy STREAMS put-message; obsolete. |
| 299 | `recvmmsg` | `net` | Receive multiple datagrams in one syscall (stub ENOSYS). |
| 307 | `sendmmsg` | `net` | Send multiple datagrams in one syscall. |

## Extended attributes — `fsio`

| Nr | Syscall | Future module | What it does |
|----|---------|---------------|--------------|
| 188 | `setxattr` | `fsio` | Set an extended attribute on a path. |
| 189 | `lsetxattr` | `fsio` | Set xattr without following symlinks. |
| 190 | `fsetxattr` | `fsio` | Set xattr on an open fd. |
| 191 | `getxattr` | `fsio` | Get an xattr value from a path. |
| 192 | `lgetxattr` | `fsio` | Get xattr without following symlinks. |
| 193 | `fgetxattr` | `fsio` | Get xattr on an open fd. |
| 194 | `listxattr` | `fsio` | List xattr names on a path. |
| 195 | `llistxattr` | `fsio` | List xattr names without following symlinks. |
| 196 | `flistxattr` | `fsio` | List xattr names on an open fd. |
| 197 | `removexattr` | `fsio` | Remove an xattr from a path. |
| 198 | `lremovexattr` | `fsio` | Remove xattr without following symlinks. |
| 199 | `fremovexattr` | `fsio` | Remove xattr on an open fd. |
| 463 | `setxattrat` | `fsio` | `*at` form of setxattr (dirfd-relative, with flags). |
| 464 | `getxattrat` | `fsio` | `*at` form of getxattr. |
| 465 | `listxattrat` | `fsio` | `*at` form of listxattr. |
| 466 | `removexattrat` | `fsio` | `*at` form of removexattr. |

## Legacy async I/O (superseded by io_uring) — `io_uring`

| Nr | Syscall | Future module | What it does |
|----|---------|---------------|--------------|
| 206 | `io_setup` | `io_uring` | Create a POSIX AIO context. |
| 207 | `io_destroy` | `io_uring` | Destroy a POSIX AIO context. |
| 208 | `io_getevents` | `io_uring` | Collect completed POSIX AIO events. |
| 209 | `io_submit` | `io_uring` | Submit POSIX AIO operations. |
| 210 | `io_cancel` | `io_uring` | Cancel a pending POSIX AIO operation. |
| 212 | `lookup_dcookie` | `io_uring` | Map a perf dcookie value to a task/command (legacy perf). |
| 333 | `io_pgetevents` | `io_uring` | `io_getevents` with signal-mask handling (stub ENOSYS). |

## Memory & NUMA — `mem`

| Nr | Syscall | Future module | What it does |
|----|---------|---------------|--------------|
| 237 | `mbind` | `mem` | Bind a virtual-address range to NUMA nodes. |
| 238 | `set_mempolicy` | `mem` | Set the calling thread's NUMA memory policy. |
| 239 | `get_mempolicy` | `mem` | Read the calling thread's NUMA memory policy. |
| 256 | `migrate_pages` | `mem` | Move a process's pages between NUMA nodes (stub ENOSYS). |
| 279 | `move_pages` | `mem` | Move individual pages of a process between NUMA nodes. |
| 323 | `userfaultfd` | `mem` | Create a userfaultfd for demand-paged custom memory management. |
| 329 | `pkey_mprotect` | `mem` | Change protection-key rights on a range (MPK). |
| 330 | `pkey_alloc` | `mem` | Allocate a protection key (stub ENOSYS). |
| 331 | `pkey_free` | `mem` | Free a protection key. |
| 440 | `process_madvise` | `mem` | `madvise` on another process (e.g. MADV_PAGEOUT for oomd-style reclaim). |
| 447 | `memfd_secret` | `mem` | Create a memfd in a secretmem (encrypted, non-dumpable) region. |
| 450 | `set_mempolicy_home_node` | `mem` | Set the default NUMA node for `mmap` in a range. |
| 451 | `cachestat` | `mem` | Query page-cache statistics for a file range. |
| 453 | `map_shadow_stack` | `mem` | Allocate a shadow-stack region (CET; stub ENOSYS). |
| 462 | `mseal` | `mem` | Seal a memory range against future `mprotect`/`mmap` changes. |

## Event notification — `epoll`

| Nr | Syscall | Future module | What it does |
|----|---------|---------------|--------------|
| 300 | `fanotify_init` | `epoll` | Initialise a fanotify filesystem-event fd (stub ENOSYS). |
| 301 | `fanotify_mark` | `epoll` | Add/remove fanotify watches on files/mounts (stub ENOSYS). |

## Synchronization — `misc`

| Nr | Syscall | Future module | What it does |
|----|---------|---------------|--------------|
| 449 | `futex_waitv` | `misc` | Wait on multiple futexes at once (Wine/Proton, new runtimes; stub ENOSYS). |
| 454 | `futex_wake` | `misc` | Wake waiters on a futex address (new split futex API; stub ENOSYS). |
| 455 | `futex_wait` | `misc` | Block on a futex value (new split futex API). |
| 456 | `futex_requeue` | `misc` | Move futex waiters to another futex (new split futex API). |
| 471 | `rseq_slice_yield` | `misc` | Restartable-sequences time-slice yield hint. |
