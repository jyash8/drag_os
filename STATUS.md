# STATUS — DragOS (living snapshot, ≤50 lines; detail in docs/TODO.md)

## Current Focus
- mywima (KMS compositor) render: DRM init PASSES, KMS loop runs and frames
  render, present path proven (primary_plane_update ok=true, real dumb
  buffers fb 8/12). No capture is yet a complete correct frame: most are
  black or black-banded, client textures were black. Intermittent: no-VMA
  wild jump into llvmpipe JIT, `[mm-lock] READ->WRITE UPGRADE`
  (same_thread=true; read held since filemmap/space dispatch).
- Firefox bring-up: still blocked by the framezero/register-corruption
  class (documented below); no completed page load.

## Working / Verified
- Swarm sw_f5dcd52a PASS tracks: lock-discipline (AGENTS §16.16),
  vma-hard2 (real VmaList corruption bugs + debug validation),
  virtgpu-scan2, sys-wave3 (syncfs/fchmodat2/fchroot/syslog clear),
  snd-hda (HDA BDL bug), ext4-audit2 (inode checksum mask bug; host
  oracle says disk.img CLEAN), abi-unreachable (zero unreachable-pattern
  warnings left).
- Gate battery: hda_probe PASS; kms_fault PASS (plain run); net_probe
  e1000 FAIL (kernel PF in readl at an HHDM address — MMIO BAR not
  ioremap'd); vfat_probe FAIL 4 steps (rename replace, truncate
  down/up); mounttest is named mount_subsystem.
- Disk staging: QEMU snapshot=on, sentinel-checked sync with retry.

## In flight (swarm sw_f5dcd52a)
- mmap-hard (mremap divergences vs Linux: OOM page loss, EFAULT,
  mid-VMA, MREMAP_FIXED), gfx-parity (virtio-gpu vs Linux v6.12),
  drm-core-fix (DRM ioctl semantics), drm-prime2 (PRIME residuals),
  snd-wire (sound boot wiring), net-debug (e1000 MMIO fault chain).

## Open corruption investigation (framezero / register corruption)
- Disproved: signal handler 0/1 into RIP; resume-tail mismatch; XSAVE
  overflow. H1 structurally excluded; H5a is runtime-detected.
- fz-id save-ring instrument (diag): first hit was an ancient entry,
  rip/cs intact, rsp overwritten by a reused stack — classified by
  kernel_stack_top as MUTATED vs STALE-REUSE.
- FF run 2 (diag) reproduced framezero as a kernel instruction fetch at
  rip=0 plus PF-RECs at rip=1 and an HHDM rip writing cr2=1, with NO
  [fz-id] print: the post-check writer is still the lead.

## Next Step
0. mywima: after the swarm batch lands — one build, then re-capture
   (DRAGOS_QEMU_NO_GPU=1 + vnc display + tools screendump) requiring a
   complete non-black frame with client content; re-run mount_subsystem,
   vfat_probe, net_probe e1000, pcm_test.
1. Read the [mm-lock] UPGRADE acquire-site line from a reproducing run
   and eliminate the remaining held mm read (see docs/TODO.md).
2. Firefox: read the latest fz run (MUTATED with same_stack=true and a
   recent age is the writer; STALE-REUSE is the documented false positive).
