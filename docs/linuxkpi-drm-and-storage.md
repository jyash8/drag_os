# DragOS — LinuxKPI DRM Core, `vboxvideo` Bring-up & Disk/Partition Discovery

Updated: **2026-12-27**

This document tracks the DragOS-side LinuxKPI DRM core implementation, the
unmodified upstream Linux **v6.12** `vboxvideo` compile milestone, the
remaining link/runtime gaps for VirtualBox graphics, and the audit of what is
needed for proper multi-disk and partition discovery.

---

## 1. LinuxKPI Status Summary

- **`crates/kernel/src/linuxkpi/` is linked into the kernel** (`pub mod linuxkpi;` in `crates/kernel/src/lib.rs:24`).
- **Already implemented & active:**
  - True C-variadic `printk(fmt, ...)` (`hooks.rs:1064`, anchored in `anchors.rs:181-184`; `#![feature(c_variadic)]` removed from `lib.rs` on `rustc 1.100.0-nightly`).
  - Sleeping `kpi_mutex_lock` parked on `PendingBlock::KpiMutex { addr }` / `MUTEX_WAIT_QUEUE` (`hooks.rs:69-84`).
  - Full non-DRM `vboxvideo` surface: `io.rs`, `genalloc.rs`, `pci.rs`, `irq.rs`, `workqueue.rs`, `kref.rs`, `idr.rs`, `dma.rs`, `timer.rs`.
  - Upstream Linux v6.12 `e1000` wired behind `oracle-net`; `r8169` vendored as M1 skeleton behind `oracle-r8169`.
  - Stale top notes in `crates/kernel/src/linuxkpi/README.md` updated to match the live tree.

---

## 2. DragOS-Side LinuxKPI DRM Core (Completed)

New modules under `crates/kernel/src/linuxkpi/drm/` (wired via `pub mod drm;` in `crates/kernel/src/linuxkpi/mod.rs`):

| File | Surface Implemented |
|---|---|
| `mod.rs` | `DrmDevice` (with `dev` field aligned to C), `DrmDriver`, `DrmFile`, `drm_dev_init`, `drm_dev_alloc`, `drm_dev_get`/`put`, `drm_dev_register`/`unregister` (primary + render minors in `DRM_DEVICES`), `drm_dev_is_unplugged`, `drm_dev_enter`/`exit`, `drm_drv_uses_atomic_modeset`, `drm_core_check_feature`. |
| `gem.rs` | `DrmGemObject` refcounting (`drm_gem_object_init`, `drm_gem_private_object_init`, `drm_gem_object_get`/`put`/`release`) and per-`DrmFile` 1-based handle tables (`drm_gem_handle_create`, `drm_gem_object_lookup`, `drm_gem_handle_delete`). |
| `vram.rs` | `DrmGemVramObject` embedding `DrmGemObject` with `drm_gem_vram_create`, `put`, `free`, `pin`/`unpin`, `offset`, `kmap`/`kunmap`, `vmap`/`vunmap`, `size`. |
| `modeset.rs` | `ModeConfigState` per-device 1-based ID registry, `drm_mode_config_init`/`cleanup`/`reset`, `drm_mode_object_find`, `drm_universal_plane_init`, `drm_crtc_init_with_planes`, `drm_encoder_init`, `drm_connector_init`/`attach_encoder`/`register`/`unregister`, `drm_framebuffer_init`/`get`/`put`/`lookup`. Signatures aligned to Linux v6.12 `drm_modeset.h`. |
| `atomic.rs` | `DrmAtomicState` lifecycle (`alloc`/`get`/`put`/`clear`), `drm_atomic_helper_check`, `drm_atomic_commit`, `drm_atomic_nonblocking_commit`, `drm_atomic_helper_commit`. |
| `helpers.rs` | 16 `vboxvideo` link-closure exports: 13 `drm_atomic_helper_*` state/plane/crtc/connector helpers (`Box`-backed state alloc/dup/free; `-EOPNOTSUPP` for unimplemented commit paths), `drm_gem_fb_create_with_dirty`, `drm_helper_probe_single_connector_modes`, `drm_vram_helper_mode_valid`. |

Supporting integration:
- **Symbol anchors:** `crates/kernel/src/linuxkpi/anchors.rs` updated (`KPI_ANCHOR_COUNT`: `237 → 290 → 306`).
- **Clean-room C headers:** `crates/linuxkpi/include/drm/{drm_device,drm_gem,drm_gem_vram_helper,drm_modeset,drm_atomic}.h` plus 25 forwarding/shim headers for `vboxvideo`.
- **`drivers/drm` bridge:** added non-breaking `kpi_minor_registered(minor)` and `kpi_minor_count()` helpers in `crates/kernel/src/drivers/drm/mod.rs`.
- **Freestanding C smoke driver:** `artifacts/kpi_drm_smoke.c` compiled cleanly with exact `build.rs` flags; **16/16** referenced DRM symbols resolved in `esp/efi/boot/kernel.elf` (`missing=0`).

---

## 3. Upstream Linux v6.12 `vboxvideo` Compile Milestone

- Vendored unmodified upstream Linux **v6.12** `drivers/gpu/drm/vboxvideo/` into `crates/kernel/src/linuxkpi/vboxvideo/linux-src/` (never edit files under `linux-src/`).
- **9 / 9 `.c` files compile cleanly** to freestanding kernel objects under `artifacts/vboxvideo-build/`:
  - `hgsmi_base.o` (3.4K)
  - `modesetting.o` (2.6K)
  - `vbox_drv.o` (936 B)
  - `vbox_hgsmi.o` (1.9K)
  - `vbox_irq.o` (3.0K)
  - `vbox_main.o` (3.7K)
  - `vbox_mode.o` (6.5K)
  - `vbox_ttm.o` (1.2K)
  - `vbva_base.o` (3.8K)
- **Symbol audit — re-run 2026-12-27 against a fresh `esp/efi/boot/kernel.elf` (all 9 `.o` files, `U`/weak undefineds vs defined `T/t/D/d/B/b/R/r/V/W`):**
  - **55 / 55 external symbols resolved in `kernel.elf` — 0 missing.** (Historical baseline before `helpers.rs`: 37 / 55.)
  - All 16 former DRM-helper misses are resolved via `linuxkpi/drm/helpers.rs` as global `T` symbols (13 `drm_atomic_helper_*`, `drm_gem_fb_create_with_dirty`, `drm_helper_probe_single_connector_modes`, `drm_vram_helper_mode_valid`); anchored at `KPI_ANCHOR_COUNT = 306`.
  - The 10 `hgsmi_*` / `vbva_*` symbols resolve internally across the 9 objects (defined `T`/`t` in `hgsmi_base.o` / `vbva_base.o` / `vbox_main.o`).
  - `memcpy` / `memset` exist as local (`t`) symbols in `kernel.elf` (`compiler_builtins`); do not add duplicate `#[no_mangle]` definitions that collide at link time.
  - Remaining work for a live `vboxvideo` link is runtime-only (see checklist below); no missing-link-symbol work remains.
- **Resolved stale blocker (was: `extents.rs:402` `cannot find macro vec`):** already fixed — `crates/kernel/src/fs/ext4/extents.rs:402` now uses fully-qualified `alloc::vec![]`; no `use alloc::vec;` needed. The kernel rebuild containing the `helpers.rs` anchors is in the current ELF.

### Remaining VirtualBox Graphics Work
- [x] Fix unrelated `crates/kernel/src/fs/ext4/extents.rs:402` error, rebuild kernel, and re-run the `nm` audit across all 9 `vboxvideo` `.o` objects. (Done 2026-12-27: `extents.rs` already uses `alloc::vec![]`; re-audit passes **55/55 resolved, 0 missing**.)
- [ ] Replace compile-time inline shims in `crates/linuxkpi/include/` (`devm_drm_dev_alloc`, `list_del`, `drm_fbdev_ttm_setup`, `drm_atomic_helper_shutdown`, `devm_arch_phys_wc_add`, `devm_gen_pool_create`, `devm_kcalloc`) with real runtime implementations before linking `vboxvideo` live.
- [ ] Wire `vboxvideo` C build step behind a feature gate (mirroring `e1000` in `crates/kernel/build.rs`).
- [ ] Note on 3D acceleration: VirtualBox **3D** uses **VMSVGA** (`vmwgfx`, PCI `15AD:0405`), which requires full TTM + SVGA3D command submission. `vboxvideo` (`80EE:BEEF`) covers 2D modesetting/HGSMI only.

---

## 4. Disk & Partition Discovery Audit

**What exists today:**
- `virtio::blk`, `ahci.rs` (SATA), and `nvme.rs` (NVMe) all implement the `BlockDevice` trait (`crates/kernel/src/drivers/block.rs`).
- `crates/kernel/src/drivers/nvme.rs:317` already calls `policy::partition_fence(...)` for GPT PARTUUID grants.

**What is missing:**
- [ ] **Multi-disk registry:** `drivers/block.rs` only holds one global `BLOCK_DEVICE` plus `virtio::blk::BLK_DEV` (checked first, hard-coded). Replace with a deterministic `Vec<DiskEntry>` registry (`vda`, `vdb`, `sda`, `nvme0n1`, ...).
- [ ] **Unified MBR + GPT scanner:** parse LBA 0 (MBR signature `0xAA55`, protective MBR `0xEE`, extended/logical partitions) and LBA 1 (`EFI PART` header, CRC32 check, partition entry array, backup GPT fallback at `last_lba`).
- [ ] **Partition slice wrapper:** `PartitionDev { parent, start_lba, sector_count }` implementing `BlockDevice` with bounds checking and LBA translation (`start_lba + sector`).
- [ ] **`/dev` block & partition nodes:** expose `/dev/vda`, `/dev/vda1`, `/dev/sda`, `/dev/sda1`, `/dev/nvme0n1`, `/dev/nvme0n1p1` with read/write + `BLKGETSIZE64` / `BLKSSZGET` ioctls.
- [ ] **Root/mount resolution:** let `ext2`/`ext4`/`vfat` and boot/init mount by device path, `PARTUUID=`, or filesystem `UUID=` instead of assuming a single global `BLOCK_DEVICE`.
- [ ] **Deterministic probe & rescan:** register disks in deterministic order during PCI/USB mass-storage enumeration and rescan partitions on attach.

---
**See also:** [`next-steps.md`](next-steps.md) · [`../crates/kernel/src/linuxkpi/README.md`](../crates/kernel/src/linuxkpi/README.md) · [`superpowers/plans/2026-12-05-linuxkpi-drm-plan.md`](superpowers/plans/2026-12-05-linuxkpi-drm-plan.md) · [`../STATUS.md`](../STATUS.md)
