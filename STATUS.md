# STATUS — DragOS (living snapshot, ≤50 lines; detail in docs/TODO.md)

## Current Focus
- Firefox navigation completion: FF reaches `OnStartRequest`/
  `OnDataAvailable`, then dies (first-data null-deref, root unpinned)
  or stalls in the `PR_Poll` socket trickle; intermittent at long caps.
- Merge batch IV (`thp-reenable` / `ptl` / `smt-place`), then gated
  QEMU verification in order: build → demand_probe → vmstress → FF,
  then niri pixel proof.

## Working / Verified
- Boot → SMP scheduler → draginit (PID 1) → shell; 264/386 syscalls
  dispatched (io_uring, namespaces/bwrap, cgroups v2, `/proc`+`/sys`,
  DRM/VirtGPU/Venus, AF_UNIX/AF_INET, vDSO, seccomp, mmap, PTY, ptrace).
- Allocator parity stack on main: PCP (per-CPU page cache,
  guards/counters/hysteresis); dynamic `PageMeta` sized to RAM
  (`NPAGES` runtime bound, capped at the largest fitting region — no
  static 8 GiB array; two-phase `init_high` rejected as impossible
  here, explicit bound documented in frame.rs); slab exchange + buddy large path;
  2 MiB THP install + split hooks (widening gated on the
  huge-blind `map_range` audit — AGENTS §16.14).
- Fault/exec/sched on main: CAS anon + file demand install,
  `CLONE_VFORK` parent suspension, W1 exec barrier (purge-before-morph,
  sibling exit barrier), RB owner-tag membership, gap `mmap`.
  Signal delivery snapshots FP from the target's buffer (was live-CPU
  xsaveopt = wrong thread); altstack delivery/fpstate-in-frame absent.
- vmstress: GAPMARCH/JITFLIP/FORKCOW/THREADCHURN PASS.
- Verus: 414 verified, 0 errors across 20 modules (AGENTS §13);
  40/40 DRM ABI pins.

## Broken / Blockers
- Firefox navigation: `OnDataAvailable` null-deref (root unpinned);
  socket stall class (`PR_Poll` ~60 s trickle; half-close landed,
  stall root still open).
- vmstress EXECBURST: buddy double-alloc race under
  exec+sibling-fault storms.
- THP: huge-blind `map_range` audit outstanding (io_uring/loader/sysv,
  `map_demand_range`) — promotion must not widen until it closes (§16.14).
- ALSA capture open hangs; mywima crash-loops under `--no-gl`;
  ~122 syscalls unimplemented; no overlayfs/eBPF/veth/iptables.
- PI futexes unimplemented (ENOSYS, was fake-success 0): no rtmutex/
  boost/pi_state — audit+design in /tmp/opencode/audit-futex-pi.md.
  WAKE_OP, bitset matching, robust-list PI-bit masking landed.

## Next Step
1. Merge batch IV branches (`thp-reenable`, `ptl`, `smt-place`).
2. Gated QEMU verification: build → `demand_probe` → `vmstress_probe`
   → Firefox navigation.
3. Niri pixel proof (host/QMP screendump); THP `map_range` audit
   before widening promotion (AGENTS §16.14).
