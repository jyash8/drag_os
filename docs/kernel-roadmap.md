# DragOS Kernel Roadmap (Hardening + Sandboxed Firefox)

Saved: 2026-12-26 (kernel MD5 `48f8f13a1b8d6bfdc2444ba06457c270`, HEAD `feb8058` + uncommitted sandbox batch).

---

## Part 1 — Core Kernel Flaws (Browser Aside)

Ranked by **correctness & determinism first**, then **scalability, security, and Linux parity**.

### 1. Lock ordering & IRQ-inversion hygiene (`AGENTS.md §1`) — **Highest impact**
`lockdep` in `artifacts/chromium-mp12/uefi_mp12.log` flags real latent deadlocks:
- **IRQ inversion (line 834):** `'FRAME_ALLOCATOR'` (class 4) acquired both with IRQs enabled (`crates/kernel/src/memory/slab.rs:479`) and IRQs disabled (`crates/kernel/src/memory/space.rs:3655`).
- **6 lock cycles:**
  - line 1640: `FRAME_ALLOCATOR` (4, `memory/slab.rs:495`) → `CPUS[1]` (29, `tasks/wait.rs:831`)
  - line 1654: class 162 (`syscalls/mod.rs:652`) → `FRAME_ALLOCATOR` (4, `memory/slab.rs:495`)
  - line 1655: class 173 (`syscalls/mem.rs:592`) → `FRAME_ALLOCATOR` (4, `memory/slab.rs:495`)
  - line 1720: `CPUS[3]` (31, `smp.rs:4427`) → class 162 (`smp.rs:1629`)
  - line 1751: class 162 (`syscalls/mod.rs:652`) → class 173 (`syscalls/mem.rs:409`)
  - line 1950: `CPUS[1]` (29, `smp.rs:4427`) → class 162 (`smp.rs:1629`)
- **Goal:** Zero `LOCKDEP IRQ INVERSION` and zero `LOCKDEP CYCLE` warnings in CI. This removes the root cause behind intermittent multi-CPU wedges (`cpu0` silent 137s in `mp12`, `sys_mmap` `IF=0` stall, `fdatasync` sleep stall).

### 2. Demand-paged `execve` (eliminate 343 MB `vmalloc` reads)
- `crates/kernel/src/exec.rs` reads the entire executable into `vmalloc` via `read_whole()` and passes `_file_inode = None` to `load_image`.
- Concurrent `execve`s spike kernel RAM and OOM (observed in `mp11` `--no-zygote`), hammer the buddy allocator, and trigger massive `vmalloc` teardown shootdowns.
- **Goal:** Back ELF segments with file-backed demand-paged VMAs (reusing the DSO cache) for O(1) kernel RAM on `execve`.

### 3. Timer / `IF=0` liveness guarantee
- `apic.rs` now has `mfence` before `wrmsr(MSR_TSC_DEADLINE, dl)` and the `rdmsr(MSR_TSC_DEADLINE) != 0` guard (`[APIC-DISARM]` caught lost arms on CPU 0 in `mp9`–`mp12`).
- Yet `mp12` still hit `cpu0` silent for 137s at `TICKS=5137` (`tid=28`, `last_syscall=202` `futex`, `wait_on=0x0`, `timer_armed=0x808cfdada`).
- **Goal:** Root-cause the remaining `cpu0` silent-tick path, enforce bounded `IF=0` sections across all spinlock/syscall paths, and consider decoupling global `TICKS` from a single CPU.

### 4. Unify `pid` and `tid` ID spaces
- Separate `next_pid()` / `next_tid()` counters mean thread-group leader `tid != pid` (noted in `docs/TODO.md` and `crates/kernel/src/syscalls/seccomp.rs:410`).
- **Goal:** Single task ID space matching Linux (`getpid() == gettid()` for single-threaded processes), fixing `/proc/<pid>/task`, signals, `wait4`, `seccomp` `USER_NOTIF` supervisor attribution, and debugging logs.

### 5. Scheduler robustness & CPU-state isolation
- Rare `[run-cpu]` double-dispatch (`probe_run47`; diag armed in `smp.rs:1185`).
- Eliminate remaining nested `&mut CpuState` aliasing paths and keep `sched_state` transitions strictly aligned with the Verus model.

### 6. Security & sandbox completion
- **Already landed & QEMU-verified (`seccomp_probe`, `cgroup_probe`, `bwrap_sec_probe`, `ltp_cred` PASS):**
  - Real `SECCOMP_SET_MODE_STRICT` allowlist (`read`, `write`, `rt_sigreturn`, `exit`, `exit_group`).
  - Fixed `SECCOMP_RET_LOG` (`0x7ffc_0000`) & `SECCOMP_RET_TRACE` (`0x7ff0_0000`, fail-closed) + Verus pin match (`54/54`).
  - Expanded 19-bit capability model + `CapabilitySet` + `cap_bounding`/`cap_ambient` wired on `Process`, `PR_CAPBSET_*`, `sys_capget`/`sys_capset`, and `recompute_caps` ambient reset.
  - Landlock ABI v1 foundation (`444–446`: returns ABI version `1`, honest `ENOSYS` until VFS enforcement).
  - Cgroup v2 lock-free `cpu_throttled` hooked into `Thread::is_stopped()`.
- **Remaining:**
  - Wire Landlock ruleset enforcement into VFS `open`/`unlink`/`rename`/`mkdir`/`rmdir`.
  - Wire `CapabilitySet` checks into remaining privileged syscalls (net, `chroot`, `ptrace`, `kill`) + file capabilities (`security.capability` xattr).
  - Cgroup v2: wake-up timer for `cpu.max` unthrottling, `subtree_control` visibility gating (updating `initrd/cgroup_probe.c` accordingly), `io`/`cpuset` controllers.
  - Real `vfat`/FAT32 mount support (currently a shim) and remaining `/proc` gaps.

### 7. Testability, CI, and warning hygiene
- Clean up the **182 compiler warnings** (e.g. `drop(p)` on `&mut Process` in `tasks.rs:4578`, unused `Result`s on `dsp_flush()`, dead code).
- Gate temporary diagnostics (`[tick-watch]`, `[ep4scan]`, `[ux*]`, `SPIN_HOLDER_*`, `[cl4]`, `[blk-*]`, `[APIC-DISARM]`) behind a single feature flag so clean builds stay fast and quiet.
- Run a consistent host-only gate on every commit: `build-kernel`, `verify-verus-pins.sh`, Verus specs, and core guest probes.

---

## Part 2 — What Is Needed to Run Firefox With Its Sandbox Enabled

Firefox's Linux content sandbox layers **user/mount/pid/net/ipc namespaces**, **filesystem chroot/pivot**, **`seccomp-bpf`**, and **`prctl`/caps/rlimits**. DragOS already passes `seccomp_probe`, `cgroup_probe`, `bwrap_sec_probe`, and `ltp_cred`, so the foundation is strong — here is what Firefox's sandbox specifically needs beyond Part 1:

### A. `seccomp-bpf` completeness (critical for Firefox content/GPU/socket sandboxes)
1. **`SECCOMP_RET_TRAP` → synchronous `SIGSYS` delivery with full `siginfo_t`:** Firefox's sandbox broker traps blocked syscalls via `SIGSYS` (`si_code = SYS_SECCOMP`, `si_syscall`, `si_arch`, `si_errno`, `si_call_addr`) and handles them in userspace with `rt_sigreturn` (must preserve/restore modified `rax` and `ucontext_t` registers accurately).
2. **`SECCOMP_FILTER_FLAG_TSYNC` + multi-filter chaining:** verify filter evaluation order (lowest action value wins across stacked filters) and `TSYNC` behavior when threads are spawned concurrently or parked.
3. **`SECCOMP_FILTER_FLAG_SPEC_ALLOW` (0x4) & `SECCOMP_FILTER_FLAG_LOG` (0x2):** currently defined as constants; `SECCOMP_SET_MODE_FILTER` still rejects them with `EINVAL`. Accept/handle them cleanly (at minimum `LOG` for `SECCOMP_RET_LOG` and honest handling for `SPEC_ALLOW`).
4. **`SECCOMP_RET_USER_NOTIF` reliability:** depends on unified `pid`/`tid` (Part 1 §4) so supervisor `NOTIF_ID_VALID` / fd-injection tracks the real thread.
5. **Strict `PR_SET_NO_NEW_PRIVS` enforcement:** verify `execve` honors `no_new_privs` (never elevates `euid`/`egid` on setuid/setgid binaries or adds capabilities).

### B. User, mount, PID, and network namespaces (Firefox Level 1–4 sandbox)
1. **Unprivileged user namespace creation (`CLONE_NEWUSER`):** Firefox forks content processes into a new userns, writes `/proc/self/setgroups` (`deny`), `/proc/self/uid_map`, and `/proc/self/gid_map`. Verify permission checks inside a mapped userns treat mapped uid `0` as `CAP_SYS_ADMIN` *only* over resources owned by that namespace — never the host root.
2. **Mount namespace + `pivot_root` + bind-mount flags:** Firefox isolates the content filesystem using `CLONE_NEWNS`, `MS_PRIVATE | MS_REC`, bind mounts (`MS_BIND`), `MS_RDONLY` remounts, and `MS_NOSUID | MS_NODEV | MS_NOEXEC`. Verify read-only bind mounts and `noexec`/`nosuid` are **actually enforced** at `open`/`mmap(PROT_EXEC)`/`execve` time.
3. **PID namespace (`CLONE_NEWPID`) edge cases:** `init` (PID 1) inside the child ns signal immunity, `/proc` re-mounted inside the child ns showing *only* namespace-local PIDs, and clean reaping when PID 1 exits.
4. **Network namespace (`CLONE_NEWNET`):** content processes get an empty netns (loopback only or none) so all networking must go through the broker/socket process. Ensure `AF_UNIX` sockets created before `unshare(CLONE_NEWNET)` still communicate across namespaces.
5. **IPC namespace (`CLONE_NEWIPC`):** isolate SysV shm/sem/msg and POSIX mqueues so sandboxed content processes cannot attach to host/other-tab IPC objects.

### C. Process isolation, credentials, and resource limits
1. **`PR_SET_DUMPABLE(0)`:** verify `/proc/self/*` permissions, `ptrace` attachment blocking, and core-dump suppression when non-dumpable.
2. **`PR_SET_PDEATHSIG`:** ensure sandboxed children reliably die when the parent/broker exits.
3. **`PR_CAPBSET_DROP` + full capability drop:** Firefox drops all capabilities in content processes (also finish the `CapabilitySet` enforcement in Part 1 §6 so dropping `CAP_NET_*`/`CAP_SYS_PTRACE`/`CAP_SYS_CHROOT` actually restricts syscalls).
4. **Real `RLIMIT_*` enforcement:** `RLIMIT_NOFILE`, `RLIMIT_AS`, `RLIMIT_NPROC`, `RLIMIT_CORE`, and `RLIMIT_FSIZE` (Firefox uses `prlimit64`).
5. **`memfd_create` seals (`F_ADD_SEALS` / `F_GET_SEALS`):** Firefox shares font/IPC/graphics buffers across sandbox boundaries via sealed `memfd`s (`F_SEAL_SEAL`, `F_SEAL_SHRINK`, `F_SEAL_GROW`, `F_SEAL_WRITE`). Verify write/truncate/writable-`mmap` are rejected once sealed.
6. **`SCM_RIGHTS` & `close_range`:** ensure fd passing over `AF_UNIX` never leaks unintended fds, respects `O_CLOEXEC`, and never violates lock order.
7. **Unified `pid`/`tid` (Part 1 §4):** required for Firefox's sandbox thread enumeration (`/proc/self/task`), crash reporter, and `tgkill`/`tsync`.

### D. Optional / progressive hardening
1. **Landlock (`444–446`) VFS enforcement:** not strictly required (Firefox falls back cleanly on `ENOSYS`), but completes modern Linux sandbox parity.
2. **Yama-style `ptrace_scope`:** blocks same-uid content processes from `ptrace`-attaching to siblings or the parent broker.
3. **Full `chroot` + `/proc` hidepid:** hide other processes' `/proc/<pid>` entries from sandboxed content processes.

---

## Shortest Execution Order
1. **Zero `lockdep` warnings** (fix the IRQ inversion + 6 cycles in `uefi_mp12.log`).
2. **Root-cause `cpu0` silent tick (`mp12`: `TICKS=5137`, `tid=28`, `futex`)**.
3. **Demand-paged `execve`** (stop reading whole binaries into `vmalloc`).
4. **Unify `pid`/`tid`** (unblocks clean `/proc`, `USER_NOTIF`, and Firefox/Chromium process tracking).
5. **Firefox sandbox checklist:** `SECCOMP_RET_TRAP` `SIGSYS` `siginfo_t`/`ucontext_t` round-trip, `SPEC_ALLOW`/`LOG` flags, sealed `memfd` enforcement, `MS_RDONLY`/`MS_NOEXEC`/`MS_NOSUID` enforcement, and `CapabilitySet` enforcement in privileged syscalls.

---
**See also:** [`README.md`](README.md) · [`TODO.md`](TODO.md) · [`debugging-and-audits.md`](debugging-and-audits.md) · [`tooling.md`](tooling.md) · [`../STATUS.md`](../STATUS.md)
