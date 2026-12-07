# STATUS — DragOS (living snapshot, ≤50 lines; detail in docs/TODO.md)

## Current Focus
- Demand-paging corruption hunt (intermittent wrong/zero page on fault):
  Ferrite-style fixes verified (demand_probe green); Firefox re-verification pending.
- mmap + PTY/TTY correctness passes DONE (mmap_probe, pty_probe green).
  Next: niri rendering bring-up (compositor initializes; first-render abort open).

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
- PTY parity: locked-open EIO, canonical discipline, VMIN/VTIME, packet mode,
  hangup EIO/SIGHUP, TIOCSTI/TIOCOUTQ/TIOCGPTLCK, group kill, pause() fatal
  delivery (fs/pty.rs, fsio/tty.rs; pty_probe PASS, host-validated)
- Verus: 119 proofs / 0 errors, pins 36/36 (crates/kernel/src/verus/, AGENTS.md §13)

## Broken / Blockers
- **Demand-page corruption**: demand_probe repro fixed + green (capture-once,
  snapshot/reverify, split-offset, PROT_NONE/beyond-EOF rejects); same class as
  1-in-5 boot compositor deaths still open in docs/TODO.md — needs soak.
- Firefox headless: guest DNS fixed (libnss_dns staged, raw UDP DNS OK);
  still intermittently hangs/segfaults before DOM dump (flaky class).
- niri: built + staged (niri_version PASS; launch reaches Wayland socket
  via seatd+DRM, then aborts ~2s in: kernel EINVAL 22 in render path ->
  GBM heap corruption). Next: trace the failing Venus/GBM ioctl.
- Compositor (mywima) crash-loops under --no-gl (pre-existing); virgl scanout
  needs egl-headless for screendump.
- ~145 syscall numbers unimplemented; no measured LTP rate (docs/TODO.md sweep item).
- Mount propagation is no-op (MS_SHARED/SLAVE/PRIVATE); procfs pids are global-synthetic.
- No overlayfs / eBPF / veth-bridge / iptables → Docker cannot run yet.
- LinuxKPI: plans only (docs/superpowers/plans/2026-12-05-linuxkpi-*.md), no code.
- Security issues tracked in docs/security.md (SEC-3 dumb-mmap ownership open).

## Next Step
1. Trace niri first-render EINVAL (Venus/GBM ioctl audit with kernel logging).
2. Re-verify firefox_headless --gl (DOM dump) after demand fixes; soak for 1-in-5 flake.
