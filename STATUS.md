# STATUS — DragOS (living snapshot, ≤50 lines; detail in docs/TODO.md)

## Current Focus
- **`mywima_chromium` (`mywima-chromium4`):** Fedora Chromium 141 (`--ozone-platform=wayland`) connects to `mywima --kms`, maps window (`mapped: 1`, `renders=78..85`), clean exit in `33.18s` (0 panics/deadlocks).
- **Firefox 159 (`firefox_headless --gl`, `firefox-check6`):** FULL multi-process tree (`pid=5` ~40 threads + `7/9/10/11/13`), HTTP/2 200, `tlb-diag rounds=158410 timeouts=0`, 0 panics/deadlocks; hit 90s wait (`pid=12` RDD `MOZ_CRASH(98)` with reporter fd `-1`).
- **FULL SANDBOXED `chromium_fedora_probe` (`uid=1000:1000`, NO `--no-sandbox`/`--disable-*`):** **PASS in `15.97s`!** (`perf-bench1` release kernel `e4bed577...`, `boot=6.70s`, **2.3× faster** than `28.04s` `diag lockdep` baseline, `7,622` vs `26,925` debugcon lines).
- **Multi-process `chromium_probe`:** PASS (`29.08s`). **Sandbox batch:** `seccomp_probe`, `cgroup_probe`, `bwrap_sec_probe`, `ltp_cred` ALL PASS. **Network probes:** ALL PASS.
- **Demand-paged `execve` (`crates/kernel/src/exec.rs:308-416`):** wired existing `parse_elf_image` + `load_elf_demand` (with `#!` peek & eager fallback for static PIE); **`chromium_fedora_probe` PASS in `17.03s`** (`demand-exec1`, 0 whole-binary `vmalloc` reads, 0 panics/deadlocks).
- **`FRAME_ALLOCATOR` IRQ-safety + unified `pid`/`tid` (`memory/mod.rs`, `tasks.rs`, `tasks/wait.rs`, `syscalls/proc.rs`):** `FrameAllocLock` → IRQ-masking `SpinLock`; `next_pid()` → `NEXT_TID` (every leader has `pid == tid`). **`chromium_fedora_probe` with `diag lockdep`: PASS (`20.00s`), `LOCKDEP COUNT = 0`!**
- **Current kernel MD5:** `ee137c9e4a7a2267970a8731417d11ae` (`diag lockdep`; deployed & repacked into `esp_fat32.img`).

## Fixed this session (uncommitted on `feb8058`)
- **Perf + `DSO_CACHE` IRQ fix (`dsocache.rs:38-55`, `syscalls/{mod,fsio,mem,net}.rs`):** switched `DSO_CACHE`/`FRAME_TO_KEY` from `RawSpinLock` to IRQ-masking `SpinLock` (fixed `mywima_chromium` same-CPU deadlock `134 -> 313/106`), made `DSO_HITS` `AtomicU64`, and gated hot-path syscall/VFS logging behind `trace_syscalls`.
- **UDP `getsockname()` v4-mapped IPv6 (`crates/kernel/src/syscalls/net.rs:7427-7466`):** when a connected UDP socket has no smoltcp local address, resolve source from `peer` (`::ffff:127.0.0.1` / `::ffff:10.0.2.15`) instead of `::` (fixed Firefox 159 glibc `getaddrinfo` `IN6_IS_ADDR_V4MAPPED` abort).
- **`/proc/<pid>/maps` `try_lock` retry (`crates/kernel/src/fs/procfs.rs:833-855`):** retry `target`/`vmas` `try_lock` (1024 spins) instead of returning `""` EOF before `[stack]` (fixed Firefox 159 `pthread_getattr_np` `MOZ_RELEASE_ASSERT(!res)` crash).
- **`SIGSYS` `siginfo_t` (`syscalls/mod.rs:942-953`, `tasks.rs:4626-4647`):** populated Linux `_sifields._sigsys` (`si_call_addr` @ 16, `si_syscall` @ 24, `si_arch` @ 28) on `SECCOMP_RET_TRAP` without growing `SigInfo`.
- **Seccomp `BPF_JA` & `BPF_X` (`crates/kernel/src/syscalls/seccomp.rs:719-746`):** `BPF_JA` jumped by `insn.jt` (`0`) instead of `insn.k`, breaking Chromium's 650-insn `seccomp-bpf` BST and trapping `mprotect`/`write`/`rt_sigreturn`/`rt_sigaction`. Also implemented `BPF_X` operand selection for `JEQ`/`JGT`/`JGE`/`JSET`.
- **Full Chromium sandbox support (`fprobe_sb1` → `fprobe_sb15`):**
  - `misc.rs:1971-1982`: accept `SECCOMP_FILTER_FLAG_LOG` (`0x2`) and `SECCOMP_FILTER_FLAG_SPEC_ALLOW` (`0x4`); fixed `listener_fd` leak on `TSYNC | NEW_LISTENER` `EBUSY`.
  - `tasks.rs:498-545`, `proc.rs`: preserve `r10` (`arg4`) in `build_child_kernel_stack` for `clone`/`clone3` children.
  - `fs/procfs.rs:1314-1428`: expose `/proc/self/fdinfo` and `/proc/<pid>/fdinfo` as directories (needed by `DropFileSystemAccess` `chroot`).
  - `proc.rs:779-786`, `misc.rs:2402-2414`: grant `CAP_ALL` to `caps`/`cap_effective`/`cap_permitted`/`cap_bounding` on `clone/unshare(CLONE_NEWUSER)`.
  - `fs/procfs.rs:1833-1859`: don't revoke userns owner caps when writing `uid_map`/`gid_map` (`1000 -> 1000`).
  - `tasks.rs:1010-1016`, `proc.rs:789-794`, `fsio.rs:2619-2762`: `CLONE_FS` `root`/`cwd` propagation from helper child to parent (`fs_parent`).
  - `fsio.rs:1110-1229`, `fsio/stat.rs:280-300`: relative `openat`/`fstatat`/`statx` against an open `dirfd` bypass `Process.root` (needed by `CountOpenFds` / `thread_helpers` after `chroot`).
- **`tmpfs::TmpFsNode.inner` (`fs/tmpfs.rs:6-28,741-775`):** changed to `RawSpinLock` (`fprobe_mp1` `DSO_CACHE` deadlock) and dropped `self.inner` before locking children in `stat()` (`fprobe_sb12`).
- **`sys_pread64` / `sys_pwrite64` (`fsio.rs:4723-4860`):** drop `file.lock()` before `read_at`/`write_at` (`fprobe_mp2` `DSO_CACHE` deadlock).
- **Compiler warnings `188 -> 57`** (0 in `kernel-sync`, `kernel-drivers`, `kernel-ipc`; fixed dead `uaccess` fixup stores in `interrupts.rs:330-350` via `set_saved_rip`).
- **`lockdep.rs` `HELD_TID` tracking:** eliminates cross-thread preemption false cycles.
- **Roadmap hardening (uncommitted, partial):** cleaned 19 warnings in the listed files (`drivers/drm/mod.rs`, `v4l2.rs`, `pcm.rs`, `keyring`, `linuxkpi/{e1000,irq,timer}`, `io_uring.rs`); `cargo check` now reports 37 warnings (was 60). `cgroup.rs` + `cgroup_probe.c` add `subtree_control` visibility gating, `io`/`cpuset` controllers, and a `cpu.max` unthrottle tick. Added Landlock policy/domain helpers and VFS hook design (`artifacts/landlock-vfs-hooks.md`), plus lockdep IRQ audit (`artifacts/LOCKDEP-IRQ-AUDIT.md`). See `artifacts/roadmap-hardening-report.md`.
- **Roadmap verification pending:** `cgroup_probe` was not built or run in QEMU; Verus needs the missing `1.99.1` toolchain; demand-paged `execve` and new Verus specs are still to do.
- **`#PF` `sti`/`cli` around `dispatch_demand_fault()` (`crates/kernel/src/interrupts.rs:1726-1743`):** `#PF` entered with `IF=0` (interrupt gate), so a contended `BLK_DEV` (`SleepMutex`) spun forever with `IF=0` on CPU 0, freezing `TICKS` and deadlocking the `blk-park` holder waiting on `TICKS + 2` (`mp12`/`mp18`). Re-enables IRQs when `cpu_flags & 0x200 != 0` and restores `cli()` before `swapgs` + `iretq`.
- **Unix `recvmsg` ring-wrap copy-out (`crates/kernel/src/syscalls/net.rs:6061`):** fixed destination from `b` to `(b as *mut u8).add(copied)` (fixed `VALIDATION_ERROR_ILLEGAL_MEMORY_RANGE` on ~178 KB Mojo `CommitNavigation`).
- **Disabled `[mo]` hot-path debugcon spam** (`crates/kernel/src/syscalls/net.rs`) and removed `--v=1` from `test_runner.rs:1967` (dropped multi-process runtime from 150s+ timeout to **`29.08s`**).
- **`lapic_timer_rearm` / `lapic_timer_start` (`apic.rs:219-269`):** `mfence` before `wrmsr(MSR_TSC_DEADLINE)` + `rdmsr(...) != 0` re-arm guard.
- **Sandbox batch:** real `SECCOMP_SET_MODE_STRICT` allowlist, fixed `SECCOMP_RET_LOG` (`0x7ffc_0000`) + Verus pin (`54/54`), 19-bit `CapabilitySet` + `cap_bounding`/`cap_ambient` + `recompute_caps` reset, Landlock ABI v1 foundation (`444–446`), lock-free cgroup v2 `cpu_throttled` in `Thread::is_stopped()`.
- Earlier: `vmalloc::vfree` shootdown storm (132× fewer IPIs), `sys_fsync` lock order, `validate_user_range()`, `net::poll()` lost-wakeup, `IP_RECVERR`, `ipv6_source_for()`, `next_present_pt_va`, `/etc/nsswitch.conf`.

## Latest results (`a66e06d6a22d73f13cf6ce412e3f1ef4`)
- `chromium_probe` (`probe_mp20`, **multi-process**): **PASS** (`29.08s`, `found=[true, true]`, `CHROME_RC=0`, `tlb-diag rounds=3367 timeouts=0`, 0 panics, 0 deadlocks, 0 `SAME-CPU REENTRY`, 0 `VALIDATION_ERROR`).
- `probe_mp19` (pre-cleanup, with `[mo]` spam + `--v=1`): 0 panics/deadlocks/`VALIDATION_ERROR`/`kCrash`/`ERR_ABORTED`; `pid=12` fetched `https://example.com/`; `pid=14` ran JS (`chrome://omnibox-popup.top-chrome/`); timed out at 150s solely from 12 MB `[mo]` logging.
- `scripts/verify-verus-pins.sh`: **PASS** (`checked=54 mismatched=0 notes=8`).

## Known open bugs (roadmap in `docs/kernel-roadmap.md`)
1. `LOCKDEP` IRQ inversions (`FRAME_ALLOCATOR`, `dsocache`) & cycles in `uefi_mp20.log` (see `docs/kernel-roadmap.md`).
2. Rare `space.rs:1932` PTL slot-lock `SAME-CPU REENTRY` (seen in `mp17`; not reproduced in `mp19`/`mp20`).
3. Intermittent `fdatasync` sleep stall; Fedora Chromium shutdown `INT3`; rare `[run-cpu]` double-dispatch.

## Next Step
1. Clean up remaining temporary diagnostics (`[exg-ring]`, `[exit_group]`, `[prlimit-efault]`, `[cowfail-dump]`, `[ux*]`, `[netsys]`, `[APIC-DISARM]` log, `[enable-logging=stderr]`).
2. Re-verify `chromium_probe` (repeatability) + network probes + sandbox probes + `verify-verus-pins.sh` on clean build.
3. Work through `docs/kernel-roadmap.md` (`lockdep` warnings, demand-paged `execve`, unified `pid`/`tid`).
