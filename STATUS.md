# STATUS — DragOS (living snapshot, ≤50 lines; detail in docs/TODO.md)

## Current Focus
- mywima (KMS compositor) render: DRM init now PASSES (the
  `DRM_IOCTL_MODE_GETFB` catch-all dispatcher regression is fixed), the KMS
  loop runs and frames render (renders=1..15), but no capture is yet a
  complete correct frame: wallpaper pixels appear, yet a full-width black
  band (rows 0-35), all-black captures (c_13/c_17) and black client
  textures were seen. Intermittent: no-VMA user segv in llvmpipe JIT code
  and `[mm-lock] READ->WRITE UPGRADE` (mem.rs:69, read held since
  filemmap.rs:1080). Fixes in tree, unproven: Process::Drop defers
  teardown when `MmLock::self_holds_read`, exit_thread_internal releases an
  abandoned mm read hold, upgrade panic prints the read's acquire site +
  holder liveness. hv reproduction loop pending.
- Firefox bring-up: FF runs unmodified but has NOT completed a page load
  + --screenshot. Blocked by the frame/corruption class (kernel resumes
  with rip=0/1, user registers corrupt in libxul), alternating crash and
  early wedge (FRAME_ALLOCATOR deadlock, unnamed-lock spin, wild PF).
- Native IPv6 landed (fec0::15/64, ::1, fe80::15, AF_INET6 TCP+UDP).
  ipv6_probe ok=3. Open: AF_UNSPEC (replies reach the socket; resolver
  closes/retries).

## Working / Verified
- Swarm sw_6f12245c complete, verifier PASS: abi-rwf-append, abi-wiring
  (gettimeofday tz, futex_waitv, io_uring argsz, CLOSEFB), vfat-runtime,
  abi-unreachable (zero unreachable-pattern warnings left), abi-uring-extarg,
  abi-procfs2 (+proc.rs pid translation), drm-prime (PRIME refcount
  underflow), kpi-e1000-rx (VLAN, build_skb RX).
- Gates PASS: net_probe, dns_probe, ferrite_probe (flock), kms_fault,
  usb_storage_probe, hda_probe, camera_probe (diag build).
- Disk staging hardened: QEMU runs with snapshot=on (guest writes never
  touch disk.img), the disk sync verifies /bin sentinels, retries once and
  refuses to stamp a broken image; /bin mirrors a curated 16-file set.

## Open corruption investigation (framezero / register corruption)
- Disproved: signal handler 0/1 into RIP; resume-tail mismatch; XSAVE
  overflow. H1 structurally excluded. H5a now runtime-detected.
- fz-id save-ring instrument (diag; artifacts/framezero-instrument/):
  first hit was an ancient entry, rip/cs intact, rsp overwritten by a
  reused stack - classified MUTATED vs STALE-REUSE by kernel_stack_top.
- FF run 2 (diag) reproduced framezero as a kernel instruction fetch at
  rip=0 (cs=8, rflags RF) plus PF-RECs at rip=1 and an HHDM rip writing
  cr2=1 - and NO [fz-id] print: corruption outside the checked funnels or
  after the resume check (post-check writer still the lead).

## Next Step
0. mywima: read the hv loop verdict (holder_alive/holder_state), then
   rebuild and re-capture (DRAGOS_QEMU_NO_GPU=1 + vnc display + tools
   screendump), requiring a complete frame with real client content.
1. Runtime gates after the swarm: vfat_probe, mounttest, kms_fault,
   net_probe with oracle-net + e1000.
2. Firefox: read the latest fz run (MUTATED with same_stack=true and a
   recent age is the writer; STALE-REUSE is the documented false positive).
3. Fix the AF_UNSPEC dual-query DNS timeout.
