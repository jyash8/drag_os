# STATUS — DragOS (living snapshot, ≤50 lines; detail in docs/TODO.md)

## Current Focus
- Firefox: now reaches real HTTP/2 navigation activity (socket
  transport, PR_Write) reliably; dies under thread load on lock
  holder-preemption/reentry class (Batch IV swarm running):
  FRAME_ALLOCATOR holder starvation (rawspin-yield), SleepMutex
  reentry, shootdown ack timeout cascade.
- FF ENOSYS trace live: hits nr=179 timer_create, 307 sendmmsg,
  82 renameat2 (quick-win unit), 334 rseq (correctly ENOSYS).

## Working / Verified (main @ v12 merges)
- Boot → SMP → draginit → shell; demand PASS (intermittent
  first-run hang ~1/3, rerun always passes — unpinned flake).
- vmstress FULL PASS ~8s incl EXECBURST/FORKCOW (twice on v10/v11).
- Landed: cli-before-CAS acquires, purge classification, park-arm
  identity pops, framegate (kernel-rip range), exec device-frame
  ownership + VMA-snapshot destroy, CAS COW installs, blk bounded
  Sleep-slice parks (lost-INTx class closed), MAP_DEVICE userspace
  hole closed, exec FS/GS zero + arch_prctl store-then-wrmsr,
  MADV_DONTNEED device skip, epoll producer edge gens, unix-stream
  partial writes, TLS staging sync, FP target-buffer snapshot.
- Verus 414/0; stackptr-writers + stack-zero audits: no provable
  lifetime hole in owned globs (residual: GLOB_DAT slot loss =
  runtime-mm reloc-write persistence, unpinned).

## Broken / Blockers
- FF lock-class deaths: FRAME_ALLOCATOR starvation, SleepMutex
  reentry (Batch IV). FF memset IFUNC GLOB_DAT=0 crash (runtime-mm
  write loss; loader/TLS/auxv proven sound).
- THP flip NOT READY: 3 must-fix sketches in
  docs/thp-maprange-audit.md (shmat fixed, io_uring_mmap, fb_info).
- blk pipelining still gated OFF (wedge root-cause via blk-wake
  slice changes may allow retest). PI futexes ENOSYS (glibc fake-
  success on contended lock — full pi_state is the only safe path,
  plan in docs/futex-pi-audit-addendum.md; FF trace: no PI hits yet).
- ALSA capture hangs; mywima --no-gl loops; ~119 syscalls missing;
  no overlayfs/eBPF/veth/iptables. fbtest.c relied on MAP_DEVICE
  hole (now fails; needs /dev/fb0 route rework).

## Next Step
1. Batch IV merges → gated chain: build → demand → vmstress → FF.
2. On clean FF exec+load: THP must-fixes (3 sketches) → flip gate.
3. Screenshot PNG pixel proof → niri session/domain proof.
