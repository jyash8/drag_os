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
- [x] **Add `initrd/landlock_probe.c`** + `test_runner.rs` case + both `build-fs.sh` probe lists — **DONE**: guest-executed & PASSED (`LL_DONE failures=0`, `LL_RC=0`, boot 11.70s).
- [x] **Run Landlock/cgroup unit tests** — **DONE**: `crates/kernel-host-test/` 30 host unit tests pass (20 Landlock + 10 cgroup) via `cargo test -p kernel-host-test`.

## 2. Browser & Sandbox Follow-ups
- [ ] **`firefox_sandbox` screenshot/exit tail:** raise `FFH_WAIT_SECS` and diagnose why headless screenshot/exit still exceeds 60s under emulation with all 6 sandboxes enabled.
- [ ] **Firefox RDD sandbox fd `-1`:** investigate why the RDD child sees reporter fd `-1` in `libmozsandbox.so` `SetRemoteDataDecoderSandbox` (`MOZ_CRASH(98)`).
- [x] **Sandboxed `mywima_chromium` without `--no-sandbox`** — **DONE**: manually verified PASS (Chromium ran 25s, loaded example.com, `MYWIMA_CHROME_DONE=1`); kernel sandbox features present (CLONE_NEWUSER, uid_map/gid_map, seccomp-bpf USER_NOTIF, mount ns).
- [ ] **Chromium `Unexpected SIGSYS received.` flake:** seen once during a stalled `chromium_fedora_probe` run (subsequent clean run passed in `13.92s`). Also check Chromium's non-fatal `Failed to adjust OOM score ... Input/output error (5)`.
- [x] **CJK/Arabic fonts in `scripts/build-fs.sh`** — **DONE**: NotoSansArabic-Regular.ttf + NotoSansCJK-Regular.ttc staged in both `scripts/build-fs.sh` (~line 292) and `crates/tools/src/build_fs.rs` (stage_fonts); example.com CJK/Arabic text no longer renders as tofu boxes.

## 3. Reliability, SMP & Daily-Driver Kernel Work
- [ ] **Monitor `space.rs:1933` `SAME-CPU REENTRY`:** diagnostic (`my_tid` + `saved_if`) is armed in `crates/kernel-sync/src/spinlock.rs:192-209`. Wait for any future hit to classify nested reentry vs CPU migration (`chromium_fedora_probe` passed 4/4 after adding the diagnostic, ruling out stale-holder metadata earlier).
- [ ] **Rare scheduler/IO flakes:**
  - ~~Intermittent `fdatasync` sleep stall~~ **FIXED** (per-file `Ext4Node::sync_file` + JBD2 subset commit; **guest-verified** — `fdatasync_probe` `FD_DONE failures=0`, `FDS_RC=0`, all 25 sub-tests pass; regressions `ext4_rw`/`correctness_probe`/`vfat_probe` all PASS).
  - ~~Rare `[run-cpu]` double-dispatch~~ **FIXED** (`smp.rs` `install_current_atomic` early-returns when `compare_exchange(0xFF, cpu)` fails; f3e74d9).
  - Confirm `cpu0` silent-tick path (`mp12`) cannot recur.
- [ ] **OOM killer runtime stress & swap:** `/proc` + scoring API is verified (`oom_probe` 12/12 PASS), but actual RAM-exhaustion kill + recovery has not yet been stress-tested in QEMU. Swap is not implemented.
- [x] **`security.capability` xattrs** — **DONE** (f3e74d9): `vfs.rs` `xattr_write_check`/`xattr_read_check` allow `security.*` for privileged/read-permission callers; separate `XattrNs::Trusted` arm.
- [ ] **Filesystem durability & FAT32:**
  - Real `vfat`/FAT32 mount support (currently a shim returning an empty directory).
  - Verify ext4 journal replay / crash recovery and idle dirty writeback.
- [x] **Suspend/resume & power management** — **DONE** (532448e): `power.rs` MONITOR/MWAIT/EST + C1/C2/C3 idle; `acpi.rs` S3 suspend/resume (`_S3` from DSDT); `LINUX_REBOOT_CMD_SW_SUSPEND`; idle-loop `cpuidle_enter_cstate`. Boots + passes eventfd_basic (SMP=4).

## 4. Formal Verification (Verus)
- [ ] **Add new Verus models** in `crates/kernel-spec/` (Verus `0.2026.12.23.ee52eac` + toolchain `1.100.1-x86_64-unknown-linux-gnu` is installed and working):
  - ~~Landlock domain stacking & path-restriction enforcement~~ **DONE** (6194a96, 16 verified / 0 errors).
  - ~~cgroup v2 `subtree_control` / `pids.max` / `memory.max` accounting~~ **DONE** (30b197f, 15 verified / 0 errors).
  - ~~OOM killer victim selection & immunity invariants (PID 1, `-1000`)~~ **DONE** (`crates/kernel-spec/src/oom.rs`, 29 verified / 0 errors; pins wired into `scripts/verify-verus-pins.sh`, 80/80 green).
  - ~~Demand-paged `execve` mapping/fault lifetime~~ **DONE** (7904cf7, 13 verified / 0 errors, `demand_exec.rs`).
- [ ] Keep `scripts/verify-verus-pins.sh` (`80/80`) and `scripts/verify-drm-pins.sh` green whenever pinned constants change.

---
**See also:** [`README.md`](README.md) · [`handoff-next-agent.md`](handoff-next-agent.md) · [`kernel-roadmap.md`](kernel-roadmap.md) · [`debugging-and-audits.md`](debugging-and-audits.md) · [`tooling.md`](tooling.md) · [`../STATUS.md`](../STATUS.md)
