# Tooling & Machinery — Build, QEMU, Probes, Verification

Canonical reference for the machinery around the DragOS kernel.
See [`README.md`](README.md) for the full knowledge-base index and
[`../AGENTS.md`](../AGENTS.md) for invariants these tools enforce.

## 1. Primary Driver: `crates/tools`

All builds, runs, and automated guest tests go through `cargo run -p tools -- <cmd>`:

```sh
cargo run -p tools -- build          # Build fs, kernel, bootloader
cargo run -p tools -- build-kernel   # Build kernel (release, x86_64-unknown-none)
cargo run -p tools -- build-fs       # Stage initrd.tar & disk.img
cargo run -p tools -- run            # Boot QEMU (default interactive config)
cargo run -p tools -- test [name]    # Run automated guest test suite (COM1)
cargo run -p tools -- --help         # Full command list
```

### Critical Invariant: Repack `esp_fat32.img` After `build-kernel`

`build-kernel` updates `esp/efi/boot/kernel.elf` **only** — it does **not** repack
`esp_fat32.img`. Always repack both paths and verify matching MD5s before booting:

```sh
rm -f /tmp/opencode/img_kernel_check.elf
mcopy -o -i esp_fat32.img esp/efi/boot/kernel.elf ::/efi/boot/kernel.elf
mcopy -o -i esp_fat32.img esp/efi/boot/kernel.elf ::/efi/boot/kernel
mcopy -o -i esp_fat32.img ::/efi/boot/kernel.elf /tmp/opencode/img_kernel_check.elf
md5sum esp/efi/boot/kernel.elf /tmp/opencode/img_kernel_check.elf
```

## 2. Key Environment Variables (`crates/tools/src/qemu.rs`)

| Variable | Effect |
|----------|--------|
| `DRAGOS_KERNEL_FEATURES` | Cargo features passed to kernel build (e.g. `"diag lockdep"`). |
| `DRAGOS_QEMU_SMP` | Number of vCPUs (commonly `4` for browser/SMP gates). |
| `DRAGOS_QEMU_CPU` | QEMU `-cpu` model (default `host`). |
| `DRAGOS_QEMU_DISPLAY` | Override display backend (e.g. `egl-headless,gl=on` for virgl). |
| `DRAGOS_TEST_GL=1` | Enable headless GL/virgl for `--gl` tests (`firefox_headless --gl`). |
| `DRAGOS_TEST_GTK=1` | Show a real GTK window even during `tools test`. |
| `DRAGOS_QEMU_SNAPSHOT=off` | Persist guest disk writes across runs (default `on`). |
| `DRAGOS_QEMU_NIC` | Override NIC (`e1000` / `e1000e`; default `virtio-net-pci`). |
| `DRAGOS_ORACLE_NET=1` | Modern-only virtio-net (`0x1041`) for oracle-net tests. |
| `DRAGOS_QEMU_HDA=1` | Attach Intel HDA audio instead of default AC97. |
| `DRAGOS_QEMU_SND=1` | Enable sound device test flag. |
| `DRAGOS_USB_STORAGE=1` | Attach USB mass-storage test image. |
| `DRAGOS_USB_AUDIO=1` | Attach USB audio class (UAC1) device. |
| `DRAGOS_NET_DUMP=<path>` | Capture virtual NIC traffic to a pcap file. |
| `DRAGOS_TRACE=1` / `DRAGOS_TRACE_FILE` | Enable QEMU trace backend logging. |
| `DRAGOS_RESETLOG=1` / `DRAGOS_RESETLOG_FILE` | Enable `-d int,cpu_reset` logging. |
| `DRAGOS_QEMU_DLOG=<path>` | Capture QEMU `-D` guest_errors/debug log. |
| `DRAGOS_QEMU_STDERR=<path>` | Capture QEMU stderr (e.g. virgl errors). |
| `DRAGOS_QEMU_NO_GPU=1` | Boot with no virtio-gpu device. |

## 3. Output Sinks: COM1 vs Debugcon (`AGENTS.md §0a`)

| Channel | Writer | Host destination | Visible to `tools test`? |
|---------|--------|------------------|--------------------------|
| COM1 (`0x3F8`) | `print!` / `println!`, `/dev/ttyS0` | `-serial mon:stdio` | **Yes** |
| Debugcon (`0x402`) | `dprint!` / `dprintln!`, default `TtyDevice` | `uefi_debug.log` (overwritten every boot!) | No |

Archive `uefi_debug.log` immediately after any important QEMU run.
All temporary logs, scripts, and scratch outputs go under `artifacts/` (gitignored)
or `/tmp/opencode/` — never the repo root.

## 4. Guest Probes (`initrd/*.c` + `test_runner.rs`)

- Standalone C probes live in `initrd/*.c`.
- `scripts/build-fs.sh` compiles them and stages them into `initrd.tar` / `disk.img`.
- Each automated test is registered as a `TestCase` in `crates/tools/src/test_runner.rs`.
- Browser gates:
  - `chromium_fedora_probe` — full sandboxed multi-process Fedora Chromium (`uid=1000:1000`, no `--no-sandbox` / `--single-process` / `--disable-*` flags).
  - `chromium_probe` — multi-process Arch Chromium.
  - `firefox_headless --gl` — Firefox 159 (currently staged directly into `disk.img` under `/usr/lib/firefox` with `/usr/lib/librt.so.1`; verify before running `build-fs` so staging isn't overwritten).

## 5. ABI & Formal Verification Scripts (`scripts/`)

| Script | Purpose |
|--------|---------|
| `scripts/verify-drm-pins.sh` | Expands real C `<drm/*.h>` macros via preprocessor and diffs against `crates/drm-uapi/src/lib.rs` `abi_pin!`. Run after any DRM struct/ioctl change (`AGENTS.md §0`). |
| `scripts/generate-drm-ioctls.sh` | Generates `initrd/drm_ioctls.h` from `crates/drm-uapi`. |
| `scripts/verify-verus-pins.sh` | Checks constants shared between kernel source and `crates/kernel-spec/` Verus models. |
| `scripts/build-fs.sh` | Stages `initrd.tar` and `disk.img` (incl. symlinks and probes). |
| `scripts/qemu_gdb.sh` / `qemu_trace.sh` / `qemu_safe.sh` | Standalone QEMU debugging wrappers. |
| `scripts/module-census.py` | Audits loadable kernel module symbol dependencies. |

## 6. Workspace Crate Layout

| Crate | Purpose |
|-------|---------|
| `crates/kernel` | Core `#![no_std]` x86_64 kernel (`arch`, `memory`, `fs`, `drivers`, `syscalls`, `tasks`, `net`, `elf`, `module`). |
| `crates/kernel-sync` | Leaf sync primitives (`SpinLock`, `RawSpinLock`, `SleepMutex`, `Once`, `Lazy`, `lockdep`) with boot-installed hook table. |
| `crates/kernel-ipc` | SysV IPC and POSIX mqueue with boot-installed hook table. |
| `crates/kernel-drivers` | Extracted driver modules (e.g. `drm/virtgpu_gem.rs`). |
| `crates/kernel-arch`, `kernel-hal`, `kernel-sched` | Architecture seam crates. |
| `crates/kernel-spec` | Standalone Verus formal proofs (`shootdown`, `seccomp`, `mounts`, etc.). |
| `crates/shared` | Boot protocol (`BootInfo`), typed paging & addresses shared with bootloader. |
| `crates/drm-uapi` | `_IOC`-computed and `abi_pin!`-verified DRM ioctl ABI. |
| `crates/fs-core`, `drivers-net`, `hwmon`, `linuxkpi`, `nerdfont-bitmap` | Supporting subsystem/driver crates. |
| `crates/tools` | Build, QEMU, and guest test runner. |

---
**See also:** [`README.md`](README.md) · [`architecture.md`](architecture.md) · [`debugging-and-audits.md`](debugging-and-audits.md) · [`../STATUS.md`](../STATUS.md)
