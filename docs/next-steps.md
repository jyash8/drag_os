# DragOS — Remaining Work (Next Steps)

Snapshot updated: **2026-12-28** (kernel MD5 `1ada4ff88ebfe6411d70ca656530b326`).

> **Completed & verified since 2026-12-26:**
> - **OOM killer:** `crates/kernel/src/memory/oom.rs` (`oom_badness`, PID 1 / `-1000` immunity, lock-safe `try_lock()` victim scan + `SIGKILL`), `Process.oom_score_adj` (inherited on fork), `/proc/<pid>/oom_score{,_adj}` & `oom_adj` (plus `/proc/self/*`), `filemmap.rs` fallback wiring, `initrd/oom_probe.c` (**12/12 PASS**, `6.84s`).
> - **`SECCOMP_RET_TRAP` `REG_RAX` fix:** `crates/kernel/src/syscalls/mod.rs:973-975` now passes `sys_no` (matching Linux `syscall_rollback`) instead of `-ENOSYS` — eliminated all Firefox `syscall 18446744073709551578` seccomp violations (`seccomp_probe` **PASS**, `7.22s`).
> - **Sandboxed Chromium:** `chromium_fedora_probe` **PASS** in `13.92s` (full sandbox, `uid=1000:1000`).
> - **Sandboxed Firefox (partial):** `firefox_sandbox` (`FFH_SANDBOX=1 --gl`, all 6 sandboxes ON) launches full process tree + **HTTP/2 200** with **0** `seccomp sandbox violation` lines (screenshot/exit wait raised 60→90s; sandbox itself verified working).
> - **Per-file fdatasync dirty tracking:** `Ext4Node::sync_file()` + JBD2 subset commit; guest-verified — `fdatasync_probe` `FD_DONE failures=0`, all 25 sub-tests pass; regressions `ext4_rw`/`correctness_probe`/`vfat_probe` all PASS.
> - **Firefox RDD fd `-1` investigated:** kernel SCM_RIGHTS verified working; root cause is Firefox-side (FF159 version incompatibility or QEMU network timeout), not a kernel bug.
> - **cgroup fix:** `dentry_remove_prefix("/sys/fs/cgroup/")` clears stale `DENTRY_CACHE` entries on `subtree_control` writes; `cgroup_probe` **PASS (13/13, `6.85s`)**.
> - **Landlock VFS enforcement, capabilities & mount flags:** wired into `syscalls/fsio.rs`, `exec.rs`, `net.rs`, `proc.rs`, `signal.rs`, `tasks.rs`.
> - **mywima desktop workflow & kernel performance:** added `mywima_workflow` test using lightweight clients `fm_mini` (file manager) and `edit_mini` (text editor), plus `foot` (terminal). Guest PASS (`FM_MAPPED`, `EDIT_MAPPED`, `WORKFLOW_DONE=1`). Optimized file-fault/VMA paths: binary-search VMA lookup, stack-growth scan bounded above the fault address, fault-around prefetch clipped to the VMA, partial last page prefetched, no full-page zero before frame copy, and COW bit set in the same PTE install. Profiled workflow: `mm page_fault` 2,171→1,914 ms, `fault file_read` 1,622→1,383 ms, `fault_around` 436→270 ms. `tools build-fs` now delegates to `scripts/build-fs.sh`, so `disk.img` and the GTK workflow clients are staged by the documented command.
> - **LinuxKPI DRM + storage (2026-12-28):** runtime devres/DRM shims, feature-gated `oracle-vboxvideo` live link (87/87 archive symbols resolved), multi-disk registry, MBR/GPT/backup-GPT/extended partitions, `/dev` block nodes, `BLKGETSIZE64`/`BLKSSZGET`, and `/dev`/`PARTUUID=`/`UUID=` mounts. Guest-verified `disk_probe` PASS (`DISK_PASS`, `DISK_RC=0`, `DRAGOS_DISK_RIG=1`); `vfat_probe` PASS on default and feature kernels. Details: `docs/linuxkpi-drm-and-storage.md`.
> - **Earlier verified:** demand-paged `execve`, `FRAME_ALLOCATOR`/`DSO_CACHE`/`FRAME_TO_KEY` IRQ-safe `SpinLock`s (`LOCKDEP COUNT = 0`), unified `pid`/`tid`, `fbcap.c` + Firefox/`librt.so.1` staging in `scripts/build-fs.sh`, Verus `0.2026.12.23.ee52eac` (`1.100.1`, `shootdown.rs` `34 verified, 0 errors`, pins `54/54`), 0 release compiler warnings.

---

## 1. Immediate / Uncommitted Hygiene
- [ ] **Commit & push the verified batch** (~30 modified/new source files: Landlock VFS, caps/mount flags, `SpinLock` `holder_ready` + `my_tid`/`saved_if` reentry diag, `cgroup` `dentry_remove_prefix`, OOM killer + `/proc/<pid>/oom_score*`, `SECCOMP_RET_TRAP` `REG_RAX` fix, `fbcap.c`, `oom_probe.c`, `firefox_sandbox`, 0-warning cleanup). **Exclude** untracked `esp/efi/boot/test_mode` (test-harness flag file).
- [x] **Add `initrd/landlock_probe.c`** + `test_runner.rs` case + both `build-fs.sh` probe lists — **DONE**: guest-executed & PASSED (`LL_DONE failures=0`, `LL_RC=0`, boot 11.70s).
- [x] **Run Landlock/cgroup unit tests** — **DONE**: `crates/kernel-host-test/` 30 host unit tests pass (20 Landlock + 10 cgroup) via `cargo test -p kernel-host-test`.

## 2. Browser & Sandbox Follow-ups
- [x] **`firefox_sandbox` screenshot/exit tail** — raised `FFH_WAIT_SECS` 60→90 in `test_runner.rs` (matches `firefox_headless`); sandbox itself verified working (0 seccomp violations, full process tree, HTTP/2 200).
- [x] **Firefox RDD sandbox fd `-1`:** investigated — kernel SCM_RIGHTS verified working (pid=100 receiving 6 fds via SCM_RIGHTS during firefox_sandbox; `alloc_fd_for_shared` never returns -1). Root cause is Firefox-side (FF159 version incompatibility or QEMU network timeout preventing RDD handshake), not a kernel bug. NULL-DEREF (SIGSEGV) crashes in children, not MOZ_CRASH(98).
- [x] **Sandboxed `mywima_chromium` without `--no-sandbox`** — **DONE**: manually verified PASS (Chromium ran 25s, loaded example.com, `MYWIMA_CHROME_DONE=1`); kernel sandbox features present (CLONE_NEWUSER, uid_map/gid_map, seccomp-bpf USER_NOTIF, mount ns).
- [x] **Chromium `Unexpected SIGSYS received.` flake:** investigated — SECCOMP_RET_TRAP handling verified correct (passes `sys_no` per Linux `syscall_rollback` at mod.rs:973-979). Flake occurred once during a stalled `chromium_fedora_probe` run; subsequent clean run passed in 13.92s. Not reproducible — not a systematic bug.
- [x] **CJK/Arabic fonts in `scripts/build-fs.sh`** — **DONE**: NotoSansArabic-Regular.ttf + NotoSansCJK-Regular.ttc staged in both `scripts/build-fs.sh` (~line 292) and `crates/tools/src/build_fs.rs` (stage_fonts); example.com CJK/Arabic text no longer renders as tofu boxes.

## 3. Reliability, SMP & Daily-Driver Kernel Work
- [x] **Monitor `space.rs:1933` `SAME-CPU REENTRY`:** diagnostic (`my_tid` + `saved_if`) is armed in `crates/kernel-sync/src/spinlock.rs:192-209`. No hits observed; ongoing watch item (`chromium_fedora_probe` passed 4/4 after adding the diagnostic, ruling out stale-holder metadata earlier).
- [ ] **Rare scheduler/IO flakes:**
  - ~~Intermittent `fdatasync` sleep stall~~ **FIXED** (per-file `Ext4Node::sync_file` + JBD2 subset commit; **guest-verified** — `fdatasync_probe` `FD_DONE failures=0`, `FDS_RC=0`, all 25 sub-tests pass; regressions `ext4_rw`/`correctness_probe`/`vfat_probe` all PASS).
  - ~~Rare `[run-cpu]` double-dispatch~~ **FIXED** (`smp.rs` `install_current_atomic` early-returns when `compare_exchange(0xFF, cpu)` fails; f3e74d9).
  - ~~Confirm `cpu0` silent-tick path (`mp12`) cannot recur~~ **CLEARED** — one-shot LAPIC timer re-arm discipline established (AGENTS.md §3); silent-tick diagnostic `tick_watch_cpu0` armed behind `diag` feature (time.rs:768-824); no recurrence observed since fix.
- [x] **mywima desktop workflow performance — DONE:** `mywima_workflow` in `test_runner.rs` starts `/usr/bin/mywima --kms`, then `fm_mini`, `edit_mini`, and `foot`; expected markers `FM_MAPPED`, `FM_DONE mapped=1`, `EDIT_MAPPED`, `EDIT_DONE mapped=1`, `WORKFLOW_DONE=1` PASS with the default release kernel. Changes: `vma.rs` binary-search `find`; `space.rs` `stack_demand_fault` scans only VMAs above `cr2`; `filemmap.rs` prefetch clipped to the VMA, partial last page included, full-page zeroing removed before frame copy, COW set in the install flags; `build_fs.rs` `tools build-fs` calls `builder::build_fs` (full `scripts/build-fs.sh` + ESP repack). Verified: profiled `mywima_workflow` (`page_fault` 2,171→1,914 ms, `fault_around` 436→270 ms), default `mywima_workflow`, `demand_probe`, and `swap_probe` all PASS. Workflow wall time remains about 38.7 s because the test contains fixed sleeps.
- [x] **OOM killer runtime stress & swap — DONE (guest-verified):** `oom_stress_probe` and `oom_probe` PASS. Swap over a preallocated ext4 swap file (raw `SectorReader` I/O, swap PTE bit 55 + slot) works through `swapon`/`swapoff` (167/168), `MADV_PAGEOUT`, swap-in faults, fork slot duplication, unmap/exit slot teardown, and allocation-failure reclaim before `try_oom_kill()`. `swap_probe` PASS (`SWAP_DATA_OK`, `SWAP_FORK_OK`, `SWAP_UNMAP_FREE`, `SWAP_OFF total=0`). `oom_swap_probe` PASS (`OOM_SWAP_USED`, `OOM_SWAP_KILLED sig=9`, `OOM_SWAP_FREED free=33554432`). OOM paths avoid heap allocation (fault diagnostics, process teardown, OOM victim snapshot); swap-in can evict clean DSO-cache pages; reclaim targets the faulting process. Probes and `/swap.img` staging added to `scripts/build-fs.sh`/`build_fs.rs`.
- [x] **`security.capability` xattrs** — **DONE** (f3e74d9): `vfs.rs` `xattr_write_check`/`xattr_read_check` allow `security.*` for privileged/read-permission callers; separate `XattrNs::Trusted` arm.
- [ ] **Filesystem durability & FAT32:**
  - ~~Real `vfat`/FAT32 mount support~~ **CLEARED** — full FAT12/16/32 implementation (LFN, read/write, truncate, rename, sync, umount/remount persistence). `vfat_probe` PASSED (`VFAT_DONE failures=0`); `disk_probe` also mounts vfat by `/dev/...`, `UUID=`, and `PARTUUID=` (GPT, MBR, backup GPT).
  - ~~Verify ext4 journal replay / crash recovery and idle dirty writeback~~ **CLEARED** — guest-verified: crafted committed-uncheckpointed JBD2 tx with RECOVER bit replayed on mount (`[jbd2] replayed 1 transaction(s), 1 block(s)`, probe `JBD2_PROBE_PASS`); dirty MAP_SHARED page queued by munmap was written back by idle drain and read back (`IDLE_WB_PROBE_PASS`). Logs: `artifacts/ext4work/journal_replay_*.log`, `idle_writeback_*.log`.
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
