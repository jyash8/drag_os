# DragOS — Remaining Work (Next Steps)

Snapshot updated: **2026-12-27** (kernel MD5 `2e33d56a7adf70c2ad16b46cfe6e1280`, default release build **0 warnings**).

> **Completed & verified since 2026-12-26:**
> - **OOM killer:** `crates/kernel/src/memory/oom.rs` (`oom_badness`, PID 1 / `-1000` immunity, lock-safe `try_lock()` victim scan + `SIGKILL`), `Process.oom_score_adj` (inherited on fork), `/proc/<pid>/oom_score{,_adj}` & `oom_adj` (plus `/proc/self/*`), `filemmap.rs` fallback wiring, `initrd/oom_probe.c` (**12/12 PASS**, `6.84s`).
> - **`SECCOMP_RET_TRAP` `REG_RAX` fix:** `crates/kernel/src/syscalls/mod.rs:973-975` now passes `sys_no` (matching Linux `syscall_rollback`) instead of `-ENOSYS` — eliminated all Firefox `syscall 18446744073709551578` seccomp violations (`seccomp_probe` **PASS**, `7.22s`).
> - **Sandboxed Chromium:** `chromium_fedora_probe` **PASS** in `13.92s` (full sandbox, `uid=1000:1000`).
> - **Sandboxed Firefox (partial):** `firefox_sandbox` (`FFH_SANDBOX=1 --gl`, all 6 sandboxes ON) launches full process tree + **HTTP/2 200** with **0** `seccomp sandbox violation` lines (screenshot/exit still exceeds `FFH_WAIT_SECS=60`).
> - **cgroup fix:** `dentry_remove_prefix("/sys/fs/cgroup/")` clears stale `DENTRY_CACHE` entries on `subtree_control` writes; `cgroup_probe` **PASS (13/13, `6.85s`)**.
> - **Landlock VFS enforcement, capabilities & mount flags:** wired into `syscalls/fsio.rs`, `exec.rs`, `net.rs`, `proc.rs`, `signal.rs`, `tasks.rs`.
> - **Earlier verified:** demand-paged `execve`, `FRAME_ALLOCATOR`/`DSO_CACHE`/`FRAME_TO_KEY` IRQ-safe `SpinLock`s (`LOCKDEP COUNT = 0`), unified `pid`/`tid`, `fbcap.c` + Firefox/`librt.so.1` staging in `scripts/build-fs.sh`, Verus `0.2026.12.23.ee52eac` (`1.100.1`, `shootdown.rs` `34 verified, 0 errors`, pins `54/54`), 0 release compiler warnings.

---

## 1. Immediate / Uncommitted Hygiene
- [ ] **Commit & push the verified batch** (~30 modified/new source files: Landlock VFS, caps/mount flags, `SpinLock` `holder_ready` + `my_tid`/`saved_if` reentry diag, `cgroup` `dentry_remove_prefix`, OOM killer + `/proc/<pid>/oom_score*`, `SECCOMP_RET_TRAP` `REG_RAX` fix, `fbcap.c`, `oom_probe.c`, `firefox_sandbox`, 0-warning cleanup). **Exclude** untracked `esp/efi/boot/test_mode` (test-harness flag file).
- [ ] **Add `initrd/landlock_probe.c`** + a `test_runner.rs` case, add it to both probe lists in `scripts/build-fs.sh`, and verify Landlock VFS enforcement in QEMU.
- [ ] **Run Landlock/cgroup unit tests** on host/guest.

## 2. Browser & Sandbox Follow-ups
- [ ] **`firefox_sandbox` screenshot/exit tail:** raise `FFH_WAIT_SECS` and diagnose why headless screenshot/exit still exceeds 60s under emulation with all 6 sandboxes enabled.
- [ ] **Firefox RDD sandbox fd `-1`:** investigate why the RDD child sees reporter fd `-1` in `libmozsandbox.so` `SetRemoteDataDecoderSandbox` (`MOZ_CRASH(98)`).
- [ ] **Sandboxed `mywima_chromium`:** run without `--no-sandbox` (needs `/run/user/0` socket permissions or a `uid=1000` `mywima` session).
- [ ] **Chromium `Unexpected SIGSYS received.` flake:** seen once during a stalled `chromium_fedora_probe` run (subsequent clean run passed in `13.92s`). Also check Chromium's non-fatal `Failed to adjust OOM score ... Input/output error (5)`.
- [ ] **CJK/Arabic fonts in `scripts/build-fs.sh`:** currently render as tofu boxes on `example.com`.

## 3. Reliability, SMP & Daily-Driver Kernel Work
- [ ] **Monitor `space.rs:1933` `SAME-CPU REENTRY`:** diagnostic (`my_tid` + `saved_if`) is armed in `crates/kernel-sync/src/spinlock.rs:192-209`. Wait for any future hit to classify nested reentry vs CPU migration (`chromium_fedora_probe` passed 4/4 after adding the diagnostic, ruling out stale-holder metadata earlier).
- [ ] **Rare scheduler/IO flakes:**
  - Intermittent `fdatasync` sleep stall.
  - Rare `[run-cpu]` double-dispatch (`probe_run47`; diag armed in `smp.rs`).
  - Confirm `cpu0` silent-tick path (`mp12`) cannot recur.
- [ ] **OOM killer runtime stress & swap:** `/proc` + scoring API is verified (`oom_probe` 12/12 PASS), but actual RAM-exhaustion kill + recovery has not yet been stress-tested in QEMU. Swap is not implemented.
- [ ] **`security.capability` xattrs:** xattr store still only supports `user.*`.
- [ ] **Filesystem durability & FAT32:**
  - Real `vfat`/FAT32 mount support (currently a shim returning an empty directory).
  - Verify ext4 journal replay / crash recovery and idle dirty writeback.
- [ ] **Suspend/resume & power management:** implement `S3` suspend/resume and CPU C-state/frequency idling (full shutdown/sync/ACPI poweroff already works via `sys_reboot`).

## 4. Formal Verification (Verus)
- [ ] **Add new Verus models** in `crates/kernel-spec/` (Verus `0.2026.12.23.ee52eac` + toolchain `1.100.1-x86_64-unknown-linux-gnu` is installed and working):
  - Landlock domain stacking & path-restriction enforcement.
  - cgroup v2 `subtree_control` / `pids.max` / `memory.max` accounting.
  - OOM killer victim selection & immunity invariants (PID 1, `-1000`).
  - Demand-paged `execve` mapping/fault lifetime.
- [ ] Keep `scripts/verify-verus-pins.sh` (`54/54`) and `scripts/verify-drm-pins.sh` green whenever pinned constants change.

---
**See also:** [`README.md`](README.md) · [`handoff-next-agent.md`](handoff-next-agent.md) · [`kernel-roadmap.md`](kernel-roadmap.md) · [`debugging-and-audits.md`](debugging-and-audits.md) · [`tooling.md`](tooling.md) · [`../STATUS.md`](../STATUS.md)
