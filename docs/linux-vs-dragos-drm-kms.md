# DragOS vs Linux — DRM / KMS Differences

> Companion to `docs/linux-vs-dragos-compatibility.md`. Focuses on the DRM user-space ABI,
> KMS mode-setting, GEM, PRIME, and syncobj paths.
> **Reconciled:** 2026-12-21 against `artifacts/linux-gaps/AUDIT.md` and the live tree.

## 1. DRM ioctl dispatch — completeness

Implemented (full 32-bit `_IOC` encoding, verified against `drm-uapi` pins):

| IOCTL | Nr | Handler | Linux fn |
|-------|----|---------|----------|
| VERSION | 0x00 | `handle_version` | `drm_version` |
| GET_CAP | 0x0c | `handle_get_cap` | `drm_getcap` |
| SET_CLIENT_CAP | 0x0d | `handle_set_client_cap` | `drm_setclientcap` |
| SET_MASTER | 0x1e | `handle_set_master` | `drm_setmaster_ioctl` |
| DROP_MASTER | 0x1f | `handle_drop_master` | `drm_dropmaster_ioctl` |
| MODE_GETRESOURCES | 0xA0 | `handle_get_resources` | `drm_mode_getresources` |
| MODE_GETCRTC | 0xA1 | `handle_get_crtc` | `drm_mode_getcrtc` |
| MODE_SETCRTC | 0xA2 | `handle_set_crtc` | `drm_mode_setcrtc` |
| MODE_GETENCODER | 0xA6 | `handle_get_encoder` | `drm_mode_getencoder` |
| MODE_GETCONNECTOR | 0xA7 | `handle_get_connector` | `drm_mode_getconnector` |
| MODE_OBJ_GETPROPERTIES | 0xB9 | `handle_obj_get_properties` | `drm_mode_obj_get_properties_ioctl` |
| MODE_GETPROPBLOB | 0xAC | `handle_get_prop_blob` | `drm_mode_getblob_ioctl` |
| MODE_ADDFB | 0xAE | `handle_add_fb` | `drm_mode_addfb_ioctl` |
| MODE_ADDFB2 | 0xB8 | `handle_add_fb2` | `drm_mode_addfb2_ioctl` |
| MODE_RMFB | 0xAF | `handle_rm_fb` | `drm_mode_rmfb_ioctl` |
| MODE_PAGE_FLIP | 0xB0 | `handle_page_flip` | `drm_mode_page_flip_ioctl` |
| MODE_DIRTYFB | 0xB1 | `handle_dirtyfb` | `drm_mode_dirtyfb_ioctl` |
| MODE_CURSOR | 0xA3 | `handle_mode_cursor` | `drm_mode_cursor_ioctl` |
| MODE_CREATE_DUMB | 0xB2 | `handle_create_dumb` | `drm_mode_create_dumb_ioctl` |
| MODE_MAP_DUMB | 0xB3 | `handle_map_dumb` | `drm_mode_mmap_dumb_ioctl` |
| MODE_DESTROY_DUMB | 0xB4 | `handle_destroy_dumb` | `drm_mode_destroy_dumb_ioctl` |
| MODE_GETPLANERESOURCES | 0xB5 | `handle_get_plane_res` | `drm_mode_getplane_res` |
| MODE_GETPLANE | 0xB6 | `handle_get_plane` | `drm_mode_getplane` |
| MODE_SETPLANE | 0xB7 | `handle_set_plane` | `drm_mode_setplane` |
| MODE_ATOMIC | 0xBC | `handle_atomic_commit` | `drm_mode_atomic_ioctl` |
| GEM_CLOSE | 0x09 | `handle_gem_close` | `drm_gem_close_ioctl` |
| GEM_CREATE | 0x0a | `handle_gem_create` | `drm_gem_create_ioctl` |
| PRIME_HANDLE_TO_FD | 0x2d | `handle_prime_handle_to_fd` | `drm_prime_handle_to_fd_ioctl` |
| PRIME_FD_TO_HANDLE | 0x2e | `handle_prime_fd_to_handle` | `drm_prime_fd_to_handle_ioctl` |
| SYNCOBJ_CREATE | 0xBF | `handle_syncoff_create` | `drm_syncobj_create_ioctl` |
| SYNCOBJ_DESTROY | 0xC0 | `handle_syncoff_destroy` | `drm_syncobj_destroy_ioctl` |
| SYNCOBJ_WAIT | 0xC3 | `handle_syncoff_wait` | `drm_syncobj_wait_ioctl` |
| SYNCOBJ_SIGNAL | 0xC5 | `handle_syncoff_signal` | `drm_syncobj_signal_ioctl` |
| SYNCOBJ_RESET | 0xC4 | `handle_syncoff_reset` | `drm_syncobj_reset_ioctl` |
| SYNCOBJ_HANDLE_TO_FD | 0xC1 | `handle_syncoff_handle_to_fd` | `drm_syncobj_handle_to_fd_ioctl` |
| SYNCOBJ_FD_TO_HANDLE | 0xC2 | `handle_syncoff_fd_to_handle` | `drm_syncobj_fd_to_handle_ioctl` |

VirtioGPU ioctls (all implemented): GETPARAM 0x42, EXECBUFFER 0x43, RESOURCE_CREATE 0x44,
RESOURCE_INFO 0x45, TRANSFER_FROM_HOST 0x46, TRANSFER_TO_HOST 0x47, WAIT 0x48, GET_CAPS 0x49,
RESOURCE_CREATE_BLOB 0x4A, CONTEXT_INIT 0x4B, MAP 0x41.

> Note: Linux has no `VIRTGPU_CONTEXT_CREATE`/`CONTEXT_DESTROY`; contexts are created implicitly
> via EXECBUFFER (virgl) or CONTEXT_INIT (Venus). Do not invent them.

### Missing ioctls (reconciled 2026-12-21)

| IOCTL | Nr | Status | Evidence / Note |
|-------|----|--------|-----------------|
| MODE_OBJ_SETPROPERTY | 0xBA | **FIXED** | `drivers/drm/mod.rs:1139,1367` (*was: missing*) |
| MODE_GETFB | 0xAD | **FIXED** | `drivers/drm/mod.rs:1148-1152` (*was: missing*) |
| MODE_GETFB2 | 0xCE | **FIXED** | `drivers/drm/mod.rs:1148-1152` (fills linear modifier) |
| MODE_CLOSEFB | 0xD0 | **FIXED** | `drivers/drm/mod.rs:1148-1152` (*was: missing*) |
| WAIT_VBLANK | 0x3a | **FIXED** | `drivers/drm/virtgpu.rs:3957` (non-blocking answer only) |
| MODE_CURSOR2 | 0xBB | **FIXED** | `drivers/drm/mod.rs:1156,4768-4879` (hotspot clamped) |
| SYNCOBJ_TRANSFER | 0xCC | **FIXED** | `drivers/drm/mod.rs:1189-1196`, `drivers/drm/syncobj.rs` |
| SYNCOBJ_QUERY | 0xCB | **FIXED** | `drivers/drm/mod.rs:1189-1196`, `drivers/drm/syncobj.rs` |
| SYNCOBJ_TIMELINE_WAIT/SIGNAL | 0xCA/0xCD | **FIXED** | `drivers/drm/mod.rs:1189-1196`, `drivers/drm/syncobj.rs` |
| SYNCOBJ_EVENTFD | 0xCF | **FIXED** | `drivers/drm/mod.rs:1189-1196`, `drivers/drm/syncobj.rs` |
| MODE_GETGAMMA / SETGAMMA | 0xA4/0xA5 | **FIXED** *(post-audit; AUDIT.md listed OPEN ENOTTY)* | `drivers/drm/mod.rs:1361-1362,4011,4052` |
| MODE_SETPROPERTY | 0xAB | **FIXED** *(post-audit; AUDIT.md listed OPEN)* | `drivers/drm/mod.rs:1351` (`handle_mode_set_property`) |
| MODE_CREATE_LEASE / LIST_LESSEES / GET_LEASE / REVOKE_LEASE | 0xC6–0xC9 | **OPEN (low)** | not in dispatch → `ENOTTY`; no leasing |
| GEM_FLINK / GEM_OPEN | 0x07/0x0b | **OPEN (low)** | not in dispatch → `ENOTTY`; PRIME is the supported path |
| GET_UNIQUE / GET_MAGIC | 0x01/0x02 | **OPEN (low)** | not in dispatch (`AUTH_MAGIC` is handled) |

## 2. Atomic commit

- Defined flags: `DRM_MODE_ATOMIC_TEST_ONLY`, `NONBLOCK`, `ALLOW_MODESET`, `PAGE_FLIP_EVENT`, `PAGE_FLIP_ASYNC`.
- **Validation — FIXED (residual):** `drivers/drm/mod.rs:2364-2445` runs cross-object/id/blob/fb/crtc validation for both `TEST_ONLY` and commit. *was: `TEST_ONLY` returned 0 with no checks.* Residual: no plane-format or mode-clock check.
- **IN PROGRESS:** `NONBLOCK` / `out_fence_ptr` output (`drivers/drm/virtgpu_submit.rs:185-218`).

## 3. Property system

- Implemented: `obj_get_properties`, `get_property`, `MODE_OBJ_SETPROPERTY` (`drivers/drm/mod.rs:1139,1367`), `MODE_SETPROPERTY` (`:1351`), `create_prop_blob`/`get_prop_blob`/`destroy_prop_blob`.
- **OPEN:** standard EDID blob (connector), DPMS/scale properties, damage-clip plane property (`drm_plane_enable_fb_damage_clips`), preferred-mode blob flag.

## 4. Capabilities (`DRM_CAP_*`)

- **Match / FIXED:** `DUMB_BUFFER=1`, `DUMB_PREFERRED_DEPTH=32`, `DUMB_PREFER_SHADOW=0`, `CRTC_IN_VBLANK_EVENT=1`, `PRIME=IMPORT|EXPORT`, `SYNCOBJ=1`, `VBLANK_HIGH_CRTC=1` (`drivers/drm/mod.rs:3797`, *post-audit; was 0*), `TIMESTAMP_MONOTONIC=1` (`:3805`, *post-audit; was 0*), `CURSOR_WIDTH` (`:3810`, *post-audit; was absent*).
- **Explicit 0:** `ASYNC_PAGE_FLIP` (`:3808`), `ADDFB2_MODIFIERS` (`:3814`), `PAGE_FLIP_TARGET` (`:3816`).

## 5. Planes

- Primary plane: 5 formats (XRGB8888, ARGB8888, XBGR8888, ABGR8888, RGB565).
- Cursor plane: 1 format (ARGB8888), 64×64 max; **OPEN:** no universal-plane cursor support in `SETPLANE` (`drivers/drm/mod.rs:1899-2073`) — legacy `MODE_CURSOR`/`CURSOR2` drive it with hotspot clamping.
- **OPEN:** `set_plane` does not validate fb format against the plane's formats list, nor full src bounds / damage clips (`drivers/drm/mod.rs:1899-2073`).
- **DELIBERATE:** No `SCALING_MODE`/`SCALING_FILTER`/`ROTATION` properties (virtio-gpu 2D path offers no scaling).

## 6. Connectors / CRTCs

- **DELIBERATE:** Single CRTC (id=1), one encoder, one HDMI-A connector (single virtio-gpu output).
- **FIXED** *(post-audit; AUDIT.md listed OPEN)*: CRTC disable (`fb_id == 0`) works in both `set_crtc` and `handle_page_flip` (`drivers/drm/mod.rs:5054-5079`). *was: `page_flip(fb_id=0)` returned `ENOENT`.*
- **OPEN:** EDID blob, DPMS, and scale connector properties (EDID is parsed internally for the native mode).

## 7. GEM

- Dumb create/destroy/map implemented; `dumb_create` now uses upstream's exact arithmetic (`pitch = width*4`, `size = ALIGN(pitch*height, PAGE_SIZE)`) — the former G1/G2 divergences (64-byte pitch alignment, unpage-aligned size) are resolved.
- **`DRM_IOCTL_GEM_CREATE` implemented** (`0xC010640A`, `DrmGemCreate { size, handle, flags }`): allocates page-aligned guest RAM, zero-fills it, and registers it in `DrmDevice::gem_objects`. Enabled the generic GEM path Mesa/virgl may use beyond dumb buffers.
- **Process-exit GEM cleanup implemented**: `DrmDevice` tracks `owner_pid` on every `DumbBuffer`; `tasks::exit_thread_internal` last-thread exit calls `cleanup_process_resources(pid)` (released after the process lock, respecting AGENTS.md lock order) and unrefs each DmaBuf fd's resource on last close. Mirrors Linux's `drm_gem_release` — resources no longer leak across process exits.

## 8. PRIME

- `handle_prime_handle_to_fd`/`fd_to_handle` create a `DmaBufFile` backing a real VFS fd. **The fd now carries its own guest physical address and size**, so `mmap` resolves the buffer directly from the fd without any global registry — and a dma-buf fd received over `SCM_RIGHTS` maps to the same physical memory in the receiving process. This is the self-describing `dma_buf` property (Linux's `dma_buf` carries a `struct page`/iommu mapping; ours carries the HHDM physical address, which is equivalent on the QEMU/virtio-gpu host).
- **Cross-process sharing works**: `sys_sendmsg`/`sys_recvmsg` SCM_RIGHTS clone the `VNode::DmaBuf` (an `Arc<SpinLock<DmaBufFile>>` Arc clone) into the receiver's fd table, and `sys_mmap` maps it via the carried physical address.
- `req.flags` is now honored on export: `DRM_CLOEXEC` installs the fd close-on-exec, `DRM_RDWR` makes the dma-buf file writable (default `O_RDONLY`), and any other bit is `-EINVAL` — matching `drm_gem_prime_handle_to_fd`. Previously the flags were ignored and every export produced a non-cloexec `O_RDWR` fd.
- Still no IOMMU attach/detach (DragOS has no IOMMU; the HHDM-mapped physical address is coherent on the x86-64 host).
- **Not a `dma_buf`/`sg_table` port.** Upstream's `virtgpu_dma_buf_import_sgt()` / `gem_prime_export()` build a `struct dma_buf` over an `sg_table` of the GEM object's pages. DragOS has neither a `dma_buf` nor an `sg_table` subsystem; the observable contract (an fd that `mmap`s and survives `SCM_RIGHTS` across processes, carrying the same guest-physical memory) is provided by the self-describing `DmaBufFile` shim above. Porting the upstream scatterlist path would mean introducing both subsystems and has no in-guest consumer, so it stays in `virtgpu_drv.rs::NOT_YET_PORTED`.

## 9. Submit / fences

- **Fence wait is now interruptible, not a busy-spin**: `handle_virtgpu_execbuffer` replaced its `spin_loop()` fence wait with `PendingBlock::Sleep { deadline }` parks (1ms quants driven by the timer tick, which both reaps completions via `reap_gpu_fences` and sweeps the park). The syscall thread yields the CPU instead of burning it, while still bounding the wait at 5s worst-case.
- Underlying `submit_3d` remains synchronous (busy-waits the virtio control-ring completion with interrupts masked); the async `submit_3d_async` + timer-tick `reap_all_completions` path exists but execbuffer still uses the sync path for fence fidelity. A full IRQ-driven async submit (no busy-wait at all) is the remaining item.
