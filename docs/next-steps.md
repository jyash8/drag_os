# DragOS — Remaining Kernel Work (Next Steps)

Snapshot saved: 2026-12-26 (after `mywima_chromium` fullscreen pixel-verified pass, `chromium_fedora_probe` `15.97s` release bench, and `DSO_CACHE`/`FRAME_TO_KEY` IRQ-masking `SpinLock` fix).

> **Completed:** Demand-paged `execve` is now wired and QEMU-verified (`chromium_fedora_probe` PASS in `17.03s`, kernel `3cdfdc525380c1f246a8ca3ff1f74b6e`).

## 1. Core Correctness & Reliability
- **`FRAME_ALLOCATOR` IRQ-safety (`LOCKDEP`):**
  - `DSO_CACHE` and `FRAME_TO_KEY` are now IRQ-masking `SpinLock`s and `DSO_HITS` is `AtomicU64`.
  - `FRAME_ALLOCATOR` (`crates/kernel/src/memory/mod.rs`) is still a `RawSpinLock` leaving `IF=1` during holds. Convert to `RawSpinLock::lock_irq` (or `SpinLock`) and clear the `FRAME_ALLOCATOR`/`CPUS`/`SCHEDULER` lockdep cycles documented in `artifacts/LOCKDEP-IRQ-AUDIT.md`.
- **Remaining rare SMP/scheduler flakes:**
  - `space.rs:1932` PTL slot-lock `SAME-CPU REENTRY` (seen in `mp17`, not reproduced since).
  - Intermittent `fdatasync` sleep stall and rare `[run-cpu]` double-dispatch (`probe_run47`).
  - Timer/`IF=0` liveness: verify the `cpu0` silent-tick path (`mp12`) cannot recur.

## 2. Performance & Staging Hygiene
- **Remaining unconditional debugcon spam (~7.6k lines in `perf-bench1`):**
  - Gate `[exg-ring]`, `[ffopen]`, `[futex-wait/wake/woke]`, `sys_recvmsg:`, `[ffppoll6]`, `[uxclose]`, `[poll6-park]`, `[ffclose]`, `[fflock]`, `[prlimit-efault]`, `[cowfail-dump]` behind `diag` / `trace_syscalls`.
- **Stage Firefox 159 & `fbcap` in `scripts/build-fs.sh`:**
  - Firefox 159 and `/usr/lib/librt.so.1` were injected directly into `disk.img` (and `/usr/bin/fbcap` is missing). Add them to `scripts/build-fs.sh` so future `build-fs` runs preserve them.

## 3. Linux Parity & Sandbox Completion
- **Unify `pid` and `tid` ID spaces:** single task ID space matching Linux (`getpid() == gettid()` for single-threaded processes), fixing `/proc/<pid>/task`, `wait4`, signals, and `seccomp` `USER_NOTIF`.
- **Landlock VFS enforcement:** policy core (`LandlockDomain` + helpers) is in `crates/kernel/src/syscalls/landlock.rs`. Still needs ruleset fds, per-task domain storage, and wiring into `fsio.rs` (`open`/`unlink`/`rename`/`mkdir`/`rmdir`) per `artifacts/landlock-vfs-hooks.md`.
- **Capability & mount-flag enforcement:** enforce `CapabilitySet` in remaining privileged syscalls (`net`, `chroot`, `ptrace`, `kill`) + `security.capability` xattrs; verify `MS_RDONLY`/`MS_NOEXEC`/`MS_NOSUID` and sealed `memfd` enforcement.
- **Real `vfat`/FAT32 mount support** (currently a shim).
- **Firefox 159 follow-ups:** investigate why RDD child (`pid=12`) sees reporter fd `-1` in `SetRemoteDataDecoderSandbox`, and test `firefox_headless --gl` with a longer timeout / `mywima` Wayland launch.
- **Sandboxed `mywima_chromium`:** run without `--no-sandbox` (requires `/run/user/0` socket permissions or a `uid=1000` `mywima` session).

## 4. Verification & Code Hygiene
- **Runtime-test new `cgroup_probe`** (`subtree_control` visibility gating, `io`/`cpuset`, `cpu.max` unthrottle tick) and execute Landlock/cgroup unit tests.
- **Verus specs:** install the `1.99.1-x86_64-unknown-linux-gnu` toolchain to unblock adding new models in `crates/kernel-spec/`.
- **Clean up remaining ~35–38 compiler warnings** (down from 188).

---
**See also:** [`README.md`](README.md) · [`kernel-roadmap.md`](kernel-roadmap.md) · [`debugging-and-audits.md`](debugging-and-audits.md) · [`tooling.md`](tooling.md) · [`../STATUS.md`](../STATUS.md)
