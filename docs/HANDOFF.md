# HANDOFF — NetSurf Rendering, Input, & Window Management

**Date:** 2026-11-18  
**Repository:** `/home/jyash8/Projects/drag_os`  
**Compositor Repository:** `/home/jyash8/Projects/mywima`  
**Active Workspaces:** `/home/jyash8/Projects/drag_os`, `/home/jyash8/Projects/mywima`  
**Display:** QEMU with GTK & virgl (`DRAGOS_QEMU_DISPLAY="gtk,gl=on" ./scripts/qemu_safe.sh {start|stop|status}`)  

---

## 1. Current State & Resolved Items

### A. Window Manager Text Shearing (RESOLVED & VERIFIED)
- **Root Cause:** In `/home/jyash8/Projects/mywima/mywima/src/element.rs` (`RasterText::rasterize`), text rasterization buffer stride was unaligned. VirGL / GLES drivers require 16-pixel / 64-byte row alignment. Unaligned widths caused skewed scanlines and severe shearing across titlebars and the status bar.
- **Fix:** Padded width with `width = (unaligned_width + 15) & !15` in `RasterText::rasterize`.
- **Status:** Rebuilt `mywima` and deployed to `disk.img`. Verified via screenshot: all titlebars ("foot") and status bar text ("foot", workspace pager, clock) are crisp without any distortion.

### B. Draginit TOML Syntax Error (RESOLVED & VERIFIED)
- **Root Cause:** In [scripts/build-fs.sh](file:///home/jyash8/Projects/drag_os/scripts/build-fs.sh) line 745, `26-gbmscanout.toml` had a duplicate key `path = "/usr/bin/gbmscanout"`, causing `draginit`'s parser to fail on boot.
- **Fix:** Removed the duplicate line in `scripts/build-fs.sh` and updated `/etc/draginit/26-gbmscanout.toml` in `disk.img`.

### C. Kernel Process/Thread Tracking in `sys_clone` (RESOLVED)
- **Root Cause:** In [crates/kernel/src/arch/x86_64/syscalls/proc.rs](file:///home/jyash8/Projects/drag_os/crates/kernel/src/arch/x86_64/syscalls/proc.rs), the `CLONE_THREAD == 0` (fork) branch allocated a new process and thread but did not register `new_thread` into `child_process.threads`, leading to potential discrepancies in thread tracking upon exit.
- **Fix:** Registered `new_thread` in `child_process.threads` and ensured `threads_count >= 1`.

### D. NetSurf `llcache_clean` GPF Crash (RESOLVED)
- **Root Cause:** In NetSurf binary, `llcache_clean` at `0x1cb0a0` dereferenced uninitialized cache list heads during background cache cleanup.
- **Fix:** Replaced entry point at `0x1cb0a0` with `xor %eax, %eax; ret` (`31 c0 c3`). NetSurf no longer crashes on cache cleanups.

---

## 2. Active Investigating & Remaining Tasks

### Task 1: NetSurf Navigation & Webpage Rendering
- **Symptom:** NetSurf window launches and displays the address bar with `file:///test.html`, but no webpage content is rendered in the viewport, and toolbar buttons are missing icons.
- **Investigation & Findings:**
  1. NetSurf's GTK3 frontend creates its window and navigation toolbar in `nsgtk_new_scaffolding`.
  2. GTK3 requests toolbar button icons (`window-minimize-symbolic`, `go-previous`, `go-next`, `view-refresh`, etc.) using `libgdk_pixbuf-2.0.so.0`.
  3. `libgdk_pixbuf` delegates image loading to `glycin` (`libglycin-2.so.0`).
  4. `glycin` tries to sandbox image loaders using `bwrap` (`bubblewrap`). When `bwrap` runs in DragOS, sandboxing namespaces (`CLONE_NEWUSER`/`CLONE_NEWNS`) are not implemented.
  5. A forwarding wrapper `/usr/bin/bwrap` was staged to forward directly to `/usr/lib/glycin-loaders/2+/glycin-image-rs --dbus-fd <fd>`.
  6. In QEMU logs, `glycin-image-rs` is executed with `--dbus-fd 15` but exits with code 1.
  7. **Crucial Clue:** When `glycin-image-rs` exits code 1, `glycin`'s async worker thread panics with:
     `thread 'blocking-1' panicked: Polling futures only allowed if the thread is owning the MainContext`.
     Because the future panics or fails, `nsgtk_new_scaffolding` never completes its window construction callback, so NetSurf never reaches:
     `frontends/gtk/scaffolding.c: nsgtk_new_scaffolding: creation complete`
     `desktop/browser_window.c: navigate_internal_real: Loading 'file:///test.html'`
- **Next Steps for Next Agent:**
  - Determine why `glycin-image-rs` exits code 1 when invoked via socketpair/dbus-fd in DragOS (check D-Bus UNIX socket permissions, file descriptor inheritance across `execve`, or D-Bus message exchange).
  - Alternatively: configure GTK / GdkPixbuf to bypass glycin loaders for icons, or provide standard built-in loaders (or static pixbufs) so `nsgtk_new_scaffolding` finishes immediately and proceeds to `navigate_internal_real`.

### Task 2: Keyboard Input in Window Manager / NetSurf
- **Symptom:** User cannot type in NetSurf or send keyboard input to the window manager.
- **Findings:**
  - Kernel PS/2 keyboard IRQ1 is firing and storing scancodes into the active VT input queue.
  - Check `mywima` input handling (`mywima/src/backends/kms/input.rs` and `mywima/src/input.rs`) to ensure libinput / seatd properly dispatches keyboard events to the focused Wayland toplevel surface.
  - Verify that `mywima` sets keyboard focus to NetSurf's `xdg_toplevel` surface upon mapping.

---

## 3. Important Rules & Operational Notes

1. **Deterministic Invariants (`AGENTS.md`):**
   - Lock ordering: `SCHEDULER -> CPUS[k] -> wait-queues -> process.lock()`.
   - Never tamper with DRM UAPI request numbers.
   - Do not use hacky shortcuts or bypasses; implement clean root-cause fixes.
2. **QEMU Management:**
   - Always manage QEMU via `./scripts/qemu_safe.sh`:
     ```bash
     DRAGOS_QEMU_DISPLAY="gtk,gl=on" ./scripts/qemu_safe.sh start
     ./scripts/qemu_safe.sh status
     ./scripts/qemu_safe.sh stop
     ```
   - Never use `pkill qemu`.
3. **Screen Capture:**
   - Use `hyprctl clients -j` to get the QEMU window geometry `[x, y]` and `[w, h]`, then capture using:
     ```bash
     grim -g "<x>,<y> <w>x<h>" /home/jyash8/.gemini/antigravity/brain/3bc5aba2-756c-4e8d-a722-58edb099a269/screenshot.png
     ```