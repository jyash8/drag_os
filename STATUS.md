# STATUS — DragOS (living snapshot, ≤50 lines; detail in docs/TODO.md)

## Current Focus
- Demand-paging corruption hunt (intermittent wrong/zero page on fault):
  Ferrite-style fixes verified (demand_probe green); Firefox re-verification pending.
- mmap correctness pass DONE (mmap_probe 25/25 PASS). Next: PTY/TTY Linux parity, niri bring-up.

## Working / Verified
- Boot → SMP scheduler → draginit (PID 1) → shell: crates/kernel/src/{lib,main,smp,tasks}.rs
- Syscalls: 241/386 numbers dispatched (crates/kernel/src/arch/x86_64/syscalls/),
  incl. full io_uring opcode surface 65/65 (syscalls/io_uring.rs, io_uring_probe PASS)
- Namespaces + real bubblewrap acceptance (fs/ns.rs, fs/mount.rs; bwrap_accept PASS)
- cgroups v2: hierarchy + pids/memory enforcement (fs/cgroup.rs; cgroup_probe PASS)
- /proc + /sys completeness pass (fs/procfs.rs, fs/sysfs.rs; proc_sys_probe PASS)
- DRM/KMS + VirtGPU/Venus (drivers/drm/, drivers/virtio/gpu.rs; vulkansmoke PASS on RTX 3050 host)
- Networking: AF_UNIX + SCM_RIGHTS + SO_PEERCRED, AF_INET/UDP via smoltcp (syscalls/net.rs)
- vDSO timekeeping (vdso.rs); seccomp incl. USER_NOTIF (syscalls/seccomp.rs)
- mmap/munmap/mprotect/mincore/msync/madvise correctness incl. MAP_SHARED fork
  sharing, GROWSDOWN, beyond-EOF SIGBUS (syscalls/mem.rs; mmap_probe PASS)
- Verus: 119 proofs / 0 errors, pins 36/36 (crates/kernel/src/verus/, AGENTS.md §13)

## Broken / Blockers
- **Demand-page corruption**: demand_probe repro fixed + green (capture-once,
  snapshot/reverify, split-offset, PROT_NONE/beyond-EOF rejects); same class as
  1-in-5 boot compositor deaths still open in docs/TODO.md — needs soak.
- Firefox headless: passes startup/IPC/shmem setup, exits 0 but emits no DOM;
  intermittently dies on the demand-page bug above.
- Compositor (mywima) crash-loops under --no-gl (pre-existing); virgl scanout
  needs egl-headless for screendump.
- ~145 syscall numbers unimplemented; no measured LTP rate (docs/TODO.md sweep item).
- Mount propagation is no-op (MS_SHARED/SLAVE/PRIVATE); procfs pids are global-synthetic.
- No overlayfs / eBPF / veth-bridge / iptables → Docker cannot run yet.
- LinuxKPI: plans only (docs/superpowers/plans/2026-12-05-linuxkpi-*.md), no code.

## Next Step
1. Re-verify firefox_headless --gl (DOM dump) after demand fixes; soak for 1-in-5 flake.
2. PTY/TTY parity audit vs Linux (termios/ioctls, winsize, controlling tty, hangup/EIO).
3. Fetch + try niri (niri-wm/niri v26.04).
