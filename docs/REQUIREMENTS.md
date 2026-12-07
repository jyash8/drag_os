# Requirements — Target Specification

Everything below is as implemented in the repo today; anything not
present in code is marked TBD.

## Target / boot

- ISA: x86_64 (`x86_64-unknown-none` for kernel, static relocation
  model, `-Tkernel.ld`; `x86_64-unknown-uefi` for the bootloader).
- Boot protocol: UEFI (OVMF pflash `OVMF_CODE.fd`/`OVMF_VARS.fd` in
  repo root) → bootloader passes `BootInfo` (memory map, HHDM info,
  initrd location) to `kernel_main` (`crates/shared/src/boot/boot_info.rs`).
- Kernel entry convention: `extern "sysv64" fn kernel_main(*const BootInfo) -> !`
  (`crates/kernel/src/main.rs`); kernel linked at `0xffffffff80000000`.

## Userspace ABI

- Linux x86_64 syscall ABI (numbers from `<asm/unistd_64.h>`);
  241/386 dispatched (`docs/linux-vs-dragos-syscalls.md`).
- DRM ioctls: numbers computed from `_IOC` encodings, pinned against
  libdrm (`crates/drm-uapi`, `scripts/verify-drm-pins.sh`).
- Namespace, seccomp, io_uring (6.12 opcode surface), cgroup v2,
  socket peer-cred semantics per AGENTS.md §0/§11/§12.

## Virtual hardware (QEMU, `crates/tools/src/qemu.rs`)

- Machine: `pc` (i440FX), `pcspk-audiodev=snd0,i8042=off`; CPU `host`
  when `/dev/kvm` exists (TCG otherwise); RAM default 2G in harness
  runs (`QemuConfig` default string is `4G` — harness overrides;
  treat 2G as the tested configuration), SMP 2 by default
  (`--smp` ≤ `MAX_CPUS=4`, AGENTS.md §16.2 — do not exceed).
- Firmware: OVMF pflash (CODE readonly + VARS), ESP FAT32 image
  (`esp_fat32.img`), root disk `disk.img` (raw, via virtio-blk-pci `vd0`).
- Devices: `virtio-blk-pci`, `virtio-net-pci` (user networking,
  hostfwd 8080→80 and 2222→22), `edu` (test device), AC97 audio
  (PulseAudio if present, else null backend; `--no-audio` omits),
  PS/2 input disabled (`i8042=off`) in favour of virtio/input paths.
- GPU: GL mode → `virtio-vga-gl,edid=on,xres=1280,yres=800,venus=true,blob=true,hostmem=256M`
  (Venus = guest Vulkan via virgl; requires host virglrenderer + GL
  display). `--no-gl` → `virtio-vga,xres=1280,yres=800`.
- Displays: GL+window `gtk,gl=on` or `sdl,gl=on` (`--sdl`);
  headless GL `egl-headless,gl=on` (enables screendump);
  `DRAGOS_QEMU_DISPLAY` env overrides the display spec;
  `DRAGOS_TEST_GTK=1` forces a window in tests;
  `DRAGOS_FULLSCREEN=1` adds `-full-screen`.
- Serial/debug: guest→harness only via COM1 (`-serial mon:stdio` in
  harness; `print!` reaches it, `dprint!` goes to debugcon
  `0x402` → `uefi_debug.log`). See AGENTS.md §0a.
- Timers/interrupts: LAPIC one-shot timer (rearm per tick, AGENTS §3);
  IOAPIC + PICs present for legacy devices.

## Toolchain / dependencies

- Rust **nightly** (`rust-toolchain.toml`), targets
  `x86_64-unknown-none` (kernel) and `x86_64-unknown-uefi` (bootloader).
- `nasm` — assembles the AP trampoline blob in `crates/kernel/build.rs`
  (slot offsets are hand-computed constants, AGENTS.md §16.1).
- Host `gcc` — builds guest probe programs (`initrd/*.c`, static).
- `debugfs` (e2fsprogs) — `scripts/build-fs.sh` disk staging incl.
  symlink-aware sync.
- QEMU (`qemu-system-x86_64`), KVM optional but used when present.
- Python 3 — harness scripts (`scripts/*.py`), syscall-doc regenerator.
- Verus (`~/.cargo/bin/verus`) — optional, for `crates/kernel/src/verus/`
  proofs only (AGENTS.md §13); not part of normal builds.
- Host GPU + virglrenderer — only for `--gl` runs (Venus/Vulkan tests).

## Hard limits baked into code

- `MAX_CPUS = 4` (`smp.rs`): per-CPU arrays are fixed-size; QEMU `-smp`
  must stay ≤ 4 (§16.2). Only 8-bit xAPIC IDs supported.
- Kernel heap 256 MiB at `0xFFFF900000000000` (§16.6); slab size classes
  cap at 2048 B, larger allocations use the fallback allocator (§16.4).
- Root disk is a raw image built by `scripts/build-fs.sh`
  (`disk.img` + `esp_fat32.img`); initrd tar is the fallback root.
