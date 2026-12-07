# STATUS — DragOS (living snapshot, ≤50 lines; detail in docs/TODO.md)

## Current Focus
- Demand-paging corruption hunt (intermittent wrong/zero page on fault):
  Ferrite-style fixes applied in tree, verification in progress.
- Then: comprehensive mmap correctness pass, PTY/TTY Linux parity, niri bring-up.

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
- Verus: 119 proofs / 0 errors, pins 36/36 (crates/kernel/src/verus/, AGENTS.md §13)

## Broken / Blockers
- **Demand-page corruption (active)**: file page intermittently reads as zeros
  (demand_probe TMPFS_RAND repro); same class as 1-in-5 boot compositor deaths
  (docs/TODO.md top item). Suspects: fault-path process resolution, DSO-cache
  refcounting, cross-core TLB staleness (flush_tlb_page currently near-unused).
- Firefox headless: passes startup/IPC/shmem setup, exits 0 but emits no DOM;
  intermittently dies on the demand-page bug above.
- Compositor (mywima) crash-loops under --no-gl (pre-existing); virgl scanout
  needs egl-headless for screendump.
- ~145 syscall numbers unimplemented; no measured LTP rate (docs/TODO.md sweep item).
- Mount propagation is no-op (MS_SHARED/SLAVE/PRIVATE); procfs pids are global-synthetic.
- No overlayfs / eBPF / veth-bridge / iptables → Docker cannot run yet.
- LinuxKPI: plans only (docs/superpowers/plans/2026-12-05-linuxkpi-*.md), no code.

## Next Step
1. Finish demand-paging fix verification (demand_probe + firefox_headless --gl green), commit.
2. mmap correctness probe (mincore, MAP_FIXED_NOREPLACE, mprotect ENOMEM, split offsets).
3. PTY/TTY parity audit vs Linux; fetch + try niri (niri-wm/niri v26.04).
