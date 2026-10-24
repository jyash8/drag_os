# HANDOFF — mywima compositor
Date: 2026-10-24

## What is mywima?
A Rust Wayland compositor built on `smithay 0.7.0`. Single crate, two backends:
- `winit` — for host development (enabled with `--features winit`)
- `kms` — for QEMU/DragOS (default features, i.e. `--features kms`)

## Current status
All open issues from previous handoff addressed. Both backends compile cleanly and pass the test suite:

```sh
cargo test --features winit
cargo test --features kms
cargo build --release --features winit   # host compositor
cargo build --release --features kms     # VM compositor
```

## Resolved Issues

### 1. Text rendering & TitleText lifecycle in KMS (RESOLVED)
- **Fix:**
  - Added `clear_title_cache` flag to `State`.
  - Proactively set `clear_title_cache = true` and `render_requested = true` in `toplevel_destroyed` and `new_toplevel`.
  - In KMS render loop, flushed `title_texts` cache when `clear_title_cache` is set, and retained only living elements (`w.alive() && space.elements().any(...)`).
  - Added `has_dead_window()` to `Workspaces` checking all windows (tiled, floating, fullscreen, maximized) so unannounced client deaths/crashes trigger geometry refresh and cache cleanup immediately.
  - Skip drawing server-side titlebars for windows requesting CSD (`state.csd_windows`).
  - Skip drawing server-side titlebars for dead windows (`!window.alive()`).
  - Added titlebar & close-button click hit testing in `kms.rs` so clicking close sends `toplevel.send_close()` and clicking/dragging titlebar focuses/moves the window.

### 2. KMS backend syntax break (RESOLVED)
- **Status:** Verified clean build with `--features kms`. The delimiter closure issue at libinput callback was resolved.

### 3. xdg-decoration client-side request tracking (RESOLVED)
- **Fix:** In `src/state.rs`, updated `XdgDecorationHandler::request_mode` and `unset_mode` to configure `state.decoration_mode` on the toplevel pending state and call `toplevel.send_configure()`, correctly ACKing client mode requests (e.g., SDL / GTK).

### 4. Floating windows snap-back & clamping (RESOLVED)
- **Fix:**
  - In both `kms.rs` and `winit.rs`, drag-release on a tiled window (`was_tiled == true`) now calls `workspaces.refresh_geometry(&mut space)` and requests render, restoring it to its tiled layout rect.
  - If the window was floating, its final position is persisted via `workspaces.record_floating_pos`.
  - In `winit.rs`, removed early `return;` on button release so pointer button release events are forwarded without getting stuck.
  - Clamped window motion during dragging in both relative and absolute handlers so windows cannot escape beyond screen boundaries or go behind the status bar / above the top edge.

### 5. Status bar chrome sizing & hit detection (RESOLVED)
- **Fix:**
  - Replaced hardcoded `primary_output_size` logic with dynamic `output.current_mode()` logical dimensions across `kms.rs` for terminal button, status bar, and wallpaper elements.
  - Made status bar terminal button click detection dynamic based on output height instead of hardcoded 775px.
  - Added status bar terminal button hit detection to `winit.rs`.

### 6. Kitty Terminal Launching & Autostart in Winit Backend (RESOLVED)
- **Fix:**
  - In `src/backends/winit.rs`, if `config.autostart` is empty, fallback to spawning the configured terminal (`config.terminal`, defaulting to `kitty`).
  - Added `--single-instance=false` when spawning `kitty` during autostart and status-bar button clicks (preventing it from trying to connect to the host's running kitty instance instead of mywima).
  - Passed `WAYLAND_DISPLAY`, `XDG_RUNTIME_DIR`, and Wayland backend variables when clicking the status bar terminal button in `winit.rs`.
  - Updated `~/.config/mywima/config.toml` to set `autostart = ["kitty"]`.
  - Verified with live execution: kitty launched automatically on winit startup, mapped and tiled inside mywima (captured screenshot at `screenshots/winit_kitty_screenshot.png`).

### 7. Server-side Titlebars and Close Button in Winit Backend (RESOLVED)
- **Fix:**
  - Brought server-side titlebars and close button rendering into `src/backends/winit.rs`.
  - Added cached title text rasterization with lifecycle eviction (`clear_title_cache` and `alive()` filter).
  - Added titlebar and close button click hit testing in `winit.rs` (`is_close -> toplevel.send_close()`, titlebar drag -> window move grab).
### 8. Client-side Decorations Enforced (RESOLVED)
- **Fix:**
  - In `src/state.rs`, configured `XdgDecorationHandler` (`new_decoration`, `request_mode`, `unset_mode`) to enforce `Mode::ClientSide` and record surfaces in `csd_windows`.
  - When clients negotiate decorations, `mywima` tells them to draw their own (CSD) and avoids drawing any overlapping server-side titlebars or extra borders.
  - Verified live: captured [`screenshots/winit_client_decorations.png`](screenshots/winit_client_decorations.png) showing clean Kitty terminal without duplicate or overlapping server-side titlebars.

### 9. Dynamic Window Geometry on Host Resizing in Winit Backend (RESOLVED)
- **Fix:**
  - In `src/backends/winit.rs`, updated `WinitEvent::Resized { size, scale_factor }` to reconfigure output mode, update output scale, remap the output in `space`, and invoke `workspaces.refresh_geometry(&mut space)` with `render_requested = true`.
  - Tiled and floating windows now dynamically adapt and re-tile whenever the host window is resized or moved across displays.

## Key files modified
- `src/backends/kms.rs`: Titlebar click handling, snap-back, window clamping, dynamic output sizing, title cache lifecycle, front-to-back decoration rendering.
- `src/backends/winit.rs`: Server-side titlebar and close button rendering, title text caching, titlebar click/close hit testing, terminal button click with environment/single-instance args, autostart fallback, snap-back on release, window motion clamping.
- `src/element.rs`: Reordered titlebar rendering (text and close glyph first, then button, then background); replaced non-ASCII glyph with `"X"`.
- `src/state.rs`: `clear_title_cache` flag, decoration configure acks in `XdgDecorationHandler`, render requests on toplevel create/destroy.
- `src/workspace.rs`: `has_dead_window` check covering all workspace windows, `record_floating_pos` helper.
- `~/.config/mywima/config.toml`: Updated `border_gap = 0` and `autostart = ["kitty"]`.

## How to test / run
- **Unit tests:** `cargo test` and `cargo test --features winit`
- **Host run:** `cargo run --release --no-default-features --features winit`
- **VM build:** `cargo build --release --features kms`