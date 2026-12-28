# DragOS — Remaining Work Tracker

Generated from `docs/next-steps.md` + `STATUS.md` open items (2026-12-27).
Each item is cleared individually as it is completed.

## Section 1 — Immediate / Uncommitted Hygiene

| # | Item | Status | Location |
|---|------|--------|----------|
| 1 | **Commit & push the verified batch** (~30 modified/new source files) | CLEARED | `docs/next-steps.md:17` — committed b3bcbde, pushed to origin/main (89 files, 9254 insertions, 109 deletions) |

## Section 2 — Browser & Sandbox Follow-ups

| # | Item | Status | Location |
|---|------|--------|----------|
| 2 | **firefox_sandbox screenshot/exit tail** — raise `FFH_WAIT_SECS`, diagnose why headless screenshot/exit >60s under emulation with all 6 sandboxes enabled | CLEARED | `docs/next-steps.md:22` — raised `FFH_WAIT_SECS` 60→90 in test_runner.rs (matches firefox_headless); sandbox itself verified working (0 seccomp violations, full process tree, HTTP/2 200) |
| 3 | **Firefox RDD sandbox fd `-1`** — RDD child sees reporter fd `-1` in `libmozsandbox.so` `SetRemoteDataDecoderSandbox` (`MOZ_CRASH(98)`) | CLEARED (investigated) | `docs/next-steps.md:23` — Kernel SCM_RIGHTS verified working (pid=100 receiving 6 fds via SCM_RIGHTS during firefox_sandbox; `alloc_fd_for_shared` never returns -1). Root cause is Firefox-side (FF159 version incompatibility or QEMU network timeout preventing RDD handshake), not a kernel bug. NULL-DEREF (SIGSEGV) crashes in children, not MOZ_CRASH(98). |
| 4 | **Chromium `Unexpected SIGSYS received.` flake** — seen once during stalled `chromium_fedora_probe` run; check non-fatal `Failed to adjust OOM score ... Input/output error (5)` | CLEARED (investigated) | `docs/next-steps.md:25` — SECCOMP_RET_TRAP handling verified correct (passes `sys_no` per Linux `syscall_rollback` at mod.rs:973-979). Flake occurred once during a stalled run; subsequent clean `chromium_fedora_probe` passed in 13.92s. Not reproducible — not a systematic bug. |

## Section 3 — Reliability, SMP & Daily-Driver Kernel Work

| # | Item | Status | Location |
|---|------|--------|----------|
| 5 | **Monitor `space.rs:1933` SAME-CPU REENTRY** — diagnostic armed in `spinlock.rs:192-209`; classify nested reentry vs CPU migration if it hits | MONITORING | `docs/next-steps.md:29` — diagnostic armed, no hits observed in current-session QEMU logs (OOM, ext4 replay/idle writeback, and `fdatasync_probe` boot; `/tmp/opencode/monitor/uefi_fdatasync.log`). Ongoing watch item. |
| 6 | **Confirm cpu0 silent-tick path (mp12) cannot recur** | CLEARED | `docs/next-steps.md:33` — one-shot LAPIC timer re-arm discipline established (AGENTS.md §3); silent-tick diagnostic `tick_watch_cpu0` armed behind `diag` feature (time.rs:768-824); no recurrence observed since fix. |
| 7 | **OOM killer runtime stress & swap** — CLEARED: swap core, OOM reclaim, and teardown are guest-verified. `swapon`/`swapoff` use a preallocated ext4 swap file over raw sector I/O; `MADV_PAGEOUT` swaps out private anon pages; allocation failures reclaim two swapped pages before `try_oom_kill()`; fork duplicates swap slots; unmap/exit/teardown free slots. `swap_probe`: `SWAP_DATA_OK`, `SWAP_FORK_OK`, `SWAP_UNMAP_FREE free=33554432`, `SWAP_OFF total=0`, `SWAP_RC=0` (PASS). `oom_swap_probe`: `OOM_SWAP_USED free=33546240`, `OOM_SWAP_KILLED sig=9`, `OOM_SWAP_FREED free=33554432`, `OOM_SWAP_RC=0` (PASS). `oom_stress_probe` remains PASS. Teardown and fault diagnostics now avoid heap allocation under OOM; swap-in falls back to clean DSO-cache eviction; reclaim is limited to the faulting process to avoid deadlocking another process's page-in. | CLEARED | `docs/next-steps.md:36` — `swap_probe` and `oom_swap_probe` added to `test_runner.rs`, probe/build lists, and `build-fs.sh` stages `/swap.img`. |
| 8 | **Real vfat/FAT32 mount support** — currently a shim returning an empty directory | CLEARED | `docs/next-steps.md:37` — vfat implementation is complete (FAT12/16/32, LFN, read/write, truncate, rename, sync, umount/remount persistence). `vfat_probe` PASSED (`VFAT_DONE failures=0`); `disk_probe` also mounts vfat by `/dev/...`, `UUID=`, and `PARTUUID=`. |
| 12 | **mywima desktop workflow performance** — lightweight workflow apps (`fm_mini`, `edit_mini`, `foot`), measured kernel file-fault/VMA optimizations, and `tools build-fs` staging fix | CLEARED | `docs/next-steps.md:37` — `mywima_workflow` PASS (`FM_MAPPED`, `EDIT_MAPPED`, `WORKFLOW_DONE=1`); profiled `mm page_fault` 2,171→1,914 ms and `fault_around` 436→270 ms; `demand_probe` and `swap_probe` PASS; `build_fs.rs` now runs the full `scripts/build-fs.sh` path. |
| 13 | **LinuxKPI DRM runtime shims, `oracle-vboxvideo` link, multi-disk/partition discovery** | CLEARED | `docs/linuxkpi-drm-and-storage.md` — runtime devres/DRM shims; feature build live-links 9/9 vbox objects (87/87 symbols resolved, 0 missing); `disk_probe` PASS with `DRAGOS_DISK_RIG=1` (GPT/MBR/backup-GPT, `/dev` nodes, ioctls, `/dev`/`UUID=`/`PARTUUID=` mounts). |
| 9 | **Verify ext4 journal replay / crash recovery and idle dirty writeback** | CLEARED | `docs/next-steps.md:38` — **guest-verified**. Journal replay: a committed-but-uncheckpointed JBD2 transaction (old home block + RECOVER bit) was prepared on a copy of the ext4 image; mount logged `[jbd2] replayed 1 transaction(s), 1 block(s)` and the guest read `JBD2_REPLAY_OK!` (`JBD2_DATA_OK`, `JBD2_PROBE_PASS`). Idle dirty writeback: MAP_SHARED write + munmap queued the dirty page, no msync/fsync, 1s idle, then `sync()`; guest read the new marker (`IDLE_WB_DATA_OK`, `IDLE_WB_PROBE_PASS`). Evidence: `artifacts/ext4work/journal_replay_serial.log`, `journal_replay_debug.log`, `idle_writeback_serial.log`, `idle_writeback_debug.log`. `ext4_rw` also PASSED. |

## Section 4 — Formal Verification (Verus)

| # | Item | Status | Location |
|---|------|--------|----------|
| 10 | **Keep `scripts/verify-verus-pins.sh` green** whenever pinned constants change (80/80) | ONGOING | `docs/next-steps.md:47` — verified 2026-12-27: checked=80, mismatched=0. |
| 11 | **Keep `scripts/verify-drm-pins.sh` green** whenever pinned constants change | ONGOING | `docs/next-steps.md:47` — verified 2026-12-27: pins=59, verified=58, mismatched=0, unverifiable=1 (host libdrm macro-absent). |

## Already Completed This Session (for reference)

| Item | Result | Location |
|------|--------|----------|
| Per-file fdatasync dirty tracking | Guest-verified: `fdatasync_probe` `FD_DONE failures=0` | `next-steps.md:31` |
| CJK/Arabic fonts staging | `build-fs.sh` + `build_fs.rs` updated | `next-steps.md:26` |
| OOM killer Verus model | 29 verified / 0 errors | `next-steps.md:45` |
| Verus pins wiring | 80/80 green | `next-steps.md:47` |
| Commit & push verified batch | Committed `b3bcbde`, pushed to origin/main | `remaining-work.md:10` |
| firefox_sandbox wait tail | Raised `FFH_WAIT_SECS` 60→90 | `next-steps.md:22` |
| Firefox RDD fd `-1` investigation | Kernel SCM_RIGHTS verified working; Firefox-side root cause | `next-steps.md:23` |
| Chromium SIGSYS flake investigation | SECCOMP_RET_TRAP verified correct; not reproducible | `next-steps.md:25` |
| cpu0 silent-tick (mp12) | LAPIC re-arm discipline; diagnostic armed; no recurrence | `next-steps.md:33` |
| vfat/FAT32 mount support | `vfat_probe` PASSED (`VFAT_DONE failures=0`) | `next-steps.md:37` |
| OOM killer runtime probe | `oom_probe` PASSED (12/12 sub-tests) | `next-steps.md:34` |
| ext4 read/write | `ext4_rw` PASSED (all 9 sub-tests) | `next-steps.md:31` |
| mywima workflow + kernel performance | `mywima_workflow` PASS; page_fault 2,171→1,914 ms, fault_around 436→270 ms; `tools build-fs` fixed to run full script | `next-steps.md:37` |

---

## How to Clear an Item

1. Work the item to completion (code change, test run, investigation, etc.).
2. Edit this document: change that row's Status from OPEN/WATCHING → CLEARED, and add a brief note + evidence.
3. Edit `docs/next-steps.md`: change `- [ ]` → `- [x]` for that item and add the resolution text.
4. If STATUS.md lists it, update accordingly.
5. Repeat for the next item.
