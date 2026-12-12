# STATUS — DragOS (living snapshot, ≤50 lines; detail in docs/TODO.md)

## Current Focus
- Firefox: boots, DNS/TLS/HTTP2 all work, OnDataAvailable fires;
  load never completes in 150s (telemetry now disabled in wrapper
  user.js). Remaining killers are intermittent kernel corruptions
  under exec churn, see Blockers. Screenshot never yet captured.
- Chain per merge: build → demand → correctness → vmstress → FF
  (150s, --screenshot oracle + [enosys] trace) → niri pixels.

## Working / Verified (main)
- Boot → SMP → draginit → shell; ~264/386 syscalls dispatched.
- vmstress FULL PASS ~8-12s incl EXECBURST/FORKCOW (repeated);
  demand/correctness PASS (demand has ~1/3 first-run hang flake).
- Landed 2026-12-11/12 (Batches I–VI + fixes): cli-before-CAS
  acquires; purge classification; park-arm identity pops;
  framegate + exit/morph shape checks; exec device-frame
  ownership + VMA-snapshot destroy; CAS COW installs incl
  copy-form sentinel; blk Sleep-slice parks; MAP_DEVICE hole
  closed; exec FS/GS zero + arch_prctl store-then-wrmsr;
  MADV_DONTNEED device skip; epoll ONESHOT + edge gens;
  unix-stream partial writes/EPIPE; TLS staging; FP target
  snapshot; SleepMutex tid reentry; RawSpinLock charge +
  yield-pick (§16.15); sticky shootdown ack bits; sendmmsg +
  renameat2 + ext4 rename; claim-first in_pcp CAS; DF=0 invariant
  (FMASK 0x600 + cld on all handler entries -- killed the
  rip=0 framezero class); unix fd-only plain-read wedge fix;
  SO_RCVTIMEO/SNDTIMEO + MSG_WAITALL; FpuBuf deep-copy on clone
  (was Arc-shared parent<->child: cross-thread XMM corruption);
  sigframe FP image written to user stack (restore bisect-off).
- Verus: 414 verified, 0 errors / 20 modules; DRM pins 40/40.

## Broken / Blockers
- **FRAME guard leak** (~1/3 runs): dealloc phase=5 (returned)
  yet lock held; holder_rsp outside holder stack; morph/exit
  asserts + holder_tid tags armed, not yet fired. Tier-1 lock
  conversion REVERTED (wedges demand: PF reentry in sections).
  Chunked batch-free (256/FRAME hold) in place.
- **Fork-child silent hang**: occasionally a fresh fork child
  never runs a single syscall (debugcon ends at "[fork] done").
- **FF user-pointer corruption**: tid6/tid35 GPF/NULL-DEREF on
  garbage pointers mid-load; sigframe-FP bisect inconclusive.
- Intermittent early PFs (GS=0 syscall_entry, cs=0 frames).
- THP flip NOT READY: 3 must-fixes in docs/thp-maprange-audit.md.
- blk pipelining gate OFF; PI futexes ENOSYS (plan in
  docs/futex-pi-audit-addendum.md); fbtest.c broke (MAP_DEVICE).
- ALSA capture hangs; mywima --no-gl loops; ~119 syscalls ENOSYS
  (FF hits only rseq=334); no overlayfs/eBPF.

## Next Step
1. Catch guard-leak assert fire (morph/exit) -> fix abandoning site.
2. DJ-at-hang dump for fork-child silence.
3. 600s FF run (slow-vs-stuck) -> load completion -> screenshot.
4. THP 3 must-fixes -> flip gate. Niri pixel proof last.
