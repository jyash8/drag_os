# HANDOFF — Epiphany Browser, SMP TLB Invalidation, and Compositor SHM

> **2026-12-01 — Cross-kernel Linux-compatibility audit:** see **`docs/linux-vs-dragos-compatibility.md`**
> (consolidated, severity-ranked) and per-subsystem companions:
> `docs/linux-vs-dragos-drm-kms.md`, `docs/linux-vs-dragos-fs.md`,
> `docs/linux-vs-dragos-network.md`, `docs/linux-vs-dragos-signals-threads.md`,
> `docs/linux-vs-dragos-virtio.md`. Highest-priority fixes (in order): shared-futex pid
> matching (C1), fd access-mode enforcement (C2), `O_CLOEXEC` on open (H1),
> `kill(-pgid)` group kill (H5), real `access(2)` (H2), PRIME dma-buf + `SO_REUSEADDR` (C4/C5).

> **2026-12-02 — Graphics-subsystem Linux-alignment (all four gaps closed):** `DRM_IOCTL_GEM_CREATE`
> (`0xC010640A`, `DrmGemCreate { size, handle, flags }`) implemented with page-aligned zeroed
> guest RAM and a `DrmDevice::gem_objects` registry; correct on close and process-exit
> (`GemObject.owner_pid`). Process-exit GEM cleanup (`cleanup_process_resources`, gated on the
> last thread, after the process lock is dropped). PRIME dma-buf fds now carry their own guest
> physical address (`DmaBufFile.phys`), so `mmap` and cross-process SCM_RIGHTS transfers resolve
> the buffer self-descriptively without a global registry. `handle_virtgpu_execbuffer`'s fence
> wait is interruptible (`PendingBlock::Sleep { deadline }` parks instead of a `spin_loop()`).

**Date:** 2026-11-22  
**Repository:** `/home/jyash8/Projects/drag_os`  
**Compositor Repository:** `/home/jyash8/Projects/mywima`  
**Active Workspaces:** `/home/jyash8/Projects/drag_os`, `/home/jyash8/Projects/mywima`  
**QEMU Command:** `./scripts/qemu_safe.sh {start|stop|status}` (Always use `qemu_safe.sh`, never `pkill qemu`)  
**Kernel Reference:** [`AGENTS.md`](file:///home/jyash8/Projects/drag_os/AGENTS.md)  

---

## 1. Accomplishments & Resolved Items

### A. D-Bus Session Bus & `xdg-portal` Integration (RESOLVED & VERIFIED)
- **Symptom:** Epiphany logged:
  ```
  Failed to create XdpPortal instance: Cannot autolaunch D-Bus without X11 $DISPLAY
  Failed to create XdpPortal instance: The connection is closed
  ```
- **Root Cause:** Epiphany and GTK4 apps query the session bus for `org.freedesktop.portal.Desktop`. `dbus-daemon` was running, but `userspace/xdg-portal` had never been registered as a background service in `/etc/draginit`.
- **Fix:**
  - Added [`08-portal.toml`](file:///home/jyash8/Projects/drag_os/scripts/build-fs.sh#L774-L786) into `scripts/build-fs.sh` under `uid = 1000`, depending on `dbus-daemon`.
  - Configured `dbus-daemon` with `--address=unix:path=/run/user/1000/bus` and fixed permissions on `/run/user/1000/bus` (`VNode::UnixSocket` chmod allowed in [`crates/kernel/src/fs/vfs.rs`](file:///home/jyash8/Projects/drag_os/crates/kernel/src/fs/vfs.rs#L316) and [`fsio.rs:sys_chmod`](file:///home/jyash8/Projects/drag_os/crates/kernel/src/arch/x86_64/syscalls/fsio.rs#L3680)).
  - Verified on live QEMU boot:
    ```
    [xdg-portal] connected as :1.0
    [xdg-portal] owns org.freedesktop.portal.Desktop
    ```
  - `libportal` critical failure messages are gone.

### B. Spurious / Stale TLB User Page Faults Handled (RESOLVED)
- **Symptom:** Epiphany threads crashed at `cr2=0x70229c00fee0` with `err=111` ($P=1, W=1, U=1$), while inspecting the page table showed PTE `0x67` (Present=true, Writable=true, User=true).
- **Root Cause:** Under SMP (QEMU SMP 2), when a page is demand-paged or made writable by another CPU, the other core retains a stale TLB entry without cross-core TLB shootdown.
- **Fix:** In [`crates/kernel/src/interrupts.rs`](file:///home/jyash8/Projects/drag_os/crates/kernel/src/interrupts.rs#L365-L383), added a check in the user fault path: if the leaf PTE is present, user-accessible, and writable (or read-only on read fault), it executes `invlpg(cr2)` and returns directly to user mode rather than terminating the process with `SIGSEGV`.

### C. `sys_mmap` Global `prime_handles` Collision Fix (RESOLVED)
- **Root Cause:** In [`crates/kernel/src/arch/x86_64/syscalls/mod.rs`](file:///home/jyash8/Projects/drag_os/crates/kernel/src/arch/x86_64/syscalls/mod.rs), `sys_mmap` fell back to a global `GLOBAL_DRM.prime_handles` map indexed by `fd`. When Epiphany opened a regular file whose fd collided with an earlier PRIME export handle, `mmap` treated it as a `Device` mapping (`mmap_device`), mapping a physical page instead of COW file cache and crashing dynamic loader memory init.
- **Fix:** Removed global `prime_handles` fallback; DMA-BUF lookups are now exclusively resolved via `VNode::DmaBuf` from the caller's process fd table.

### D. Tmpfs Shared Memory DSO Cache Key Mismatch Fix (RESOLVED & VERIFIED)
- **Symptom:** Wayland SHM buffers for `fixed_size_test` and `foot` rendered corrupt diagonal stripes / shearing across the window.
- **Root Cause:** In [`crates/kernel/src/fs/tmpfs.rs`](file:///home/jyash8/Projects/drag_os/crates/kernel/src/fs/tmpfs.rs#L270), `read_at()` queried `dsocache::lookup_and_retain(self.cache_id, page_no)` using a page index (0, 1, 2...), while `filemmap.rs` inserts cached frames keyed by **byte offset** (`page_no * 4096`).
- **Fix:** Corrected `page_byte_off = page_no * TMPFS_PAGE as u64` in `tmpfs.rs`.
- **Verification:** Captured screenshot with `fixed_size_test` ([foot_render_check.png](file:///home/jyash8/.gemini/antigravity/brain/3bc5aba2-756c-4e8d-a722-58edb099a269/foot_render_check.png)), confirming pixel-accurate interior rendering and crisp borders without diagonal shearing.

---

## 2. In-Progress & Next Tasks

### Task 1: Cross-Core TLB Shootdown via IPI
- **Requirement:** Implement proper cross-core TLB shootdown in [`crates/kernel/src/smp.rs`](file:///home/jyash8/Projects/drag_os/crates/kernel/src/smp.rs#L1211-L1228):
  ```rust
  pub fn flush_tlb_page(addr: u64);
  pub fn flush_tlb_all_cores();
  ```
- **Current State:** Both functions currently flush only the local core via `invlpg` / `mov cr3, reg`.
- **Implementation Plan:**
  1. Allocate an IDT vector for TLB shootdown IPI (e.g. vector `0xFD` or `0xFE`).
  2. Maintain a target address variable / atomic mask of pending cores.
  3. Send an IPI (`lapic.send_ipi(...)`) to other active AP cores.
  4. In the IPI handler, execute `invlpg` (or reload CR3) and clear the core's acknowledgment bit.
  5. Wait for target cores to acknowledge before returning, ensuring memory changes are globally visible.

### Task 2: Terminal Configure Redraw
- **Issue:** In [`/home/jyash8/Projects/mywima/foot/src/main.rs`](file:///home/jyash8/Projects/mywima/foot/src/main.rs#L360-L375), `xdg_toplevel::Event::Configure` updates `win_w` and `win_h`, but does not immediately call `state.draw(&qh)` if `state.configured` is already true. It relies on subsequent PTY output to redraw, which can leave the first frame at the unconfigured $800 \times 600$ default size.
- **Fix:** Call `state.draw(qh)` directly in `xdg_toplevel::Event::Configure` whenever window dimensions change.

### Task 3: Epiphany Webpage Rendering & Screenshot Verification
- Epiphany spawns `WebKitNetworkProcess` and initializes its WebKit engine.
- Verify its Wayland surface commits and capture a screenshot of `file:///root/test.html` rendered in the browser.
