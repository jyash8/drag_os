# LinuxKPI structure for external NIC + GPU drivers — research

Date: 2026-12-05
Status: RESEARCH — recommended structure; supersedes/complements
`2026-12-05-linuxkpi-drm-plan.md` (GPU-only plan) and the sizing in
`2026-08-08-linux-kpi-complexity.md`. No implementation started.

## Question

How should DragOS's LinuxKPI be structured so upstream Linux NIC and
GPU drivers can be ported once-per-driver instead of hand-translated
per platform?

## How FreeBSD does it (evidence)

**In-base linuxkpi** (`sys/compat/linuxkpi/common/` in freebsd-src):
- `include/` mirrors Linux's header tree (`linux/`, `net/`, `asm/`,
  `asm-generic/`, `crypto/`, `media/`, `video/`, `acpi/`, …) plus a
  `dummy/` include dir of empty/stub headers for APIs compiled but
  never called. Headers are original FreeBSD-written (BSD-licensed)
  against the Linux API, not copies of GPL Linux headers.
- `src/` implements the APIs in C over FreeBSD primitives: Linux
  `mutex` → FreeBSD `sx`/`mtx`, workqueues → taskqueues, `dma-buf`/
  `dma-fence` → native implementations, `pci_*` → FreeBSD PCI bus glue.
  Semantics (sleepability, IRQ context) are matched, not just signatures.

**Graphics (drm-kmod, out-of-tree repo):** upstream Linux DRM sources
vendored wholesale and ported by *patch series workflow*
(`drmgeneratepatch` extracts upstream commits between tags →
`drmcheckapplied` filters applied ones → `drmpatch` applies), never by
editing vendored files in place. Each driver is a kernel module
(`amdgpu`, `i915kms`, `radeonkms`, …) built against matching kernel
sources. Binary firmwares live in a separate repo (`drm-kmod-firmware`)
packaged as loadable firmware modules the drivers request at probe.

**Network (in-base `sys/dev/`):** two populations —
1. *Native FreeBSD drivers* (cxgbe, bnxt, ena…) written natively.
2. *Linux ports maintained by Intel/shared effort* (igc, iavf, ice,
   e1000) that vendor the Linux driver directory almost verbatim plus
   a small `*_freebsd.c` glue file implementing the `net_device` shim:
   Linux `net_device`/`napi`/`ethtool` ops are emulated over FreeBSD's
   `ifnet`, packet I/O via mbufs. Porting cost concentrates in that one
   glue file, not the driver body.

Lessons: (a) the shim is a *semantics* layer, thin headers over real
native primitives; (b) per-driver glue should be small and in one
place; (c) vendoring + patch-series is the only sustainable update
model; (d) firmware is a separate distribution problem from day one.

## DragOS constraints (from repo evidence)

- Rust kernel; today only a 288-line `drivers/linuxkpi/` stub
  (`fence` used by syncobj; `gem`/`mutex`/`workqueue` placeholders).
- No C compilation unit in the kernel build yet — but the vDSO build
  step already proves host-gcc-in-`build.rs` works (freestanding,
  kernel code model). PCI enumeration exists (`pci::init`); IRQs are
  hard-wired in the IDT (no `request_irq` registry); spinlocks are
  IF-masking save/restore (compatible with `spin_lock_irqsave`
  semantics); there is **no sleepable mutex** and no timer/workqueue
  API (both needed; see sequencing).
- Network stack is smoltcp behind a poll-based device trait — NIC
  drivers must be shimmed into that shape (the `net_device` emulation
  point), not bypass it.
- Loadable modules are designed (`docs/module-system.md`) but not
  built; phase 1 = static-linked drivers (per both prior docs).
- AGENTS.md invariants bind the design: lock ordering §1, mm-lock
  corollary (never acquire a waiting lock while holding a spinlock —
  the mutex/workqueue design must respect this), §0a test-sink rules.

## Recommended DragOS structure

```
crates/kernel/src/linuxkpi/          Rust impls, #[no_mangle] extern "C"
  mod.rs        KPI registry glue (pci_driver table walk at boot)
  alloc.rs      kmalloc/kzalloc/kfree, GFP_* over slab (+atomic path)
  lock.rs       spinlock_irqsave (DragOS SpinLock), mutex (sleepable,
                PendingBlock-parked), rwlock, semaphore, completions
  wait.rs       wait queues + wait_event_* macros' runtime half
  irq.rs        request_irq/free_irq registry over IDT, MSI/MSI-X,
                threaded-IRQ deferral to workqueues
  workqueue.rs  global/ordered workqueues over kthread pool
                (shares the kernel-thread primitive from the
                io_uring completion plan, Task 1)
  timer.rs      timer_list/delayed_work over LAPIC-tick deadlines
  pci.rs        pci_driver registration, probe/remove, BAR ioremap,
                pci_enable_*, MSI-X vectors, drvdata/devres
  device.rs     struct device minimal model (parent, drvdata, release,
                devres managed allocs), class/device_create for
                /dev/dri/card* + render nodes + netdevs
  dma.rs        dma_alloc_coherent/free (+sg table), scatterlist,
                dma-buf objects (replaces DmaBufFile shim), dma-resv/
                dma-fence (extends existing fence.rs)
  netdev.rs     net_device/NAPI/ethtool emulation over the smoltcp
                device trait (poll-driven), page_pool-lite if a driver
                needs it
  printk.rs     printk/dev_printk → kernel log, pr_* macros
third_party/linuxkpi/include/        hand-written shim headers
  linux/*.h, net/*.h, asm/*.h        (clean-room, BSD-style own license;
                                      struct layouts pinned by matching
                                      static asserts emitted in Rust)
third_party/drivers/
  net/<drv>/    vendored upstream driver (pinned Linux 6.12 LTS)
  gpu/drm/      DRM core+ttm+sched subsets (per existing DRM plan)
  gpu/<drv>/    vendored GPU drivers
  patches/      patch series applied over vendored trees (never edit
                vendored files directly; drm-kmod workflow)
  MANIFEST      per-tree: upstream version/commit, excluded files+why
crates/kernel/build.rs               compiles enabled C drivers with
                                     host gcc (-ffreestanding
                                     -mcmodel=kernel -nostdinc, flags
                                     matching vDSO precedent), archives,
                                     links; per-driver Cargo features
```

Design decisions:

1. **Two-layer shim, semantics first.** Headers declare; Rust
   `extern "C"` functions implement. `spin_lock_irqsave` maps cleanly
   onto DragOS `SpinLock`; `mutex` is the hard one — implement as a
   sleeping lock parked on wait queues (`PendingBlock`), with a debug
   assert (reuse the same-CPU reentry diagnostics) that fires on
   sleep-in-atomic-context (GFP_ATOMIC / IRQ handler / spinlock held).
   This single check prevents the classic KPI porting bug class.
2. **Clean-room headers, layout-pinned.** Do not copy FreeBSD's
   linuxkpi headers (different primitive semantics underneath; also
   avoids inheriting their assumptions). Write minimal headers against
   the Linux 6.12 API shapes drivers actually include; pin every
   shared struct with `_Static_assert` in C and `const assert` in Rust
   (the AGENTS.md §0 `abi_pin!` discipline, applied in-kernel).
3. **One glue file per driver.** Following FreeBSD's netdev lesson:
   vendored driver + `patches/` series + at most one small
   `*_dragos.c` glue file (probe attachment, firmware request shim,
   netdev registration). If a driver needs more, the KPI is missing a
   primitive — fix the KPI, not the driver.
4. **Static first, modules later.** Phase 1 links drivers into the
   kernel image behind Cargo features (opt-in, size-conscious per
   AGENTS.md dependency-size rule). The header/impl split is
   module-ready: phase 2 (module-system.md ELF loader) reuses it
   unchanged, adding only symbol export + relocations.
5. **Firmware as data.** `request_firmware` reads from initrd
   `/lib/firmware/...` staged like other host binaries; no firmware
   kernel modules (FreeBSD needs them only because of its module
   model). Missing firmware = probe `-ENOENT`, never panic.
6. **NIC before GPU expansion.** The netdev shim is smaller than the
   DRM stack and validates PCI+IRQ+DMA+workqueue foundations with a
   simpler driver. GPU sequencing stays as in the DRM plan
   (simpledrm → virtio-gpu C → vmwgfx → nouveau → amdgpu/i915), now
   sharing the same core KPI instead of a DRM-only subset.

## Driver sequencing (each is a verification gate)

| # | Driver | Proves | Notes |
|---|---|---|---|
| 0 | KPI core layers (1–5 of DRM plan + netdev stub) | alloc/locks/irq/workqueue/timer/pci/dma | Debug sleep-in-atomic asserts on from the start |
| 1 | virtio-net (upstream C) | PCI, virtqueue, NAPI→smoltcp shim | Oracle NIC; replaces/adjoins Rust virtio-net; QEMU always has the device |
| 2 | simpledrm | DRM core basics on shared KPI | Per existing DRM plan |
| 3 | virtio-gpu (upstream C) | GEM/PRIME, atomic modeset | Replaces hand translation; render parity gate |
| 4 | e1000 / igc (upstream Intel) | Real NICs, MSI-X, multiqueue-lite | Least-glue ports per FreeBSD experience |
| 5 | iavf / ice | Modern Intel datacenter NICs | Larger; RDMA/auxbus subsets stubbed documented |
| 6 | vmwgfx → nouveau → amdgpu/i915 | Full GPU stack | Existing DRM plan order |

## Risks

- **CRel semantics traps** (from prior docs, still #1): GFP_ATOMIC
  sleeping, IRQ-context sleeps, lock-order inversions vs AGENTS.md §1.
  Mitigation: debug asserts + the mm-lock corollary applied to every
  new waiting primitive.
- **Header/layout drift:** pin LTS 6.12; static asserts; update by
  re-vendoring + patch-series rebase (drm-kmod model), never chase
  master.
- **netdev shim shape:** Linux drivers assume NAPI interrupt-driven
  polling with softirq budgets; DragOS smoltcp is poll-driven from
  timer context. The shim must translate faithfully (NAPI poll →
  device poll) without inventing semantics drivers can observe
  (e.g. GRO/page_pool expectations) — document every place the shim
  approximates.
- **Size:** each driver is opt-in; default build stays lean
  (virtio-net + virtio-gpu-C only), real-HW drivers behind features.

## Effort framing

Core KPI static (prior estimate 7–10 subsystem-weeks for a developer
owning the codebase; SMP/PCI/virtio groundwork now exists, which
removes two of the three historical blockers). Per-driver cost after
that is patch-series maintenance, not translation — that is the point
of the structure.
