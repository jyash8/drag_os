# STATUS — DragOS (living snapshot, ≤50 lines; detail in docs/TODO.md)

## Current Focus
- Firefox: reaches real HTTP/2 activity in good runs; still dies
  early on ONE unpinned signature — a saved kernel frame arrives
  at iretq with rip=0 (cs=8), victim = parent parked at a sibling
  `execve`. Instrumented at every funnel (framegate, tick
  checked-return, tick save-side, PCP pop, meta dump): none fire.
  ffh_v19 (save-side diag) pending analysis.
- Chain per merge: build → demand → correctness → vmstress → FF
  (150s, --screenshot oracle + [enosys] trace) → niri pixels.

## Working / Verified (main)
- Boot → SMP → draginit → shell; ~264/386 syscalls dispatched.
- vmstress FULL PASS ~8s incl EXECBURST/FORKCOW (repeated);
  demand PASS (intermittent first-run hang ~1/3, rerun passes).
- Landed 2026-12-11 (Batches I–VI + claim-first): cli-before-CAS
  acquires; purge classification (guard-free sleepers only Dead);
  park-arm identity pops; resume_frame_usable framegate + exit/
  morph shape checks; exec device-frame ownership + pre-exec VMA
  snapshot destroy; CAS COW installs incl copy-form FILE_CACHE
  sentinel (GLOB_DAT write-loss closed); blk bounded Sleep-slice
  parks (lost-INTx closed); MAP_DEVICE userspace hole closed;
  exec FS/GS zero + arch_prctl store-then-wrmsr; MADV_DONTNEED
  device skip; epoll ONESHOT + producer edge gens; unix-stream
  partial writes + EPIPE/SIGPIPE; TLS disk staging; FP snapshot
  from target buffer; SleepMutex tid-keyed reentry; RawSpinLock
  vruntime charge + yield-pick forced pick (§16.15 shim);
  shootdown per-round acks + ONLINE mask; sendmmsg + renameat2
  flags + ext4 rename; claim-first in_pcp CAS in all free paths.
- Verus: 414 verified, 0 errors / 20 modules; DRM pins 40/40.

## Broken / Blockers
- **framezero** (above): mechanism unpinned despite full funnel
  instrumentation. Audits: docs/stack-zero-audit.md,
  docs/stackptr-writers-audit.md (writers/lifetime sound).
- FF downstream (masked): OnDataAvailable null-deref class.
- THP flip NOT READY: 3 must-fixes in docs/thp-maprange-audit.md
  (shmat fixed-addr, io_uring_mmap MAP_FIXED, fb_info Err).
- blk pipelining gate OFF (wedge; retest after blk-wake rewrite).
  PI futexes ENOSYS (plan: docs/futex-pi-audit-addendum.md; FF
  trace shows no PI hits). fbtest.c broke with MAP_DEVICE fix.
- ALSA capture hangs; mywima --no-gl loops; ~119 syscalls ENOSYS
  (FF hits only rseq=334, correct-by-design); no overlayfs/eBPF.

## Next Step
1. Pin framezero writer (ffh_v19 diag), then FF to navigation.
2. THP 3 must-fixes -> flip THP_ENABLED -> FF rerun.
3. Screenshot PNG pixel proof -> niri session/domain proof.
