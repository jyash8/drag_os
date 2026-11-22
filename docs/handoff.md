# Handoff: DragOS Kernel, Vulkan Support, and Compositor Progress

## Current Status & Summary

### 1. VirtIO-GPU Venus Vulkan Hardware Acceleration (RESOLVED & VERIFIED)
- **Host Memory Translation Offset Bug Fixed**:
  - In `crates/kernel/src/drivers/drm/virtgpu.rs` (`hostmem_translate`), physical address translation previously evaluated `hbase.0 + (off - base)`, which erroneously evaluated to `hbase.0 + 0` for every allocated host blob.
  - Corrected to `PhysAddr(hbase.0 + off)`. Secondary host shmem allocations (ring shmem, reply shmem, command shmem) now correctly map to their distinct physical pages in BAR 4 instead of colliding at offset 0.
- **Syncobj & Out-Fence Support**:
  - In `crates/kernel/src/drivers/drm/virtgpu.rs` (`handle_virtgpu_execbuffer`), `VIRTGPU_EXECBUF_FENCE_FD_OUT` now creates and returns a real `sys_eventfd(1, 0)` fd. This cleanly satisfies Mesa Venus's `sim_syncobj` synchronization without stomping file descriptors or failing `poll()`.
  - In `crates/kernel/src/drivers/drm/mod.rs`, implemented `DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD` and `DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE`.
- **Diagnostics Cleanup**:
  - Cleaned up temporary diagnostic prints from `virtgpu.rs`.
- **Verification**:
  - `vkprobe` runs cleanly through the Vulkan loader (`VK_LOADER=1.4.357`) and Mesa Venus driver (`libvulkan_virtio.so`).
  - Successfully detects and enumerates both host GPUs:
    * `VK_DEV0: Virtio-GPU Venus (NVIDIA GeForce RTX 3050 Laptop GPU)` (vendor `10de`, device `25a2`)
    * `VK_DEV1: Virtio-GPU Venus (Intel(R) Iris(R) Xe Graphics (ADL GT2))` (vendor `8086`, device `46a6`)
    * Returns exit code 0 (`VKRC=0`, `VENUS_FOUND=1`, `VK_DEVICES=2`).
  - Automated test `mpv_sdl` updated to assert `VKRC=0` and `VENUS_FOUND=1`, passing cleanly in ~11s.
  - `virgl_probe` (VirtIO-GPU VirGL 3D) passes cleanly in ~8s.

### 2. Automated Test Suite Results
- Full automated test suite passes **21 / 23 tests**:
  - `gbm_probe`: PASS
  - `gbm_test_guest`: PASS
  - `fence_reject`: PASS
  - `fork_test`: PASS
  - `clone_test`: PASS
  - `sig_test`: PASS
  - `test_musl`: PASS
  - `wait4_success`: PASS
  - `zombie_reaping`: PASS
  - `fork_sleep_wait`: PASS
  - `ext4_rw`: PASS
  - `net_probe`: PASS
  - `dns_probe`: PASS
  - `audio_probe`: PASS
  - `curl_probe`: PASS
  - `curl_probe_cern`: PASS
  - `ssh_probe`: PASS
  - `sshd_probe`: PASS
  - `ptyprobe`: PASS
  - `virgl_probe`: PASS
  - `mpv_sdl` (Venus Vulkan): PASS

---

## Compositor (mywima) Architecture & Vulkan Clarification

- **Does `mywima` use Vulkan directly?**
  - **No.** `mywima` is built on [Smithay 0.7](https://github.com/Smithay/smithay). Smithay composites surfaces using OpenGL ES via `GlesRenderer` (over EGL and GBM) or a software fallback (`PixmanRenderer`). Smithay does not have a Vulkan rendering backend for compositing.
- **Can applications under `mywima` use Vulkan?**
  - **Yes.** Client applications running inside DragOS (e.g., Vulkan demos, games, mpv) render via Mesa Venus (`libvulkan_virtio.so`) to DMA-BUF backed `VkImage`s (`VK_EXT_image_drm_format_modifier`).
  - These buffers are handed to `mywima` over Wayland's `zwp_linux_dmabuf_v1` protocol, where `mywima` imports them into its GLES compositing pipeline (`EGL_EXT_image_dma_buf_import`).

---

## Log Analysis & Root Cause: mywima / foot Crash

### Symptom Log
```text
[wayland] client connected
Io error: Io error: Broken pipeBroken pipe (os error  (os error 32)
32foot: registry init failed: )Backend error: 
Io error: foot: registry init failed: Broken pipeBackend error:  (os error Io error: 32Broken pipe) (os error 
32)User program exited with code 1.

User program exited with code 0.
User program exited with code 1.
User program exited with code 0.
Error: other error during loop operation: Resource temporarily unavailable (os error 11)

Caused by:
    0: Resource temporarily unavailable (os error 11)
    1: Resource temporarily unavailable (os error 11)
    2: Resource temporarily unavailable (os error 11)
User program exited with code 1.
[draginit] reaped unknown pid 12 (exit 1)
[draginit] foot (pid 17) exited (exit 1)
[draginit] mywima (pid 22) exited (exit 1)
```

### Detailed Breakdown & Root Cause

1. **`mywima` Exit Reason: `EAGAIN` (`os error 11`) in `calloop` Event Loop**:
   - `mywima`'s main KMS loop dispatches events via `event_loop.dispatch(...)` (`crates.io/crates/calloop`).
   - Calloop uses `sys_epoll_wait` to monitor file descriptors (Wayland listening socket, client connection sockets, libinput, DRM event fds).
   - In `crates/kernel/src/arch/x86_64/syscalls/epoll.rs` (`sys_epoll_wait`):
     ```rust
     let ready = check_fd_readiness(pid, target_fd);
     // ...
     } else {
         // Level-triggered: report if currently ready
         if ready != 0 {
             report = true;
         }
     }
     ```
   - **The Bug**: `check_fd_readiness` computes the full readiness bitmap (e.g. `EPOLLOUT` because socket/pipe send buffers have capacity). If `ready != 0`, `report = true` triggers, even if the caller only registered interest in `EPOLLIN`!
   - When masked at line 593:
     ```rust
     events: ready & (interest_events | EPOLLERR | EPOLLHUP)
     ```
     `out_ev.events` evaluates to `0` (`EPOLLOUT & EPOLLIN == 0`), but `count += 1` is still incremented and returned to userspace!
   - This delivers a spurious wakeup with `events = 0` to `calloop`.
   - Calloop wakes up and invokes the socket's read handler on the non-blocking stream. Because no data has arrived on the socket yet, `read()` / `recv()` returns `-1` with `errno = EAGAIN` (`os error 11`).
   - Calloop treats unexpected `EAGAIN` on a readiness-triggered source as a fatal dispatch error, printing:
     `Error: other error during loop operation: Resource temporarily unavailable (os error 11)`
     and `mywima` exits with code 1.

2. **`foot` Exit Reason: `EPIPE` (`os error 32`)**:
   - `foot` started, connected to `mywima`'s Wayland socket, and began the initial protocol handshake (`wl_display.get_registry`).
   - When `mywima` terminated due to the `EAGAIN` dispatch loop failure, the kernel closed all open file descriptors belonging to `mywima`, including the Wayland client connection socket.
   - When `foot` attempted to write to or flush the closed socket, the kernel returned `EPIPE` (`Broken pipe, os error 32`).
   - `foot` printed `foot: registry init failed: Backend error: Io error: Broken pipe (os error 32)` and exited with code 1.

---

## Action Items for Next Step

1. **Fix `sys_epoll_wait` Readiness Filtering**:
   - In `crates/kernel/src/arch/x86_64/syscalls/epoll.rs`:
     - Filter readiness by interest *before* deciding to report:
       ```rust
       let effective_ready = ready & (interest_events | EPOLLERR | EPOLLHUP);
       if effective_ready == 0 {
           continue;
       }
       ```
     - For `EPOLLET` (edge-triggered), transition tracking should also track `effective_ready` rather than unmasked `ready`.
     - Never return an event with `out_ev.events == 0`.
2. **Re-test `mywima` & `foot` Startup**:
   - Recompile kernel (`cargo run -p tools -- build-kernel`).
   - Launch graphical desktop (`cargo run -p tools -- run --gl`) and verify `mywima` and `foot` run continuously without `EAGAIN` or `EPIPE`.