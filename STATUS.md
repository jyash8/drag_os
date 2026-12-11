# STATUS — DragOS (living snapshot, ≤50 lines; detail in docs/TODO.md)

## Current Focus
- HEAD `7eff94e`: RB owner-tag membership, `mmap` gap allocation, exec
  boundary death + purge-sibling teardown skip, `RQS` guard scoping,
  COW loser refcount, epoll softirq-on-probe, COM1 deferred wakes,
  test-mode ACPI poweroff, audit batch (scrutinee scoping ×4, graceful
  alloc failures, sys_poll multi-socket watch, DSO loser ref).
- Firefox: starts in seconds, reaches `OnStartRequest`/`OnDataAvailable`,
  then dies (null-deref in first-data handling) or stalls in `PR_Poll`
  (~60s trickle). Survived full 120s/150s caps 3× — intermittent.
- vmstress: GAPMARCH/JITFLIP/FORKCOW/THREADCHURN PASS; EXECBURST still
  hits buddy double-alloc under exec+sibling-fault storms (known race).

## Working / Verified
- Boot → SMP scheduler → draginit (PID 1) → shell; 264/386 syscalls
  dispatched (io_uring, namespaces/bwrap, cgroups v2, `/proc`+`/sys`,
  DRM/VirtGPU/Venus, AF_UNIX/AF_INET, vDSO, seccomp, mmap, PTY, ptrace).
- Verus: 5/5 core modules verified (150 verified, 0 errors); 40/40 ABI pins.
- Host RB-tree randomized oracle tests (250k+ ops) pass; `AGENTS.md`
  updated with RB owner-tag, exec boundary death, `mmap` gap, scrutinee
  guard (§16.12), COM1 deferral, and test-mode panic poweroff invariants.

## Broken / Blockers
- Firefox navigation: pid6 null-deref at first data (`OnDataAvailable`),
  `PR_Poll` stalls; ~1/3 runs hang at helper exec (`CLONE_VFORK` not blocking).
- vmstress EXECBURST: buddy double-alloc under exec+sibling-fault storms.
- ALSA capture open hangs; mywima crash-loops under `--no-gl`; ~122 syscalls
  unimplemented; no overlayfs/eBPF/veth/iptables.

## Next Step
1. Land `CLONE_VFORK` parent-park/wake (`VforkWait`, design in /tmp audit).
2. Run NOFLUSH CR3 experiment and `mprotect`-ring diagnostic for `[cowfail]`.
3. Re-verify `vmstress_probe` + Firefox stability → Niri pixel proof.
