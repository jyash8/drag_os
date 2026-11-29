# HANDOFF Task Tracking

## Task 3: Epiphany Webpage Rendering & Screenshot Verification (BLOCKED)

**Status:** Epiphany cannot be launched successfully. Verified:
- **mywima Wayland compositor** starts and runs: KMS/DRM at 1280x800, Wayland socket at `/wayland-2`, libinput devices added, main loop rendering frames
- **test.html** present at `/root/test.html` with dynamic content (changing colors, updating time)
- **epiphany binary** staged at `/usr/bin/epiphany` with all libraries (libephymain.so, WebKitWebProcess, etc.)

**Blocker:** Epiphany crashes immediately on every launch attempt with:
```
(epiphany:64): GLib-CRITICAL: g_file_test: assertion 'filename != NULL' failed
```
This occurs **before** epiphany can connect to the Wayland display. It is an epiphany/userspace binary issue (likely a missing desktop file, MIME database, icon theme, or other GLib resource lookup returning NULL), not a DragOS kernel or compositor issue.

**Attempted:**
- `XDG_RUNTIME_DIR=/`, `WAYLAND_DISPLAY=wayland-2`, `HOME=/root`, XDG dirs set
- `--new-window "file:///root/test.html"` and plain URL form
- `G_MESSAGES_DEBUG=all` — no additional useful output
- mywima launched both manually and via draginit auto-start (both work)

**Needed to complete:** Debug epiphany binary startup (missing resource file, `.desktop` file, or GLib resource). Outside scope of kernel development.

## Completed items (removed from this file)
Task 1 (TLB shootdown), Task 2 (terminal redraw), Task 4 (/proc/<pid>/stat), Task 5 (SSH clean exit), Task 6 (sessions output), Task 7 (multitouch slots), Task 8 (physical LED output), Task 9 (SIGTTOU), Task 10 (input threading) — all DONE, documented in docs/HANDOFF.md, docs/PROGRESS.md, and AGENTS.md.
