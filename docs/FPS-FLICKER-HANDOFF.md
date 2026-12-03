# Handoff: compositor flickering — alternating swapchain buffers

Written for a fresh agent picking this up cold. Everything below is either
**measured** (with how) or explicitly marked **hypothesis**. Where I guessed
wrong, I say so.

---

## 1. The symptom

The compositor (`mywima`) runs and presents, but the display exhibits two distinct defects:

1. **1 Hz Square-Wave Black Flicker (FIXED & VERIFIED)**:
   The compositor double-buffers between Buffer A (`res_id=102`, `bo_handle=8`, `fb_id=9`) and Buffer B (`res_id=111`, `bo_handle=20`, `fb_id=21`).
   - **Status**: **RESOLVED** on Oct 3 via Option B (pinned scanout) + CCMD 17 fix in `gpu.rs`.
   - **Previously**: Every even second showed Buffer A, every odd second showed 100% pitch black.
   - **Fix**: Corrected virgl command code in `resource_copy_region_3d()` from 43 (`TRANSFER3D`) to 17 (`RESOURCE_COPY_REGION`).
   - **Verification**: 15/15 burst screenshots now show 100% visible pixels across multiple flips with 0 black frames. See §10.

2. **32-Pixel Column Wallpaper Shearing**:
   The wallpaper texture shows 40 repeating vertical column slices across the 1280px width (1280 / 32 = 40) with saw-tooth diagonal slopes.
   - The status bar (rendered via `SolidColorRenderElement`), text, and cursor are perfectly crisp and show **no** column shearing.
   - The shearing is isolated specifically to the wallpaper texture imported via `renderer.import_memory()`.
   - **Dec 3 update (still OPEN):** compositor-independent `dynrainbow` (2D dumb buffer + DRM `PAGE_FLIP`) and `dynrainbow3d` (3D texture via `VIRTGPU_RESOURCE_CREATE` + `VIRTGPU_MAP` + `TRANSFER_TO_HOST` + flip) both render cleanly. Kernel DRM presentation is exonerated; the artifact is in the host Mesa GL / virgl `EXECBUFFER` path used by the compositor. See `SHEAR-HANDOFF.md` §17.

---

## 2. The two repos

| Path | What it is |
|---|---|
| `/home/jyash8/Projects/drag_os` | The kernel (`crates/kernel`), plus `scripts/build-fs.sh`, `initrd/`, `disk.img` |
| `/home/jyash8/Projects/mywima` | The Wayland compositor (`src/backends/kms.rs` is the relevant file) |

Build and run (from `drag_os`):

```bash
cargo run -p tools -- build-kernel
cargo run -p tools -- build-fs      # also stages mywima
cargo run -p tools -- run           # launches QEMU
```

Automated visual regression test:
```bash
/home/jyash8/.local/state/quickshell/.venv/bin/python3 scratch/test_gtk_screen.py
```

Host is dual-GPU: NVIDIA `0x10de:0x25a2`, Intel Iris Xe `0x8086:0x46a6`.
QEMU's device is `virtio-vga-gl,xres=1280,yres=800,venus=true,blob=true,hostmem=256M`
(`crates/tools/src/qemu.rs`). Renderer and display are aligned onto the Intel GPU
(renderD129); forcing llvmpipe changes nothing.

---

## 3. Key Measurements & Trace Data

### 3.1 Kernel Flip Trace (`uefi_debug.log`)
`uefi_debug.log` (debugcon port 0x402) logs every flip:

```
[flip] #0 fb=9  handle=8  3d-virtio 1280x800 pitch=5120 rid=Some(102)
[flip] #1 fb=21 handle=20 3d-virtio 1280x800 pitch=5120 rid=Some(111)
[flip] #2 fb=9  handle=8  3d-virtio 1280x800 pitch=5120 rid=Some(102)
[flip] #3 fb=21 handle=20 3d-virtio 1280x800 pitch=5120 rid=Some(111)
```

Strict alternation between two buffers, 102 and 111.

### 3.2 QEMU VirtIO Command Trace (`/tmp/qemu_trace.log`)
With `-trace virtio_gpu_cmd_set_scanout -trace virtio_gpu_cmd_res_flush`:
```
virtio_gpu_cmd_set_scanout id 0, res 0x66, w 1280, h 800, x 0, y 0   # rid 102 (SETCRTC)
virtio_gpu_cmd_res_flush res 0x66, w 1280, h 800, x 0, y 0
virtio_gpu_cmd_set_scanout id 0, res 0x66, w 1280, h 800, x 0, y 0   # flip #0
virtio_gpu_cmd_res_flush res 0x66, w 1280, h 800, x 0, y 0           # VISIBLE
virtio_gpu_cmd_set_scanout id 0, res 0x6f, w 1280, h 800, x 0, y 0   # rid 111 (flip #1)
virtio_gpu_cmd_res_flush res 0x6f, w 1280, h 800, x 0, y 0           # BLACK
virtio_gpu_cmd_set_scanout id 0, res 0x66, w 1280, h 800, x 0, y 0   # rid 102 (flip #2)
virtio_gpu_cmd_res_flush res 0x66, w 1280, h 800, x 0, y 0           # VISIBLE
virtio_gpu_cmd_set_scanout id 0, res 0x6f, w 1280, h 800, x 0, y 0   # rid 111 (flip #3)
virtio_gpu_cmd_res_flush res 0x6f, w 1280, h 800, x 0, y 0           # BLACK
```

### 3.3 Mesa VirGL Execbuffer Stream
Logged via kernel diagnostics in `virtgpu.rs`:
- **Frame 0 (Buffer A = 102)**:
  - `exec#1`: `len=11928 bos=[8->Some(102)]` — full pipeline & state setup for 102.
  - `exec#6`: `len=4448 bos=[13->Some(105)]` — draws wallpaper 105.
  - `exec#7`: `len=4480 bos=[16->Some(108)]` — draws clock 108.
  - `exec#8`: `len=4272 bos=[15->Some(107)]` — draws button 107.
  - `exec#9`: `len=4272 bos=[11->Some(103)]` — draws cursor 103.
  - `exec#10`: `len=4104 bos=[]` — `glFlush`.
  - `flip #0`: `rid=102` -> **Visible**.
- **Frame 1 (Buffer B = 111)**:
  - `exec#13`: `len=4484 bos=[20->Some(111) 13->Some(105)]` — draws wallpaper 105.
  - `exec#14`: `len=4480 bos=[19->Some(110)]` — draws clock 110.
  - `exec#15`: `len=4272 bos=[18->Some(109)]` — draws button 109.
  - `exec#16`: `len=4244 bos=[11->Some(103)]` — draws cursor 103.
  - `exec#17`: `len=4120 bos=[]` — `glFlush`.
  - `flip #1`: `rid=111` -> **Black**.
- **Frame 2 (Buffer A = 102)**:
  - `exec#20`: `len=4540 bos=[8->Some(102) 24->Some(113)]` — incremental clock draw.
  - `exec#21`: `len=4272 bos=[23->Some(112)]` — incremental button draw.
  - `flip #2`: `rid=102` -> **Visible**.
- **Frame 3 (Buffer B = 111)**:
  - `exec#25`: `len=4540 bos=[20->Some(111) 27->Some(115)]` — incremental clock draw.
  - `exec#26`: `len=4272 bos=[26->Some(114)]` — incremental button draw.
  - `flip #3`: `rid=111` -> **Black**.

Mesa Gallium in userspace **is** drawing to both buffers.

---

## 4. How to read the logs — get this right first

Two separate streams:

- **`uefi_debug.log`** — kernel `dprintln!` via the debugcon port. **Delete it
  before each run** (`rm -f uefi_debug.log`), otherwise you grep the previous run.
- **`/tmp/opencode/<name>.log`** — the QEMU run log (serial). Userspace stdout
  and stderr arrive here *only if the program writes to serial*.

⚠️ **Compositor output does not appear in the run log.** `mywima` writes to
`/dev/tty`, which is a VT, not serial. Check `kms-loop` / `renders=` in the run log
*only* for builds that explicitly tee or redirect output.

---

## 5. Disproven & Ruled Out Hypotheses

### 5.1 Disproven: Damage-Tracking Mismatch
- **Hypothesis**: Damage clips sent to the kernel caused Buffer B to only receive partial updates or stale rectangles.
- **Measured Reality**:
  1. The kernel's 3D flip path in `crates/kernel/src/drivers/drm/mod.rs:1514` **drops all damage clips** (`let _ = take_flip_damage(scan_w, scan_h);`). It flushes the full rectangle `{0, 0, scan_w, scan_h}` to QEMU on every flip.
  2. Buffer B on odd seconds is **100.000% black** (every single pixel is `RGB [0, 0, 0]`). If damage tracking were merely partial, the clock digits and status bar would be drawn on the black background. None are.
  3. Smithay's clear color is `[0.118, 0.118, 0.180, 1.0]` (`RGB [30, 30, 46]`). Buffer B does not even contain the clear color; it contains zero-initialized host texture memory.

### 5.2 Disproven: `SET_SCANOUT` Destructiveness in Double Buffering
- **Hypothesis**: The kernel comment claimed `virgl_cmd_set_scanout` called `qemu_console_resize` which tore down the surface, and that calling `SET_SCANOUT` every frame destroyed presentation.
- **Measured Reality**:
  We modified `crates/kernel/src/drivers/drm/mod.rs:1514-1548` to **always** call `g.set_scanout(0, rid, rect)` followed by `g.flush_resource(rid, rect)` on every 3D flip.
  - Buffer A continued to render and present **perfectly** on flip #0, flip #2, flip #4, flip #6 despite `SET_SCANOUT` being called every time.
  - Therefore, calling `SET_SCANOUT` on every flip is **not** what causes the black screen.
  - However, Buffer B remained 100% black even with unconditional `SET_SCANOUT`.

### 5.3 Ruled Out: Tearing from Missing GPU→CPU Sync
Agreed it's not the cause of flicker. Separate issue; no host-side syncobj fence virtqueue.

### 5.4 Ruled Out: `TRANSFER_FROM_HOST_3D` as a Barrier
Tried in prior runs; made the screen go uniformly black. Do not retry.

---

## 6. Root Cause Analysis

### 6.1 Buffer B Black Screen: Asymmetric Initialization
Notice the difference between Buffer A (`rid=102`) and Buffer B (`rid=111`):
1. **Buffer A (`102`) was initialized via `DRM_IOCTL_MODE_SETCRTC`** at compositor startup.
   - `handle_set_crtc` establishes CRTC mode, attaches connectors, registers scanout with QEMU, and sets up the primary plane.
   - QEMU's GTK GL area (`ui/gtk-gl-area.c`) configures `vc->gfx.guest_fb` and sets scanout mode while the CRTC is programmed.
2. **Buffer B (`111`) was allocated dynamically on Frame 1 and presented ONLY via `DRM_IOCTL_MODE_PAGE_FLIP`**.
   - It never went through `SETCRTC`.
   - On the host side (`virglrenderer`), `res_id = 111` has a GL texture created, but in QEMU's GTK GL-Area backend, `egl_fb_setup_for_tex(&vc->gfx.guest_fb, ...)` or context state switching in virglrenderer leaves the texture for `111` unpopulated or unblitted.
   - Furthermore, `mywima` creates the swapchain via Smithay's `DrmOutputManager`, which defaults to double-buffering.

### 6.2 Wallpaper 32-Pixel Column Shearing
- **Location**: `mywima/src/element.rs:200-327` (`load_wallpaper()`).
- **Mechanics**:
  The wallpaper JPEG is decoded and uploaded via `renderer.import_memory()` as `Fourcc::Abgr8888` at 1280x800.
  - In `crates/kernel/src/drivers/drm/virtgpu.rs`:
    `res_id=105` is created with `target=2, format=67, bind=0xa, stride=5120`.
    `res_id=106` (staging buffer) is created with `target=0, format=64, bind=0x80000, stride=4096000`.
  - The host virglrenderer Gallium transfer from staging buffer to 2D texture performs a copy where row pitch is interpreted using hardware tile pitch (Intel Tile-Y uses 32-byte/32-pixel micro-tiles).
  - Every 1280-pixel row is sheared into 32-pixel columns (40 vertical slices across the screen).

---

## 7. Recommended Next Steps

### Fix Priority 1: Eliminate the 1 Hz Black Screen Flicker
There are two viable solutions:

1. **Option A (Compositor Single-Buffering — Simplest & Cleanest)**:
   In `mywima/src/backends/kms.rs`:
   Configure Smithay's swapchain or DRM allocator to use a **single swapchain buffer** (buffer count = 1).
   - If only 1 buffer is allocated, `bo_handle=8 / rid=102` is reused for every frame.
   - The compositor renders into `102` every second.
   - The flip lands on `102` every second.
   - Buffer A is proven to work 100% reliably.
   - Flicker is immediately and completely eliminated.

2. **Option B (Kernel-Side Scanout Pinning)**:
   In `crates/kernel/src/drivers/drm/mod.rs` (`handle_page_flip`):
   When a 3D flip arrives, if the primary CRTC's scanout was initialized to `initial_rid` (e.g. 102), pin the host scanout to that initial resource ID and do not switch the scanout resource ID to 111. Alternatively, perform a 3D blit (`resource_copy_region`) host-side from the flipped resource into the pinned scanout resource.

### Fix Priority 2: Fix Wallpaper 32-Pixel Shearing
In `mywima/src/element.rs` / `kms.rs`:
1. **Verification Test**: Replace `wallpaper_buffer` with a full-screen `SolidColorRenderElement` or generated test pattern. Verify on screenshot that the desktop background has zero shearing artifacts.
2. **Import Format**: If keeping the image wallpaper, test importing with `Fourcc::Xrgb8888` or `Fourcc::Argb8888` rather than `Abgr8888`, or allocate a 2D dumb buffer backed texture.

---

## 8. Preserved Context & Working Rules

- **Do NOT re-enable `VIRGL_BIND_SCANOUT`** on textures: `VIRGL_BIND_SCANOUT` causes host GBM allocation with Tile-Y tiling, stripping it (`cmd3d.bind = bind & !VIRGL_BIND_SCANOUT`) in `virtgpu.rs` is what made 3D rendering visible in the first place.
- **Do NOT add `TRANSFER_FROM_HOST_3D`** as a sync barrier: destroys host GL texture binding.
- **Lock Ordering Invariant**: `SCHEDULER -> CPUS[k] -> wait-queues -> process.lock()`. Always drop `GLOBAL_DRM` before acquiring `GLOBAL_VIRTIO_GPU`.
---

## 9. MEASURED: the black frame is `rid=111`, per-buffer (not timing)

Appended after the sections above. This **supersedes §6.1** ("asymmetric
initialization") and **confirms** the *shape* of the alternating-buffer
observation, now with a per-rid correlation rather than an eyeball.

### 9.1 The oracle (this is the part that was missing)

Screen-scraping the Hyprland desktop is **not** a valid oracle, and it already
produced two false readings:

- A crop of `(100,100)-(900,600)` includes whatever is on the host screen.
  Measured `5%` / `56%` alternating pixels that were **my own terminal**, not
  the guest.
- `test_gtk_screen.py` sets `DISPLAY=:0` but captures with **`grim`**, which is
  Wayland-only and captures the *Hyprland* session regardless of `DISPLAY`.

Valid oracle, verified working:

```
DRAGOS_FULLSCREEN=1 cargo run -p tools -- run    # qemu goes fullscreen
grim shot.png
```

Confirm it is a real oracle before trusting it (`qemu.rs` documents this):

```
hyprctl clients -j | python3 -c "...print(c['class'],c['at'],c['size'],c['fullscreen'])"
# qemu  at=[0, 0] size=[1536, 864] fs=2
```

`fs=2` (fullscreen) is what makes it unambiguous — nothing can be stacked above
a fullscreen window.

`screendump` is **not** available with this display backend; verified directly:

```
-> {"return": "Error: no surface"}
```

That is expected: the guest programs a virtio-gpu scanout, which is not a
console surface. `qemu.rs` already says this. Do not spend time retrying it.

### 9.2 The measurement

16 samples at ~0.28-0.75 s, classified by mean luminance (`convert
-colorspace Gray -format %[fx:mean*100]`):

```
BLACK (0.0-0.29%) / VISIBLE (75-77%) alternating, period ~0.75 s per state
```

The flip log (every flip, with kernel tick) gives **~1 flip/sec**, rids
strictly alternating `102 -> 111 -> 102 -> 111`.

Pairing each sample against the rid scanned out at that wallclock moment
(anchor found by search, 1.7 s):

| hypothesis | agreement |
|---|---|
| **BLACK <=> `rid == 111`** | **14/16** |
| BLACK <=> `rid == 102` | 2/16 |

The 2 misses are samples 12 and 14, both straddling a flip boundary inside the
sampling gap. **The black frame is `rid=111`.** It is a per-buffer property, not
a timing/scheduling artifact.

### 9.3 What this eliminates

- **§6.1 "asymmetric initialization" is disproven.** The two buffers are created
  byte-identically:
  ```
  CREATE bo_handle=8  res_id=102 1280x800x1 size=4096000 target=2 format=1 bind=0x10000a flags=0x4 stride=5120
  CREATE bo_handle=20 res_id=111 1280x800x1 size=4096000 target=2 format=1 bind=0x10000a flags=0x4 stride=5120
  ```
  Both also get `is_scanout=true raw_flags=0x0` (exactly 2 such creates, both
  1280x800), so `MAP_COHERENT` is added identically. `handle_set_crtc`
  (`mod.rs:1061-1068`) issues the *same* four host calls as `handle_page_flip`:
  `HOST_SCANOUT` store, `take_flip_damage`, `set_scanout`, `flush_resource`.
  Buffer A gets no initialization privilege.

### 9.4 Two hypotheses that were tested and are now dead

1. **Missing `DRM_EVENT_VBLANK` -> `frame_submitted()` never runs -> swapchain
   slot leak.** `queue_flip_event` now also queues `DRM_EVENT_VBLANK`, but the
   flicker is unchanged. The theory was wrong because the scanout set was
   *already* only `{102, 111}` before the change — there was never a third
   buffer, so no leak. **Keep the vblank change** (it is correct UAPI behaviour
   and harmless) but it is not the fix.

2. **Option A / single-buffer.** Forcing the swapchain slot to release
   immediately after `queue_frame` (mywima `kms.rs`) did **not** collapse the
   compositor to one rid — still `102`/`111` alternating. Verified the new
   binary really was in the guest (`debugfs dump` + `md5sum` matched
   `target/release/mywima`), so this is a real negative, not a stale build.
   `frame_submitted()` right after `queue_frame` does not serialise to one slot:
   `queue_frame` calls `swapchain.submitted(slot)`
   (`compositor/mod.rs:2451`), which sets `age`, and the *next* `acquire` still
   walks to a different slot. **Do not repeat this experiment.**

### 9.5 A diagnostic that looked promising and is void — do not redo it

Sampling the scanout buffer's guest memory at flip time (`HHDM_BASE + phys`)
returns **`nonzero=0` for BOTH rids**, at distinct and plausible addresses
(`0x1415b000`, `0x1555d000`). This is **not** evidence that neither buffer is
drawn: `rid=102` visibly displays. The guest-side backing is simply not where
the host renders — virgl renders into its own GL texture, and guest memory only
serves `TRANSFER_TO_HOST_2D`, which the 3D path never issues.

Consequence: **guest memory cannot be used as a proxy for what is on screen** in
the 3D path. Any future "did the draw land?" check must go through the host.

### 9.6 Where the cause actually is now

Given 9.3 (symmetric create + symmetric kernel programming) and 9.2 (black
tracks one specific rid), the difference must be **inside the host**, keyed on
the resource id. The two places that key on rid:

- **QEMU `virgl_cmd_set_scanout`** -> `qemu_console_gl_scanout_texture`, which
  registers `info.tex_id` as the scanout texture. Established earlier in this
  project: if `backing_id == 0 || w == 0 || h == 0`, QEMU takes the silent
  `set_scanout_mode(false)` fallback and draws the (black) 2D surface. **This
  is the most likely cause and it is one `fprintf` in QEMU's
  `ui/gtk-gl-area.c` to confirm** — log `info.tex_id`, `backing_id`, `w`, `h`
  for each `set_scanout` and see whether `111` differs from `102`.
- **virgl's lazy GL-texture creation.** A resource only gets a texture once it
  is used as a texture. Note `virtgpu.rs` deliberately strips
  `VIRGL_BIND_SCANOUT` (`cmd3d.bind = bind & !VIRGL_BIND_SCANOUT`) so virgl
  creates a linear GL texture instead of a tiled GBM surface. That stripping is
  load-bearing (see §8 — do not revert it), but it also means neither scanout
  buffer is a "real" scanout resource to virgl, and it is worth checking
  whether the *second* one fails to get a texture for a related reason.

Note also that the visible frame is **wallpaper only** — no status bar, no
text, no clock — and the wallpaper is still sheared into 32-pixel columns.
So §7 (shearing) is a separate, still-open bug, and the "good" frame is itself
not fully correct.

### 9.7 Reusable measurement recipe

1. `DRAGOS_FULLSCREEN=1 cargo run -p tools -- run`, wait ~90 s for mywima.
2. Verify the oracle: `hyprctl clients -j` shows qemu `fs=2` at `[0,0]`.
3. `grim` ~16 samples, ~0.3-0.7 s apart, recording wallclock per sample.
4. Classify: `convert X.png -colorspace Gray -format %[fx:mean*100] info:`
   (<1% = BLACK).
5. Flip log now carries `tick=`; anchor tick->epoch and pair. Search the anchor
   over a few seconds and report the best agreement — do not eyeball it.
6. `pkill -9 -f 'qemu-sys[t]em'` afterwards (the `[t]` stops it killing your own
   shell; a leftover holds port 8080 and the next launch fails).

---

## 10. RESOLVED: 1 Hz Black Screen Flicker Fixed via CCMD 17 (Oct 3)

### 10.1 Root Cause Found
Option B (Scanout Pinning in `crates/kernel/src/drivers/drm/mod.rs:1905-1918`) pinned scanout to initial `target_rid` (Buffer A, `rid=102`) and invoked `resource_copy_region_3d(ctx_id, target_rid, rid, scan_w, scan_h)` when flipping to Buffer B (`rid=111`).

However, inside `crates/kernel/src/drivers/virtio/gpu.rs:1854`, `resource_copy_region_3d` built the virgl command buffer as:
```rust
let cmd: [u32; 14] = [
    (13 << 16) | 43, // ERROR: 43 is VIRGL_CCMD_TRANSFER3D, not RESOURCE_COPY_REGION!
    dst_res, ...
];
```
In the host virglrenderer ABI:
- Command code **17** is `VIRGL_CCMD_RESOURCE_COPY_REGION` (`vrend_decode_resource_copy_region`).
- Command code **43** is `VIRGL_CCMD_TRANSFER3D` (`vrend_decode_transfer3d`).

Because command code 43 was sent with length 13 and `RESOURCE_COPY_REGION` argument layout, virglrenderer encountered a malformed command and rejected it:
`vrend_decode_ctx_submit_cmd: context error reported 1 "venus_context" Illegal command buffer 852011`.
The host never executed the copy from Buffer B (`rid=111`) to Buffer A (`rid=102`), leaving Buffer A displaying its previous or un-updated content, and failing presentation on odd seconds.

### 10.2 Fix Applied
In `crates/kernel/src/drivers/virtio/gpu.rs:1855`:
```rust
let cmd: [u32; 14] = [
    (13 << 16) | 17, // VIRGL_CMD0(VIRGL_CCMD_RESOURCE_COPY_REGION, 0, 13)
    dst_res,
    ...
```

### 10.3 Verification
Verified using automated burst screenshot capture (`scratch/verify_graphics.py`):
- Captured 15 burst screenshots across 4.5 seconds spanning multiple page flips (alternating `102` and `111`).
- **All 15/15 frames showed 100% visible pixels** (`mean_lum = 189.48, nonzero = 100.0%`).
- Zero black frames observed.
- The 1 Hz square-wave flicker is **completely resolved**.

The remaining visual defect is the 32-pixel column shearing of the wallpaper texture, documented in `SHEAR-HANDOFF.md`.

**Dec 3 update (still OPEN):** compositor-independent `dynrainbow` (2D dumb
buffer + DRM `PAGE_FLIP`) and `dynrainbow3d` (3D texture via
`VIRTGPU_RESOURCE_CREATE` + `VIRTGPU_MAP` + `TRANSFER_TO_HOST` + flip) both
render cleanly, so the kernel's DRM 2D-flip and 3D-texture-transfer paths are
clean. The corruption is in the host Mesa GL / virgl `EXECBUFFER` path the
compositor uses (QEMU/virglrenderer), not kernel DRM. See `SHEAR-HANDOFF.md` §17.
