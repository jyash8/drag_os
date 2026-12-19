# STATUS — DragOS (living snapshot, ≤50 lines; detail in docs/TODO.md)

## Current Focus
- mywima desktop: input + virtio-gpu render VERIFIED (user-confirmed
  1280x800 KMS run). Firefox now starts to Wayland, then crashes: next is
  naming the NULL-DEREF library via the new VMA-path dump.

## Decoded / fixed this session (uncommitted)
- Exit-path panic `syscall with no current thread` (mod.rs:493): pty hangup
  during fd teardown -> pty_release -> sys_kill_pgrp -> kill_global ->
  with_current_process after set_current_thread(None). kill_global now models
  kernel senders as SEND_SIG_PRIV; panic handler clears CPU_ONLINE_MASK.
  Effect: TIMEOUT-PROCEED eliminated (was 1-3/boot, now 0 in 6/6 boots).
- JIT gather crash is llvmpipe AVX2 codegen, NOT a kernel memory bug:
  256-bit vectors crash 8/8 boots; LP_NATIVE_VECTOR_WIDTH=128 crashes 0/4;
  smp=1 (DRAGOS_QEMU_SMP=1) still crashes -> not cross-CPU TLB/PCID.
- Interactive desktop: CPUS/DEBUGCON AB-BA deadlock fixed (IF-safe prints);
  DRM master now per open file (seatd fd passing works, KMS output
  initializes as uid 1000); the blocking KMS in-fence wait was the
  black-frame regression and is now consumed without blocking.

## Working / Verified
- Gate battery: hda_probe PASS; kms_fault PASS (plain); vfat_probe FAIL 4
  steps; net_probe e1000 FAIL was the pre-51dcfb8 ioremap=HHDM-alias bug
  (e1000-kpi audit: README.md -> artifacts/e1000-kpi/AUDIT.md); ioremap now
  maps the device window, one fresh oracle-net e1000 run still pending.
- Verus: 24+ models verifying (AGENTS.md §13).
- Swarm audits verified; TIMEOUT-ROOTCAUSE.md = halted panic CPU (fixed).

## Latest gate (this session)
- Consolidated build green; QEMU PASS: mywima_apps_virgl, demand_probe,
  mmap_probe, cachestat_probe, usb_storage_probe, coh_probe, wifi_probe,
  camera_probe_mmap. Verus: shootdown.rs 26/0, dsocache_lifetime.rs 16/0.
- Browser findings: WebKit wedges inside ld.so dependency loading; Chromium
  runs its process tree then exhausts the kernel heap (256 MiB) - heap-oom-rca
  in progress.

## Next Step
0. Firefox crash: [NULL-DEREF] rip in an unnamed library VMA. The vma dump
   now prints each file-backed VMA's path -> next build+session run names it.
1. Brotli undefined symbol: libbrotlicommon IS in libbrotlidec's lookup scope
   (LD_DEBUG trace) -> mapping-corruption class (artifacts/ffsym/BROTLI.md);
   coherence F4 (DSO eviction before flush) / F5 (write bypasses DSO cache)
   are the leading kernel suspects.
2. Headless firefox-bin hangs at GL detection (gfxtest spawned, spins).
3. Driver workers (v4l2-mmap, sound-vsnd, wifi-basic) are editing the tree;
   ONE queued kernel build then validates them + MSC BOT reset + VMA naming.
4. Gtk pixbuf abort: glycin loader staged into disk.img; re-check next run.
