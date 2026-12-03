# White Noise / Diagonal Shearing Root Cause & Fix

## Symptom
`mywima` window decorations, status bar, and borders rendered cleanly, while `foot` (a `wl_shm` Wayland client) rendered with diagonal white/blue/grey stripes inside its tiled client area.

## Root Cause
1. **Unaligned `wl_shm` buffer stride in `foot` / `mywima`:**
   - On a `1280x800` screen, `mywima`'s dwindle layout tiles `foot` to `1260x705` (`stride = 5040` bytes, `5040 % 64 = 48`), which is **not** 16-pixel / 64-byte aligned.
   - `mywima`'s own `RasterText` explicitly pads texture widths to 16 pixels (`(unaligned_width + 15) & !15`) to avoid VirGL/GLES pitch-alignment shearing, whereas Smithay's `ImportMemWl::import_shm_buffer` uploads `foot`'s unpadded `1260x705` buffer (`format=1` / `BGRA_EXT`, `stride=5040`) directly.
2. **Kernel DRM/KMS & SyncObj deviances:**
   - `wait_in_syncobjs` in `crates/kernel/src/drivers/drm/virtgpu.rs` reset `VIRTGPU_EXECBUF_SYNCOBJ_RESET` *before* checking `so.is_signaled()`, causing reset-on-in-syncobj submits to fail with `EBUSY`.
   - `RESOURCE_CREATE_BLOB` inserted `HOST3D` blobs (`phys == 0`) into `dumb_buffers`, creating a physical-address-0 `mmap` hazard.
   - `VNode::DrmDevice` in `poll()` returned `0` immediately instead of setting `watch_pipe = true` when no events were pending.
   - `MODE_PAGE_FLIP` mutated `crtc.fb_id` before validating `fb_id`, and `SYNCOBJ_WAIT` treated `timeout_nsec` as relative instead of absolute `CLOCK_MONOTONIC`.

## Fixes Applied
- **VirtIO-GPU & SyncObj parity:**
  - `crates/kernel/src/drivers/virtio/gpu.rs`: Added missing `padding: u32` to `VirtioGpuRespCapsetInfo` (40 bytes matching `<linux/virtio_gpu.h>`).
  - `crates/kernel/src/drivers/drm/virtgpu.rs`: Checked `so.is_signaled()` before resetting in `wait_in_syncobjs`; guarded `dumb_buffers.insert(...)` in `RESOURCE_CREATE_BLOB` with `if phys.0 != 0`.
  - `crates/kernel/src/drivers/drm/mod.rs`: Fixed `SYNCOBJ_WAIT` to use absolute `CLOCK_MONOTONIC` deadlines.
- **DRM/KMS & `mmap` parity:**
  - `crates/kernel/src/arch/x86_64/syscalls/fsio/poll.rs`: Set `watch_pipe = true` for `VNode::DrmDevice` when no events are pending.
  - `crates/kernel/src/drivers/drm/mod.rs`: Validated `fb_id` before mutating `crtc.fb_id` in `MODE_PAGE_FLIP`; fixed `MODE_RMFB` (`ENOENT`), `GEM_CLOSE` (`EINVAL`), and `PRIME_FD_TO_HANDLE` (`EBADF`) return codes; added per-`drm_file` `file_id`, `renderD128` ioctl gating (`EACCES`), and synthetic VMA offsets (`DrmDevice::alloc_mmap_offset`).
  - `crates/kernel/src/arch/x86_64/syscalls/mod.rs`: Validated `phys != 0` and `off < size` and mapped `phys + off` in `DmaBuf` `mmap`.
  - `crates/kernel/src/memory/space.rs` & `crates/kernel/src/drivers/drm/types.rs`: Protected `VmaKind::Device` VMAs from COW splitting on `fork()` and `dealloc_pages()` on teardown, and added `Drop` refcounting on `DmaBufFile`.

## Verification
- `cargo run -p tools -- build-kernel && cargo run -p tools -- build-fs` succeeded with 0 errors.
- `cargo run -p tools -- test --filter mmap_cow` and `cargo run -p tools -- test --filter kms_fault` passed.
- Booted QEMU (`cargo run -p tools -- run`) and verified in `artifacts/mywima_verify.png` that `mywima` and `foot` render cleanly with no white-noise or shearing artifacts.
