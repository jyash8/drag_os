# HANDOFF — mywima compositor
Date: 2026-10-29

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

### 10. KMS Backend Modularization (RESOLVED)
- **Problem:** `src/backends/kms.rs` grew to ~2500 lines, mixing uevent handling, input loops, damage calculation, DRM ioctls, and rendering.
- **Fix:** Split `kms.rs` into structured submodules under `src/backends/kms/`:
  - `damage.rs`: `send_frame_damage`, `DrmClipRect`, `DrmFbDirtyCmd`, `CrtcReq`, ioctl definitions.
  - `uevent.rs`: Netlink uevent socket (protocol 15) and `drain_uevents`.
  - `input.rs`: `InputContext`, input event loop (keyboard, pointer, device hotplug), edge resize detection, cursor shape updates, tap-to-click.
  - `render.rs`: `RenderState`, swapchain buffer management, raster text caching, animation tick, damage-based rendering, frame presentation.
  - `mod.rs`: DRM/GBM/EGL initialization, connector/CRTC mode enumeration, and main KMS dispatch loop.

### 11. Floating Windows Occupying Tiling Space (RESOLVED)
- **Problem:** Floating windows (dialogs, fixed-size windows, or windows toggled to float) were taking space in the dwindle tiling layout, leaving empty tile slots or shrinking adjacent tiled windows.
- **Root Causes:**
  1. At `new_toplevel` time, clients have not yet sent bounds (`set_min_size`/`set_max_size`) or parent surface (`is_dialog`), causing all windows to initially enter `ws.windows` (tiled).
  2. `refloat_if_fixed_size` only checked `is_fixed_size(&window)` (min == max), ignoring dialogs (`is_dialog(&window)` / `parent.is_some()`). Dialogs remained trapped in `ws.windows` indefinitely.
  3. When `refloat_if_fixed_size` moved a window to `ws.floating_windows`, it omitted `self.refresh_geometry(space)` and returned `refloated = true`, which caused `state.rs` to skip `refresh_geometry`. The remaining tiled windows never expanded to occupy the vacated space.
  4. Floating window insertion (`insert_window`) and recentering (`recenter_floating`) did not refresh geometry, leaving `target_layout` and `layout` out of sync.
  5. Toggled/refloated floating windows were not unconstrained (`state.size = None`), causing clients to retain their previously assigned tile dimensions.
- **Fixes Applied:**
  - Implemented `refloat_if_should_float` which checks `should_float(window)` (`is_dialog || is_fixed_size`), moves the window to `ws.floating_windows`, clears tile size constraints (`state.size = None`), and immediately invokes `self.refresh_geometry(space)`.
  - Updated `insert_window` and `recenter_floating` to invoke `self.refresh_geometry(space)`.
  - Updated `toggle_float` to reset `state.size = None` on transition from tiled to floating.
  - Added `render_requested = true` to `Action::ToggleFloat` in both KMS and Winit input dispatchers.
  - Added unit test `test_floating_windows_do_not_take_tiling_space`.

### 12. Text Corruption & Foot Terminal Output Delivery (RESOLVED)
- **Fix:**
  - Fixed status bar and window title font raster caching to avoid texture noise or corrupted glyphs.
  - Restored proper PTY event polling and stable Wayland frame acknowledgment in `foot.rs`.

## Key files modified
- `src/backends/kms/`: Modularized directory (`damage.rs`, `uevent.rs`, `input.rs`, `render.rs`, `mod.rs`).
- `src/backends/winit.rs`: Dynamic window geometry, titlebar hit testing, `render_requested` on `ToggleFloat`.
- `src/state.rs`: `refloat_if_should_float` on commit, `render_requested = true` on geometry updates.
- `src/workspace.rs`: `refloat_if_should_float`, `insert_window` and `recenter_floating` geometry refreshes, `toggle_float` unconstrain, dwindle layout exclusion test.
- `src/element.rs`: Titlebar rendering, glyph rendering, Catppuccin window controls.
- `src/bin/foot.rs`: PTY polling and frame acknowledgment.

## How to test / run
- **Unit tests:** `cargo test` and `cargo test --features winit`
- **Host run:** `cargo run --release --no-default-features --features winit`
- **VM build:** `cargo build --release --features kms`

---

## DragOS integration handoff (2026-12-13)

Context: the DragOS kernel agent is driving Firefox headless to a
completed load+screenshot inside the DragOS VM; the endgame after
that is a niri session on mywima. This section is the mywima-side
work item, split out so it can be done without touching the kernel
agent's build/QEMU pipeline.

### Known symptom

`mywima --kms` launched directly in the DragOS guest exits with
`Error: Could not write to XDG_RUNTIME_DIR` when `XDG_RUNTIME_DIR`
is unset: mywima (running as uid 0) tries `/run/user/1000`, which
is owned by uid 1000. No kernel change is required for this path —
it is guest launch configuration. The DragOS test harness passes
the case only when the env is set (see verification below).

### Verification (kernel-side, already wired)

DragOS `crates/tools/src/test_runner.rs`, case `kms_fault`:

```
command:  RUST_BACKTRACE=1 MYWIMA_DEBUG=1 /usr/bin/mywima --kms 2>&1; echo MYWIMA_RC=$?; echo DONE
expected: "KMS Session active", "MYWIMA_RC", "DONE"   (timeout 15s)
run:      cargo run -p tools -- test kms_fault --verbose
```

Expected success output includes `Listening on WAYLAND_DISPLAY=wayland-1`
(mywima `src/main.rs:136-138`, printed only after the Wayland socket
bind succeeds) and `KMS Session active (direct, no libseat) on seat: seat0`
(`src/backends/kms/mod.rs:216`, direct fallback; the libseat variant is
:209), followed by `MYWIMA_RC`/`DONE`.

Where `XDG_RUNTIME_DIR` currently comes from in the kms_fault guest
(audit-confirmed; the harness command itself does **not** set it, and
no shell profile is involved):

1. Kernel boot env for PID 1: `XDG_RUNTIME_DIR=/tmp`
   (drag_os `crates/kernel/src/exec.rs:391`; also `LIBSEAT_BACKEND=seatd`,
   `SEAT=seat0` at :393-397).
2. draginit `bootstrap_env()` overwrites it in its own env to
   `/run/user/1000` (drag_os `userspace/draginit/src/main.rs:263`).
3. draginit `main()` then creates `/run/user/0` (0700, root) and
   `/run/user/1000` (0700, chown 1000:1000) before the test-mode check
   (`userspace/draginit/src/main.rs:507-526`, test branch at :546-554).
4. In test mode `exec_shell()` execs the shell (ptyrun/sh, :413-418)
   with an explicit override `XDG_RUNTIME_DIR=/run/user/0` (:426,
   rationale :423-425). The harness sends the kms_fault command to
   that shell after `[SHELL_READY]` (`crates/tools/src/test_runner.rs:1289-1294`).

So on the harness path mywima already inherits a root-owned 0700
runtime dir matching its uid 0 euid. The failing configuration is
the **normal draginit unit** (see audit findings below), not this
env chain. Two harness caveats: the 15s budget includes guest boot
(`test_runner.rs:1277-1285`), and on timeout the harness FAILs even
if `KMS Session active` was seen (`test_runner.rs:1367-1369`; the
QEMU kill at :1328-1329 prints no guest `MYWIMA_RC`/`DONE`). As
written the case therefore only passes if mywima exits on its own
within budget after printing the KMS marker; a compositor that
stays up would need a `timeout`/background+kill wrapper in the
command — a separate decision from the XDG fix.

### Work items (standard-compositor stance: no DragOS-specific code in mywima)

mywima must behave like a standard compositor (sway/wlroots
semantics): `XDG_RUNTIME_DIR` is owned by the session manager, and
an unset/invalid runtime dir is a hard launch error, exactly as
upstream. No DragOS-specific fallbacks, env hacks, or path
special-cases belong in this repo.

1. **DragOS-side fix only** (kernel agent; findings (5) for exact
   files): align the mywima unit's uid with its runtime dir —
   `uid = 1000`/`gid = 1000` (currently uid 0 in a uid-1000-owned
   0700 dir), keeping `XDG_RUNTIME_DIR`/`WAYLAND_DISPLAY`/
   `wait_path` under `/run/user/1000` unchanged; draginit already
   creates `/run/user/0` and `/run/user/1000` (0700) at boot.
   Clients locate the socket via their own `XDG_RUNTIME_DIR` +
   the basename mywima exports (`src/backends/kms/mod.rs:188`),
   so the session must run mywima and its clients as one uid.
2. **mywima-side: no change.** Keep upstream semantics; verify
   only that the error path stays the standard one (loud failure
   naming the runtime dir) and that a correctly-configured
   session starts cleanly.

### Constraints / coordination

- The DragOS repo builds/tests are a single shared pipeline
  (one QEMU at a time). Do not run DragOS builds or `cargo run -p
  tools -- test ...` concurrently with the kernel agent; coordinate
  through the user. mywima-local `cargo build --release --features
  kms` on the host is fine anytime.
- Staged guest binary: `drag_os/initrd/bin/mywima` (prebuilt copy).
  Before replacing it, confirm the staging path in
  `drag_os/scripts/build-fs.sh` and rebuild the guest binary from
  this repo (`--features kms`, release), then re-stage.
- The read-only launch-path audit requested here is reconciled
  in the findings subsection immediately below (2026-12-13).
  Implement item 2 (DragOS unit) first for the draginit session;
  item 1 is the standalone/manual-launch safety net.

### Audit findings (2026-12-13, read-only; paths are drag_os unless noted)

**(1) kms_fault case.** `crates/tools/src/test_runner.rs:30-36`: command
`RUST_BACKTRACE=1 MYWIMA_DEBUG=1 /usr/bin/mywima --kms 2>&1; echo
MYWIMA_RC=$?; echo DONE`, expected `["KMS Session active", "MYWIMA_RC",
"DONE"]`, `timeout_secs: 15`, `gl_only: false`. No env is set by the
command. The harness writes the command to `/test_mode` in disk.img
(:1210-1222), boots headless, and sends it to the guest shell on
`[SHELL_READY]` (:1289-1294); markers are substring matches (:1304-1312).
`--kms` is ignored by mywima (no arg parsing in `src/main.rs:110-166`;
backend is compile-time, `default = ["kms"]` in mywima `Cargo.toml:19`).
Env provenance for this path is the 4-step chain in Verification above
(kernel `/tmp` -> draginit `/run/user/1000` -> mkdirs -> test-shell
`/run/user/0` override). Also note the symptom precision: with the
Rust wayland-server 0.31 backend, *unset* XDG gives "Environment
variable XDG_RUNTIME_DIR is not set or invalid", while "Could not
write to XDG_RUNTIME_DIR" is specifically the lockfile-open failure
in `ListeningSocket::bind`/`bind_auto` (wayland-server
`src/socket.rs`: `bind` reads XDG and joins the name, any
`File::options().create().truncate().read().write().mode(0o660).open(lock)`
error maps to `BindError::PermissionDenied`, Display text at
socket.rs:224). Smithay `ListeningSocketSource::new_auto()` tries
`wayland-1`..`wayland-32` (never wayland-0). There is no uid/mode
assertion in the Rust backend (unlike C libwayland — cf. the comment
at drag_os `initrd/niri_probe.c:161-163`); the practical requirement
is that the euid can create files in the dir. In DragOS the env is
effectively always set (see chain), so the observed error means
create-denied in the configured dir.

**(2) In-guest launch.** PID 1 is Rust draginit (kernel
`crates/kernel/src/main.rs:196-200`, `/bin/init.sh` is only the
fallback if draginit is not staged). Units are *generated at image
build*, not shipped as files in `initrd/`/`userspace/` (no mywima
launcher exists under drag_os `initrd/` — only probes referencing it,
e.g. `mesarepro.c:50-58`, `rainbow.c:226-239`, `kms_player.c:1` — or
under `userspace/` — only comments in `draginit/src/main.rs:5,181,321`).
The mywima unit `20-mywima.toml` is emitted identically in two
places: `scripts/build-fs.sh:883-905` and the Rust staging port
`crates/tools/src/build_fs.rs:719-744`: `path = "/usr/bin/mywima"`,
**no `args`** (bare binary = KMS build, see (1)), `uid = 0, gid = 0`,
`need = ["dbus-daemon", "seatd"]`, `restart = "on_failure"`,
`wait_path = "/run/user/1000/wayland-1"` (8000ms), env
`XDG_RUNTIME_DIR = "/run/user/1000"`,
`WAYLAND_DISPLAY = "/run/user/1000/wayland-1"`, `DBUS_SESSION_BUS_ADDRESS`,
Mesa/GBM vars. Neighbours, all uid 1000: `05-dbus.toml`
(`scripts/build-fs.sh:836-854`), `08-portal.toml` (:856-868),
`25-foot.toml` `need = ["mywima"]` (:907-920), `35-firefox.toml`
`need = ["mywima"]` (:948-971); the optional niri session unit is
uid 1000 with the same XDG (:987-1002) — the working precedent.
`10-seatd.toml` (:870-881) runs seatd as uid 0. In the legacy
`init.sh` boot path seatd is also backgrounded with a 2s settle
before `exec /usr/bin/draginit` (:1123-1139). In test mode units
never run: draginit `exec_shell()`s at `main.rs:552-554`, before
`load_configs()` at :556. Unit env is applied child-only after
setuid/setgid (`main.rs:210-219`); unset vars inherit draginit's
(bootstrap) env, so `HOME=/root` (`main.rs:262`) reaches mywima.

**(3) Runtime-dir creation.** draginit `main()` mkdirs
`/run/user` (0755), `/run/user/0` (0700), `/run/user/1000` (0700 +
chmod 0700 + chown 1000:1000), plus `/run/user/1000/.cache[/fontconfig]`
chowned 1000 (`userspace/draginit/src/main.rs:506-544`) — this is
the Linux `/run/user/<uid>` analogue, created before either mode
branch. `bootstrap_env()` additionally chmods `/tmp` 1777
(`main.rs:283-290`), creates `/tmp/mesa_shader_cache` 1777
(:277-281), `/run/sshd` + `/var/empty` (:318-319), and chmods
`/dev/dri/card*|renderD*` to 0666 (:321-336). Kernel boot env
starts PID 1 at `XDG_RUNTIME_DIR=/tmp` (`crates/kernel/src/exec.rs:391`,
tmpfs-backed, `crates/kernel/src/fs/tmpfs.rs:1`), but draginit
overwrites it (:263); the staged `init.sh` export `/run`
(`scripts/build-fs.sh:1077`) is likewise overwritten when draginit
runs. Per-mode effective XDG: harness test = `/run/user/0` (root,
0700 — matches euid 0); normal unit session = `/run/user/1000`
(uid 1000, 0700) while the unit drops to **uid 0** — this
owner/euid mismatch on the compositor that must create
`wayland-1.lock`+socket there is the incoherence behind the
symptom (DragOS `AGENTS.md:1437-1441` records the same root cause).
Manual root-shell launches in a normal boot hit the same mismatch
via `bootstrap_env` (:263) unless the user exports their own dir.

**(4) Next prerequisites after the env fix, in startup order**
(mywima `src/main.rs`: socket :136-138 -> channel :159 ->
`get_config()` :161 -> `run_kms` :166):
- Config: `get_config()` *panics* unless `$HOME` is set and
  `$HOME/.config/mywima/config.toml` is readable
  (`src/config.rs:103-114`). Guest staging puts it at
  `/root/.config/mywima/config.toml` (`scripts/build-fs.sh:586-590`,
  disk.img :2426-2428) and the unit inherits `HOME=/root`; a uid-1000
  unit therefore depends on `/root` traversal + file read for
  uid 1000 — verify in-guest after the uid change (wallpaper under
  `$HOME/Pictures/Wallpapers` likewise, `scripts/build-fs.sh:565-569`).
- Session/seat: `LibSeatSession::new()` via `/run/seatd.sock`
  (`src/backends/kms/mod.rs:206-210`) using the unit's
  `need = ["seatd"]`; on failure it falls back to `DirectSession`
  (:212-217, `seat() = "seat0"` :77, direct `rustix::open` :71-73) —
  which is exactly the harness's expected "(direct, no libseat)"
  marker, since test mode starts no seatd. There is no `/dev/seat0`
  node to provide: `seat0` is synthesized
  (`crates/kernel/src/fs/udev.rs:47,53`, `fs/sysfs.rs:450,452`) and
  the boot env carries `SEAT`/`XDG_SEAT=seat0` (`exec.rs:396-397`).
  The legacy init.sh 2s seatd settle (`scripts/build-fs.sh:1130-1137`)
  predates this fallback.
- Input: libinput path context over the session interface
  (`src/backends/kms/mod.rs:236-237`), enumerating `/dev/input/eventN`
  (:243-289). Via libseat, seatd (uid 0) passes the fds; direct
  fallback opens them itself — nodes are `0660` root-owned
  (`crates/kernel/src/fs/devinput.rs:197`), so direct-as-1000 would
  be denied but direct-as-root (test mode) is fine.
- GPU/DRM: `primary_gpu`/`all_gpus` for seat0 with `/dev/dri/card0`
  fallback (`src/backends/kms/mod.rs:296-308`), then
  `session.open(path, RDWR)` (:314-317) -> DRM/GBM/EGL (:322-336).
  Via libseat the fd is seatd-granted; direct needs write on the
  node, already provided by draginit's bootstrap chmod 0666
  (`userspace/draginit/src/main.rs:326-336`, incl. renderD*).
- Channel socket `/tmp/mywima-channel.sock` (`src/channel.rs:13,48`)
  is independent of XDG.
- draginit readiness flap (cosmetic): the unit's
  `wait_path = /run/user/1000/wayland-1` can never appear —
  DragOS AF_UNIX pathname binds create no dirent
  (`scripts/build-fs.sh:1132-1135`, `initrd/niri_probe.c:205-207`) —
  so draginit always burns the 8000ms timeout, logs
  "Timed out waiting ... continuing", and still marks mywima
  started (`userspace/draginit/src/main.rs:584-600`). Not fatal,
  but it delays foot/firefox by up to 8s; worth a follow-up
  (connect-probe or drop wait_path), not part of the XDG fix.
- Children: mywima spawns autostart/clients with its effective
  XDG, defaulting to `/run/user/1000` if unset
  (`src/backends/kms/mod.rs:619-623`, `src/backends/kms/input.rs:577-581`),
  so unit clients and mywima-autostarted clients only agree if
  the socket actually landed in `/run/user/1000`.

**(5) Recommended minimal fix, split.**
DragOS-side (primary, kernel agent): in the `20-mywima.toml`
generators change **only** `uid = 0`/`gid = 0` to `uid = 1000`/
`gid = 1000` — `scripts/build-fs.sh:887-888` **and**
`crates/tools/src/build_fs.rs:725-726` (both must change: `tools
build` uses the shell script via `crates/tools/src/builder.rs:124-136`,
while `tools build-fs` uses the Rust port via
`crates/tools/src/main.rs:57-58`). Keep `XDG_RUNTIME_DIR`,
`WAYLAND_DISPLAY`, `wait_path`, `need` unchanged; `/run/user/1000`
is already created 0700/1000 (`main.rs:517-525`), seatd grants
DRM/input fds, and `/dev/dri` is already 0666 for the direct
fallback. This mirrors the niri unit (`scripts/build-fs.sh:992-1002`)
and resolves the "compositor as root" note in drag_os
`docs/security.md:113-115`. The alternative uid-0 +
`XDG_RUNTIME_DIR=/run/user/0` unit fix (dir exists,
`main.rs:512-516`) is *not* minimal: uid-1000 foot/firefox could
no longer traverse the 0700 root dir to reach the socket, forcing
client-env and dir-mode changes; `/tmp` has the same cascade plus
sticky-dir squatting exposure (`docs/security.md:57-67`, SEC-4).
Rebuild the guest image (`cargo run -p tools -- build`) before
re-testing, and confirm uid-1000 can read the `/root` config per (4).
Test-side, only if `kms_fault` itself is red: its env already
arrives as `/run/user/0` via `exec_shell` (`main.rs:426`) — check
the guest log for that value before touching
`crates/tools/src/test_runner.rs:32`; making it explicit there
(`XDG_RUNTIME_DIR=/run/user/0 ...`) is harmless documentation.
The 15s incl. boot + must-exit harness caveat in (1) may
additionally require a timeout wrapper in that command; decide
separately from XDG.
mywima-side: **no change** (standard-compositor stance, 2026-12-13
owner decision): upstream semantics stand — `new_auto()`
(`src/main.rs:136`) errors loudly when `XDG_RUNTIME_DIR` is
unset/invalid, same as sway/wlroots on a bare env; the session
manager (draginit) owns creating the runtime dir with the right
owner/mode and exporting the env. Do not add DragOS-specific
fallbacks to this repo. If the binary must be rebuilt for other
reasons, rebuild `--features kms` release and re-stage per
`scripts/build-fs.sh:606-635` (builds `/home/jyash8/Projects/mywima`
and copies `target/release/mywima` to `$STAGING/usr/bin/mywima`;
the Rust port does not stage the binary — do not rely on
`drag_os/initrd/bin/mywima`).
Verification (DragOS-owned pipeline, coordinate before running):
`cargo run -p tools -- test kms_fault --verbose` expecting
`Listening on WAYLAND_DISPLAY=wayland-1`,
`KMS Session active (direct, no libseat) on seat: seat0` (test
mode) / `(libseat)` (unit mode), then `MYWIMA_RC` + `DONE` if
mywima exits within the 15s budget.
