# Architecture — DragOS System Map

Freestanding x86_64 Rust kernel (`#![no_std]`, nightly) targeting the
Linux x86_64 syscall ABI. Determinism-first: every execution path is a
traceable trail (AGENTS.md §10). Invariants referenced below live in
`AGENTS.md` by section number — that file is normative.

## Boot → first user instruction (AGENTS.md §6)

1. UEFI bootloader (separate crate) loads kernel ELF + BootInfo
   (memory map, HHDM base, initrd) → `kernel_main` (`crates/kernel/src/main.rs`)
2. `kernel::init` (`lib.rs`): GDT → IDT → syscall MSRs → FRAME_ALLOCATOR
   → heap → COW table
3. PCI probe → `fs::mount_root` (ext4 root from `disk.img`, tar initrd
   fallback) → pseudo-mounts (/proc /sys /dev /tmp /sys/fs/cgroup)
→ `smp::boot_aps` (INIT-SIPI trampoline, `crates/kernel/build.rs` assembles it)
4. LAPIC init + one-shot timer start (BSP; APs rely on QEMU APIC enable)
5. `exec_initrd`/draginit (PID 1 supervisor in `userspace/draginit`) →
   ELF load (segments, PIE relocations **before** prot stripping) →
   auxv stack → `write_cr3` → `iretq` to ring 3

## Module map (crates/kernel/src)

| Module | Ownership |
|--------|-----------|
| `arch/x86_64/` | GDT/IDT/syscall entry, LAPIC, PCI, MSRs, trampoline glue |
| `smp.rs`, `sched.rs`, `tasks.rs`, `tasks/` | SMP scheduler (LAPIC-tick preemption), threads/processes, wait queues, mm-lock, signals, ptrace |
| `interrupts.rs`, `time.rs` | IRQ/PF handlers, timer tick, monotonic+realtime clocks, POSIX timers |
| `syscalls/` (`mod.rs` dispatch) | Linux syscall implementations: fsio, net, epoll, io_uring, seccomp, mem, proc, ipc |
| `memory/` | Frame allocator (bump+free-runs+LIFO stack), slab, heap, address spaces/page tables (`space.rs`), VMAs (`vma.rs`), file demand paging (`filemmap.rs`), DSO page cache (`dsocache.rs`), COW accounting |
| `crates/shared/src/memory/` | Typed page-table entries, `Mapper`, address/flags types (shared with bootloader) |
| `fs/` | VFS, ext2/ext4, tmpfs, vfat, procfs, sysfs, cgroupfs, mount namespaces, user/pid/net/ipc/uts/cgroup namespaces (`ns.rs`), tar initrd |
| `drivers/` | VirtIO (blk/net/gpu), DRM/KMS + virtgpu/virgl/Venus ioctls, hid input, audio (AC97/HDA), USB xHCI |
| `net/` | smoltcp stack glue (virtio-net device, socket set) |
| `elf/`, `exec.rs`, `vdso.rs` | ELF loading, execve path, vDSO+vvar timekeeping |
| `module/` | Loadable kernel modules (phase 1; see docs/module-system.md) |
| `ipc/` | Re-exports `crates/kernel-ipc` (System V IPC + POSIX mqueue via hook table) |
| `sync/` | Re-exports `crates/kernel-sync` (`SpinLock`, `RawSpinLock`, `SleepMutex`, `Once`, `Lazy`, `lockdep`) |
| `tty/`, `graphics/` | VT console, terminal writer, framebuffer |

Workspace crates: `crates/kernel`, `crates/kernel-sync`, `crates/kernel-ipc`,
`crates/kernel-drivers`, `crates/kernel-arch`, `crates/kernel-hal`,
`crates/kernel-sched`, `crates/kernel-spec` (standalone Verus proofs, AGENTS.md §13),
`crates/shared` (boot/memory types), `crates/drm-uapi` (ABI-pinned DRM ioctls),
`crates/fs-core`, `crates/drivers-net`, `crates/hwmon`, `crates/linuxkpi`,
`crates/nerdfont-bitmap`, `crates/tools` (build/run/test harness).
See [`tooling.md`](tooling.md) for the full machinery reference.

## Memory layout

- Kernel image linked at `0xffffffff80000000` (`kernel.ld`);
  `__kernel_text_start/end` exported for the BADRIP dispatch check (§16.3).
- HHDM: `0xffff800000000000` maps all RAM; physical addresses are only
  ever dereferenced as `HHDM_BASE + phys` (§16.5). PML4 split at entry
  256: entries 256–512 are the kernel half, copied into every new
  address space; fork additionally copies 0–255.
- Kernel heap: 256 MiB at `0xFFFF900000000000` (`memory/heap.rs`) —
  **below** the sign-extendable kernel range (§16.6); never use 32-bit
  truncatable pointers for heap/module addresses.
- Userspace (from `Process::new` defaults + loader): PIEs at
  `0x555555554000`, mmap area from `0x700000000000` (`mmap_base`,
  grows up), stack at `0x7ffffffff000` region, vDSO/vvar near top.
  Exact loader constants: TBD (see `elf/` loader).
- Demand paging: not-present PTEs carry the `DEMAND_PAGING` software
  bit (bit 10); file faults install DSO-cached frames (`FILE_CACHE`
  bit 11), anon read faults install the shared zero frame COW,
  anon write faults allocate fresh zeroed frames.
- COW accounting: `COW_COUNTS` vec indexed by frame number, sized to
  the highest frame in the boot memory map; every access bounds-checked
  via `cow_oob` (§16.10). DSO-cached frames are refcounted in
  `dsocache.rs` instead (separate accounting — see STATUS blockers).

## Concurrency invariants (summary — AGENTS.md is normative)

- Global lock order: `SCHEDULER → CPUS[k] → wait queues → process.lock()`
  (innermost), plus per-process `mm_lock` (outermost mm lock:
  `mm_lock → process.lock() → FRAME_ALLOCATOR`; never take `mm_lock`
  while holding `FRAME_ALLOCATOR` or `process.lock()`). §1
- Spinlocks disable IRQs on acquire, restore on drop (§2); syscall
  entry masks IF, handler re-enables (`sti`) for the body.
- LAPIC timer is **one-shot**: handler must `lapic_eoi` → rearm →
  tick (§3). Yield (`int 0x81`) does neither.
- Context switch saves exactly 15 GPRs (r15..rax) matching
  `CpuContext` layout (§4); `swapgs` on every user-entry interrupt
  path (§4b).
- `current_thread()` returns a **clone** — mutations need
  `set_current_thread` write-back (§5).
- Signals delivered only on user frames (`CS == 0x23`) (§8);
  `Delivery::Die(code) = 128 + sig` propagated, never hardcoded.
- Socket peer credentials and mount-namespace rules: §11, §12.
- Kernel threads (`kthread_spawn`) run on a dummy process, never in
  `PROCESS_TABLE`, never reaped by PID 1 (io_uring workers rely on this).

## Userspace ABI determinism

A program must not be able to tell this isn't Linux (AGENTS.md §0):
ioctl numbers are `_IOC`-computed and pinned (`abi_pin!` +
`scripts/verify-drm-pins.sh`); valid-but-unimplemented ioctls return
`ENOTTY`; test output reaches the harness only via COM1 (§0a).

---
**See also:** [`README.md`](README.md) · [`tooling.md`](tooling.md) · [`linux-vs-dragos-compatibility.md`](linux-vs-dragos-compatibility.md) · [`debugging-and-audits.md`](debugging-and-audits.md) · [`../AGENTS.md`](../AGENTS.md) · [`../STATUS.md`](../STATUS.md)
