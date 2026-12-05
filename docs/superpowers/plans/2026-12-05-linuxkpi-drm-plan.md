# LinuxKPI for Open-Source Graphics Drivers — Plan

Date: 2026-12-05
Status: FUTURE WORK — plan only, no implementation started.
Related: `2026-08-08-linux-kpi-complexity.md` (general KPI assessment),
`2026-12-05-ferrite-inspired-roadmap.md`.

## Goal

Run unmodified open-source Linux DRM drivers (simpledrm → virtio-gpu →
vmwgfx → nouveau → amdgpu/i915) on DragOS by compiling the upstream C
sources against a DragOS LinuxKPI shim — the FreeBSD drm-kmod model —
instead of hand-porting drivers to Rust (the current virtio-gpu driver
is a line-by-line Rust translation; that does not scale past small
drivers).

## Current state

- `crates/kernel/src/drivers/linuxkpi/` exists as a 288-line stub
  (`fence`, `gem`, `mutex`, `workqueue`); only `fence` is used (syncobj).
- virtio-gpu DRM is a hand-translated Rust reimplementation of Linux's
  virtio-gpu (see `virtgpu_drv.rs` SPECIFICATION notes). It works, but
  every additional driver costs a full manual translation.
- No PCI driver model, dynamic IRQ registry, dma-buf/scatterlist
  subsystem, or C compilation unit in the kernel build today.

## Architecture

**Static linking only (phase 1).** Drivers compile into the kernel
image at build time. No loadable-module loader (ELF relocs against
kernel symbols) until/unless out-of-tree drivers are needed — deferred
per the 2026-08-08 assessment (the loader is the expensive last mile).

**Build integration.** build.rs (or a build-fs step) compiles vendored
C sources with host gcc `-ffreestanding -fno-builtin -m64
-mcmodel=kernel -nostdinc` against shim headers, archives objects,
links into the kernel. The vDSO build step already proves the
host-toolchain-in-build.rs pattern.

**Two-layer shim.**
1. *Headers* (`third_party/linuxkpi/include/linux/*.h`,
   `include/drm/*.h` from upstream): types/macros/static inlines.
   Upstream DRM headers work against shimmed types unmodified.
2. *Rust implementations* behind `extern "C"`: the kernel exports
   KPI entry points (`#[no_mangle] pub extern "C"`), headers declare
   them. Existing `linuxkpi/` Rust modules grow into this layer;
   semantics (locking, sleepability, IRQ context) must match Linux,
   not just signatures — the 2026-08-08 doc's caution applies.

**Vendoring.** Pin one Linux LTS (e.g. 6.12): copy
`drivers/gpu/drm/{core,scheduler,ttm}` + target driver + needed
`include/{drm,linux,uapi}` subsets into `third_party/drm/` with a
manifest (version, excluded files + reasons). Updates = re-vendor +
reconcile shim compile errors (FreeBSD's maintenance model).

## KPI surface (DRM-specific subset)

In dependency order — each driver in the sequence validates the layer:

1. **Core alloc/locking:** kmalloc/kzalloc/kfree + GFP flags mapped to
   slab/fallback with sleepability rules; spin_lock_irqsave/irqrestore
   (map to DragOS SpinLock IF semantics), mutex (sleepable — needs a
   sleeping lock primitive DragOS does not yet have: build on
   block_current_thread), rwlock/semaphore as needed, atomics.
2. **Wait/sync:** wait queues + wait_event macros, completions,
   timers (timer_list/delayed_work), workqueues (global + ordered),
   kref, llists.
3. **PCI + IRQ:** `pci_driver` registration struct, probe/remove,
   BAR mapping (pci_iomap/iounmap), MSI/MSI-X enable + vectors,
   `request_irq`/`free_irq` registry over the IDT (today handlers are
   hard-wired), threaded IRQ bottom halves via workqueue.
4. **Device model (minimal):** `struct device` (parent, drvdata,
   release), devres managed allocs, device_create/class for
   `/dev/dri/card*` + render nodes, module/platform glue only as far
   as PCI drivers need.
5. **DMA:** dma-mapping API (dma_alloc_coherent/free, map_sg),
   scatterlist (`sg_table`), dma-buf (`dma_buf`, PRIME export/import
   fd semantics — DragOS has a DmaBufFile shim today; replace with
   real dma-buf objects), dma-resv + dma-fence (extend existing
   `linuxkpi/fence.rs`).
6. **DRM core services:** drm_mm range allocator, GEM objects +
   PRIME, TTM memory management, drm_sched, atomic modeset helpers,
   probe helpers, fbdev emulation (generic fbdev → DragOS fbdev/VT),
   firmware request (from initrd `/lib/firmware`).
7. **Print/logging:** dev_printk/printk → kernel log; `drm_dbg`
   categories compiled out by default.

## Driver sequencing (each is a verification gate)

| # | Driver | Proves | Notes |
|---|---|---|---|
| 1 | **simpledrm** | DRM core basics, fbdev handoff, no PCI | Tiny; real-HW framebuffer path |
| 2 | **virtio-gpu (upstream C)** | PCI, virtqueue, GEM/PRIME, modeset atomic | Replaces hand translation; QEMU device always present — KPI correctness oracle |
| 3 | vmwgfx | TTM depth, command submission | VMware/QEMU svga |
| 4 | nouveau | Full modeset + GEM + firmware loading | Large but self-contained |
| 5 | amdgpu / i915 / xe | GuC/HuC firmware, display engines, scheduler | Months of shim completion; only if bare-metal GPU support is a goal |

## Verification gates

- Per KPILayer landing: relevant existing tests still pass
  (`kms_fault`, `epoll_basic`, boot smoke).
- simpledrm: guest boots to fbcon desktop on QEMU GOP.
- virtio-gpu C driver: screenshot/render parity with the Rust driver
  (mywima + foot/Epiphany), `kms_fault` green, then delete the Rust
  translation in the same commit series.
- Each driver: compile-error burn-down tracked as shim tasks, never
  by patching vendored sources (local patches go in a `patches/`
  series with upstreamable fixes where possible).

## Risks

- **CRel semantics traps:** GFP_ATOMIC contexts, sleeping under
  spinlocks, IRQF flags — DragOS SpinLock is IF-masking everywhere;
  mutex/workqueue semantics must be designed against the scheduler's
  PendingBlock model, not bolted on.
- **ABI struct layouts:** vendored headers must bit-match the shim's
  Rust/C type definitions (use size/offset static asserts in both).
- **Version drift:** upstream DRM moves fast; pin LTS and update
  deliberately, never chase master.

## Effort sketch

KPI core for simpledrm: ~2–4 weeks. virtio-gpu C validation: ~2–3
weeks (mostly KPI surface completion). vmwgfx: ~4–6 weeks. nouveau:
~2–3 months. amdgpu/i915: multi-month tail. (Single-developer,
already-owns-codebase estimates, matching the 2026-08-08 assessment's
7–10 week static-KPI figure for the shared core.)
