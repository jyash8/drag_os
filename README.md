# DragOS

An x86_64 operating system kernel written in Rust, targeting **Linux x86_64 syscall ABI compatibility**, **deterministic SMP execution**, and **Wayland/DRM/VirtGPU graphics**.

---

## Highlights

- **Linux x86_64 Syscall ABI**: Passes `42/42` tests in the userspace `ltp_suite` (file/dir I/O, `dup3`/`O_CLOEXEC`, `symlinkat`/`readlinkat`, `renameat`, `fork`/`wait4`, `mmap`/`mprotect`/COW, `rt_sigaction`/`kill`, `epoll`/`poll`/`select`, `timerfd`/`eventfd`, `accept4`/`SCM_RIGHTS`/`SO_PEERCRED`).
- **SMP & Determinism**: Multi-core scheduling with LAPIC one-shot timer preemption, cross-core TLB shootdown IPIs, strict global lock ordering, and interrupt-safe `SpinLock`s (see [AGENTS.md](AGENTS.md)).
- **Networking & IPC**: Zero-copy ring-buffer `AF_UNIX` streams (`SCM_RIGHTS`, `SO_PEERCRED`), `AF_INET`/UDP via `smoltcp`, System V IPC (`shm`/`msg`/`sem`), pipes, and `futex`.
- **Filesystems**: `ext4`, `tmpfs`, `vfat`, `procfs`, `devfs`, and mount namespaces.
- **Graphics**: DRM/KMS + VirtGPU driver (`drm-uapi` ABI-pinned against libdrm) powering the `mywima` Wayland compositor.
- **Formal Verification**: Signal-delivery invariants verified with Verus.

---

## Quickstart

All build, run, and test workflows go through the `tools` crate:

```bash
# Build filesystem staging, kernel, and bootloader
cargo run -p tools -- build

# Build only the kernel (release, x86_64-unknown-none)
cargo run -p tools -- build-kernel

# Rebuild initrd.tar, disk.img, and esp_fat32.img
cargo run -p tools -- build-fs

# Launch QEMU (2GB RAM, SMP 2, VirtIO, Audio)
cargo run -p tools -- run

# Run automated test suite
cargo run -p tools -- test
```

Run `cargo run -p tools -- --help` for all subcommands.

---

## Repository Layout

| Path | Description |
|---|---|
| `crates/kernel/` | DragOS kernel (`x86_64-unknown-none`) |
| `crates/tools/` | Build, image staging, QEMU runner, and test harness |
| `crates/drm-uapi/` | Linux DRM/VirtGPU UAPI structs & ABI-pinned ioctl constants |
| `crates/shared/` | Shared boot/memory types between bootloader and kernel |
| `crates/fs-core/` | Core filesystem abstractions |
| `crates/drivers-misc/` | Auxiliary device drivers |
| `userspace/` | Init (`draginit`), `ltp_suite`, portals, and test binaries |
| `scripts/` | QEMU helpers (`qemu_safe.sh`) and ABI verification scripts |
| `AGENTS.md` | Kernel invariants, lock ordering, and engineering rules |
