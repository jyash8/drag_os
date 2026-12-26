# Handoff for Next Agent — DragOS Remaining Work (2026-12-26)

Read this file first, then [`../STATUS.md`](../STATUS.md) and [`../AGENTS.md`](../AGENTS.md).
This is a self-contained handoff covering everything completed today and every
remaining task with exact file paths, reproduction notes, and commands.

## 1. Current State (Verified)

- **Repo:** `/home/jyash8/Projects/drag_os` (remote `origin` = `https://github.com/jyash8/drag_os.git`).
- **`mywima` merged with full git history:** under `userspace/mywima/` (all 38 commits preserved via `git subtree add` at `8a9d558`). `scripts/build-fs.sh` points to `$ROOT/userspace/mywima`.
- **Completed & verified today:**
  - **Full sandboxed multi-process Fedora Chromium 141** (`chromium_fedora_probe`, `uid=1000:1000`, NO `--no-sandbox`/`--single-process`/`--disable-*`): **PASS** (`15.97s` release, `20.00s` `diag lockdep`).
  - **Native Wayland Chromium inside `mywima --kms`** (`mywima_chromium`): **PASS** (`32.66s`, `mapped: 1`, `renders=148..159`, fullscreen `grim` screenshots verified in `artifacts/mywima-chromium-fs/`).
  - **Firefox 159 multi-process + HTTP/2/TLS** (`firefox_headless --gl`): launches full process tree (`pid=5` + `7/9/10/11/13`), `HTTP/2 200`, `tlb-diag rounds=158410 timeouts=0` (fixed UDP `getsockname()` v4-mapped IPv6 in `net.rs:7427-7466` and `/proc/<pid>/maps` `try_lock` retry in `procfs.rs:833-855`).
  - **Demand-paged `execve`:** wired `parse_elf_image` + `load_elf_demand` in `crates/kernel/src/exec.rs:308-416` (0 whole-binary `vmalloc` reads).
  - **`DSO_CACHE` / `FRAME_TO_KEY` / `FRAME_ALLOCATOR` IRQ-safety:** switched all three from `RawSpinLock` to IRQ-masking `SpinLock`; converted `DSO_HITS` to `AtomicU64`. **`LOCKDEP COUNT = 0`** on `chromium_fedora_probe` (`diag lockdep`, `ee137c9e...`).
  - **Unified `pid`/`tid` ID space:** `next_pid()` delegates to `NEXT_TID`; every thread-group leader starts with `tid == pid` (`tasks.rs`, `tasks/wait.rs`, `syscalls/proc.rs`).
  - **Hot-path debugcon spam gated behind `trace_syscalls`:** cut `chromium_fedora_probe` debugcon volume **−97.3%** (`26,925` → `580–720` lines).
  - **Docs reorganized** into an interconnected knowledge base ([`README.md`](README.md), [`tooling.md`](tooling.md), [`debugging-and-audits.md`](debugging-and-audits.md), [`next-steps.md`](next-steps.md); 5 obsolete docs removed; `0` broken links).

## 2. Build & Repack Invariant (DO NOT SKIP)

`cargo run -p tools -- build-kernel` updates `esp/efi/boot/kernel.elf` **only** — it does **NOT** repack `esp_fat32.img`. Always run after every `build-kernel`:

```sh
mkdir -p /tmp/opencode
mcopy -o -i esp_fat32.img esp/efi/boot/kernel.elf ::/efi/boot/kernel.elf
mcopy -o -i esp_fat32.img esp/efi/boot/kernel.elf ::/efi/boot/kernel
mcopy -o -i esp_fat32.img ::/efi/boot/kernel.elf /tmp/opencode/img_kernel_check.elf
md5sum esp/efi/boot/kernel.elf /tmp/opencode/img_kernel_check.elf
```

Always archive `uefi_debug.log` immediately after important QEMU runs (it is overwritten every boot).
Keep all temp files under `/tmp/opencode/` or `artifacts/` (gitignored).

## 3. Prioritized Remaining Work

### P0 — Investigate `space.rs:1931` PTL Slot-Lock `SAME-CPU REENTRY`
- **Status:** Reproducible on the quiet release build (`DRAGOS_KERNEL_FEATURES=""`) after gating debugcon spam!
  - `artifacts/perf-bench2/serial.log`: `SAME-CPU REENTRY on 0xffffffff80bd2f20 my_cpu=2 holder_tid=27 caller=crates/kernel/src/memory/space.rs:1931 holder_line=1931 holder_rip=0x0`
  - `perf-bench3`: `SAME-CPU REENTRY on 0xffffffff80bd4e58 my_cpu=3 holder_tid=65 caller=crates/kernel/src/memory/space.rs:1931 holder_line=1931 holder_rip=0x0`
  - Adding a single `is_locked_by_current_cpu()` load before line 1931 made it disappear (`ptl_diag`, PASS in `40.94s`, 0 hits) — strong timing/race signature.
- **Where to look:**
  - `crates/kernel/src/memory/space.rs:1892-1934` (`PT_INSTALL_LOCKS`, `ptl_lock_tables`)
  - All 4 callers: `space.rs:2578`, `2921`, `4862`, `5105`
  - `crates/kernel-sync/src/spinlock.rs:148-198` (check `holder_cpu`/`holder_tid` ordering vs `is_locked` release/acquire, and whether a nested `#PF` can ever fire inside a `PtlChain` critical section).
- **Repro command:**
  ```sh
  DRAGOS_QEMU_SMP=4 DRAGOS_KERNEL_FEATURES="" timeout 120 cargo run -p tools -- test chromium_fedora_probe --verbose
  ```

### P1 — Reliability & Crash Safety (Daily-Driver)
1. **Remaining rare SMP/scheduler flakes:**
   - Intermittent `fdatasync` sleep stall.
   - Rare `[run-cpu]` double-dispatch (`probe_run47`; diag armed in `smp.rs:1185`).
   - Timer/`IF=0` liveness: confirm `cpu0` silent-tick path (`mp12`) cannot recur.
2. **Memory pressure / OOM killer / swap:** clean reclaim or OOM kill instead of panicking/hanging when RAM is exhausted.
3. **Filesystem durability:** verify ext4 journal replay / crash recovery and idle dirty writeback.
4. **Real `vfat`/FAT32 mount support:** currently a shim (`crates/kernel/src/fs/`).
5. **Proper shutdown, reboot & power management:**
   - Clean shutdown/reboot sequence: signal/stop user processes, flush/sync dirty buffers, unmount filesystems cleanly, then ACPI poweroff/reset (`crates/kernel/src/arch/x86_64/acpi.rs`, `reboot(2)` syscall).
   - Suspend/resume (`S3`/idle) and CPU C-state/frequency idling so idle cores don't burn power.

### P2 — Security & Sandbox Completion
1. **Landlock VFS enforcement:** policy core is in `crates/kernel/src/syscalls/landlock.rs`. Needs ruleset fd (`VNode`), per-task domain storage, and hooks in `crates/kernel/src/syscalls/fsio.rs` (`open`/`unlink`/`rename`/`mkdir`/`rmdir`). Full patch sketch: `artifacts/landlock-vfs-hooks.md`.
2. **Capability & mount-flag enforcement:** wire `CapabilitySet` into remaining privileged syscalls (`net`, `chroot`, `ptrace`, `kill`) + `security.capability` xattrs; verify `MS_RDONLY`/`MS_NOEXEC`/`MS_NOSUID` and sealed `memfd` enforcement.
3. **Sandboxed `mywima_chromium`:** run without `--no-sandbox` (needs `/run/user/0` socket permissions or a `uid=1000` `mywima` session).

### P3 — Browser & Staging Polish
1. **Firefox 159 follow-ups:**
   - Investigate why RDD child (`pid=12`) sees sandbox reporter fd `-1` in `libmozsandbox.so` `SetRemoteDataDecoderSandbox` (`MOZ_CRASH(98)` with `MOZ_DISABLE_RDD_SANDBOX` unset).
   - Test `firefox_headless --gl` with a longer wait (was 90s) and launch Firefox on `mywima` Wayland.
2. **Reproducible `scripts/build-fs.sh` staging:** Firefox 159 and `/usr/lib/librt.so.1` were injected directly into `disk.img` (and `/usr/bin/fbcap` is missing). Add them (plus CJK/Arabic fonts so `example.com` has no tofu boxes) to `scripts/build-fs.sh` so future `build-fs` runs keep them.

### P4 — Verification & Hygiene
1. **Runtime-test `cgroup_probe`** (updated `initrd/cgroup_probe.c` for `subtree_control`, `io`/`cpuset`, `cpu.max` unthrottle tick) + execute Landlock/cgroup unit tests.
2. **Verus specs:** install the `1.99.1-x86_64-unknown-linux-gnu` toolchain to unblock adding new models in `crates/kernel-spec/`. Always run `scripts/verify-verus-pins.sh` and `scripts/verify-drm-pins.sh` when touching pinned constants.
3. **Clean up remaining ~35–38 compiler warnings** (down from 188; 0 in `kernel-sync`, `kernel-drivers`, `kernel-ipc`).

---
**See also:** [`README.md`](README.md) · [`next-steps.md`](next-steps.md) · [`tooling.md`](tooling.md) · [`kernel-roadmap.md`](kernel-roadmap.md) · [`debugging-and-audits.md`](debugging-and-audits.md)
