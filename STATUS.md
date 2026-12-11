# STATUS — DragOS (living snapshot, ≤50 lines; detail in docs/TODO.md)

## Current Focus
- Firefox navigation: kernel now survives vmstress fully, but FF
  still dies early (two signatures left, Batch II swarm running):
  (a) virtio-blk slice-park lost wakeup — BLK_DEV holder asleep
  forever, all CPUs idle; (b) live kernel-stack zeroing (tid14
  frame wiped) at gfxtest exec churn.
- Gated chain per merge: build → demand → correctness → vmstress
  → FF (150s, screenshot oracle + [enosys] trace) → niri pixels.

## Working / Verified (main @ v10 merges)
- Boot → SMP scheduler → draginit → shell; ~264/386 syscalls.
- vmstress FULL PASS 8.2s incl EXECBURST+FORKCOW (was 600s timeout)
  after Batch I fixes: cli-before-CAS acquires, purge classification
  (guard-free sleepers only Dead), park-arm identity pops, frame
  gate, exec-destroy device-frame ownership, CAS COW installs.
- Parity landed: epoll ONESHOT/ET producer edge gens, unix-stream
  partial writes+EPIPE/SIGPIPE, futex WAKE_OP/bitset/robust-PI-mask,
  TLS (glib-networking) disk staging, FP snapshot from target buffer.
- Verus: 414 verified, 0 errors / 20 modules; DRM pins 40/40.

## Broken / Blockers
- **blk-wake** (Batch II): holder in blk slice never resumed;
  suspected lost INTx/deadline wake (ffh_v10b.log).
- **stack-zero** (Batch II): live thread kernel stack zeroed while
  live (ffh_v10.log PF-STK); lifetime hole unpinned.
- FF downstream (masked until above clear): OnDataAvailable
  null-deref class, PR_Poll stall class.
- THP gate OFF pending huge-blind map_range audit (§16.14) + clean
  FF exec verdict. blk pipelining gate OFF (wedge, Batch II blk-wake
  may root-cause it). PI futexes ENOSYS (no rtmutex) — lite unit open.
- MAP_DEVICE userspace bit = arbitrary-phys primitive until
  mapdevice-sec lands. ALSA capture hangs; mywima --no-gl loops;
  ~122 syscalls unimplemented; no overlayfs/eBPF/veth/iptables.

## Next Step
1. Batch II merges (blk-wake/stack-zero/exec-tail/mapdevice-sec/
   futex-pi-lite/diag-extend), gated rerun: FF ×2 + ENOSYS audit.
2. On clean FF exec: flip THP_ENABLED, rerun FF.
3. Niri pixel proof (host/QMP screendump of --screenshot PNG).
