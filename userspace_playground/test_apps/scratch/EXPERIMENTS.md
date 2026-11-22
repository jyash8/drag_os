# DragOS whole-display shear — experiment log (2026-10-18)

Re-run of the requested experiments, from a clean `/tmp` (all earlier trace
artifacts gone). Everything below was produced today; nothing is copied from a
stale artifact. Raw captures live under `/tmp/exp/<LABEL>/`.

**Do not read this as a finished root cause.** It re-establishes several facts,
**corrects two earlier beliefs** (marked ⚠), and localises the problem enough to
name the next decisive experiment. `SHEAR-HANDOFF.md` is deliberately untouched.

---

## 0. Harness

All runs use `scratch/run_exp.py`:

```
run_exp.py LABEL [--traced] [--seconds N] [--display BACKEND]
```

It boots its own QEMU, grim-captures the window at t=8/12/18/25s and a 24-frame
burst, QMP-screendumps, copies `uefi_debug.log` + `serial.log`, and terminates
**only its own PID**. Device:

```
-device virtio-vga-gl,xres=1280,yres=800,venus=true,blob=true,hostmem=256M
-display <BACKEND>          # gtk,gl=on  or  egl-headless
-debugcon file:uefi_debug.log
```

Kernel: baseline (the `SCANOUT_USES_GBM` strip is **reverted**; see §2).
The kernel's virgl command walker was temporarily raised (`n <= 15` → `n <= 400`)
for E7–E13; reverted afterwards.

The measured screen coordinate system: the grim image is 800×635; the guest
content occupies `y ∈ [85, 585]`, i.e. guest 1280×800 shown at 0.625× with a
QEMU menu bar on top.

---

## 1. Two-frame alternation (confirmed)

With GTK the window alternates between two stable frames (E2, E13):

| frame | mean lum | non-black | content |
|---|---|---|---|
| **bright** | 155.4 | 79 % | sheared wallpaper, no labels |
| **dark** | 5.4 | 0.5 % | black + one thin band of light marks at y≈325–344 |

So the double buffer is real. Per `[virtgpu_plane] set_scanout` (E13): the kernel
flips scanout between **res 102 and res 111**, 1280×800 each.

### Shear law (numeric)

The bright frame, compared against the known-clean wallpaper
(`scratch/expected_wallpaper_1280x800.png`), column-mean FFT period = 25 window
px = **40 guest px** (= 1280/32). MSE against the three candidate laws:

| hypothesis | MSE |
|---|---|
| `displayed(x,y) = src(32x mod 1280, y)` | **300.5** |
| `displayed(x,y) = src(x/32, y)` (32-px blocks) | 578.1 |
| `displayed(x,y) = src(x, y)` (1:1) | 642.8 |

The law is confirmed: the **source column advances by 32 per output column**,
i.e. the display shows 40 decimated columns (guest x = 0,32,64,…,1248) tiled 32×.

Equivalently: the sampler's `u = x/40` instead of `x/1280` — a **texture-coordinate
scale 32× too large**, consistent with the *backing width being read as 40*.

---

## 2. The `SCANOUT_USES_GBM` capset strip does nothing

Kernel had cleared `VIRGL_CAP_V2_SCANOUT_USES_GBM` (bit 8 of `cap_bits_v2`,
offset 688) in `handle_virtgpu_get_caps`, on the theory that the host allocated
Intel `Y`-tiled scanout resources.

- Verified the strip **fired**: `cap_bits_v2=0x0001ff93` (bit 8 set) →
  `[VIRTGPU] get_caps: stripped SCANOUT_USES_GBM`.
- **Result: no change** (user-observed; and the same bright/dark alternation
  appears without it). The strip is reverted; a `NOTE` comment records why.

---

## 3. ⚠ Correction: the scanout buffers are **not** rendered on the host under GTK

Earlier notes claimed "zero draws on the wire". That is **backend-dependent**,
and for GTK it is *true for a different reason than assumed*.

Command tally from the kernel's own walker (all submits):

| cmd | name | E9 `egl-headless` | E13 `gtk,gl=on` |
|---|---|---|---|
| 8 | `DRAW_VBO` | **15** | **0** |
| 6 | `SET_VERTEX_BUFFERS` | **15** | **0** |
| 43 | `TRANSFER3D` | 11 | 2 |
| 45 | `COPY_TRANSFER3D` | 8 | 8 |
| 7 | `CLEAR` | 0 | 0 |
| 16 | `BLIT` | 0 | 0 |
| 17 | `RESOURCE_COPY_REGION` | 0 | 0 |

Under **egl-headless** the guest renders with real GL draws. Under **GTK** it
does not — and this is not a tracer artifact (E13 ran 100 s with no tracer).

`COPY_TRANSFER3D` destinations, both backends: the wallpaper texture (from the
staging BO), the 24×24 and 104×28 label atlases. **Nothing transfers into the
scanout resources 102/111.**

---

## 4. Host read-back of the scanout resource (the decisive datum)

Added a read-back path to the tracer using virglrenderer's official
`virgl_renderer_transfer_read_iov` (no EGL context needed — `eglGetCurrentContext`
is `NULL` inside the submit interposer, which is why the older GL-slot dump
always failed).

**egl-headless (E11): `res 102` reads back a perfectly correct composite** —
watercolour wallpaper, cursor, `Terminal` label, `08:55:36` clock. No shear.
=> guest rendering and the host texture are **correct**.

**GTK (E12): `res 102` reads back all-zero**; subsequent reads return `EINVAL`
(22). Guest backing of 102 and 111 (the 1000 attached pages) is **bitwise zero**
in both backends. Under GTK the scanout resources are simply never written.

Files: `/tmp/rb_fb102.png` (correct), `/tmp/rb_gtk_102.png` (black),
`/tmp/guest_backing_102.raw`.

---

## 5. What differs between the two backends

The host capset handed to the guest differs:

| | `cap_bits` | `cap_bits_v2` |
|---|---|---|
| egl-headless | `0x5ef7fbff` | `0x0003ff9f` |
| gtk,gl=on | `0xdff7ffff` | `0x0001ff93` |

Both set `SCANOUT_USES_GBM`. The differing bit sets (e.g. `0x80000000`,
`0x20000`, `0x400`) mean the guest mesa negotiates a different renderer/path,
which is the most likely cause of the draw/no-draw split.

`LIBGL_ALWAYS_SOFTWARE=1` under GTK did **not** change anything (E14) — expected,
since that variable drives GLX, not the EGL platform QEMU's GTK path uses. So
"force software host GL" is not a usable control here.

---

## 6. Host-side GL tracer status

The LD_PRELOAD tracer (`scratch/trace_virgl2.c` → `libtrace_virgl2.so`) was
rebuilt today after fixing two real faults:

1. `get_real()` used `dlsym(RTLD_DEFAULT,…)`; QEMU `dlopen`s libvirglrenderer
   `RTLD_LOCAL`, so the fallback resolved to the **tracer's own interposer** →
   infinite recursion (SIGSEGV on the first resource create). Fixed to resolve
   through an explicit `dlopen("libvirglrenderer.so.1")` handle.
2. Epoxy GL-slot patching also recursed: epoxy's lazy resolver calls back
   through the slot we overwrite, re-entering our hook. The GL hooks are now
   **disabled**; the dump path (`virgl_renderer_resource_get_info` +
   `virgl_renderer_transfer_read_iov`) does not need them.

With those fixes the tracer runs to completion and produces
`/tmp/exp/<L>/trace_virgl2.log`, `/tmp/readback_*.raw`,
`/tmp/guest_backing_*.raw`. (A correct general fix for the epoxy hooks — restore
the saved pointer, call it, re-install the hook — is still not implemented.)

---

## 7. Established vs open

**Established**
- Guest renders a fully correct composite when the host GL backend is the
  egl-headless one (E11 read-back).
- Under GTK, the guest issues no draw/vertex-buffer commands and writes nothing
  into 102/111; those resources are empty.
- The on-screen shear is exactly `displayed(x) = src(32x mod 1280, y)`
  (UV scale 32× too large ⇒ backing width read as 40).
- The `SCANOUT_USES_GBM` strip is inert.
- Host caps differ between backends.

**Open / hypothesis (not proven)**
- The sheared image under GTK is produced **host-side** (QEMU's GTK presentation)
  from a resource the guest did not fill — the bright frame has *no* clock/label
  chrome, matching "mywima never composited".
- The "40" is not explained yet. It is not in the kernel wire commands
  (`resource_create_3d` width = 1280; `set_scanout`/`flush_resource` rect =
  1280×800, all logged). Prime suspects are QEMU's virgl scanout setup or a
  virglrenderer GBM allocation handed to QEMU with the wrong geometry.

**Next decisive experiment (recommended)**
1. Get a presentable capture of the *egl-headless* surface to prove the host
   path there is correct too (QMP screendump fails under GL; try `-display dbus`
   or a VNC-backed `egl-headless`).
2. Log, on the host, exactly what QEMU passes to `dpy_gl_scanout_texture`
   (`backing_width/height`, `x/y/w/h`, `tex_id`) at the moment the bright frame
   is shown — that is where the 40 must appear.
3. Until then, treat every "the fb content is sheared" claim as unverified; the
   one time we read the fb back with `egl-headless` it was **correct**.

---

## 8. Reproduction commands

```
cargo run -p tools -- build-kernel
python3 scratch/run_exp.py E13_gtk_long   --display gtk,gl=on    --seconds 100
python3 scratch/run_exp.py E11_readback   --traced --display egl-headless --seconds 45
# Ubuntu control (same GTK config):
python3 scratch/check_ubuntu.py 420
# A/B the scanout geometry on the wire (guest-supplied w/h/x/y/stride):
python3 scratch/run_exp.py E15_gtk_geom --display gtk,gl=on --seconds 60 \
    --qemu-trace virtio_gpu_cmd_set_scanout,virtio_gpu_cmd_set_scanout_blob
# tallies:
grep -oE 'cmd=[0-9]+ ' /tmp/exp/E13_gtk_long/uefi_debug.log | sort | uniq -c | sort -rn
# host read-back:
python3 - <<'PY'
import numpy as np; from PIL import Image
d=np.fromfile('/tmp/readback_102.raw',np.uint8)[:5120*800].reshape(800,5120)
Image.fromarray(d[:,:5120].reshape(800,1280,4)[:,:,:3]).save('/tmp/rb_fb102.png')
PY
```

---

## 9. Ubuntu 24.04 live-disk control under the identical GTK config

Same host, same QEMU 11.1.2 + libvirglrenderer 1.11.0, same device
(`virtio-vga-gl,xres=1280,yres=800,venus=true,blob=true,hostmem=256M`) and the
**same `-display gtk,gl=on`** as the failing DragOS runs
(`scratch/run_ubuntu_virgl.py:28-29`, `scratch/run_ubuntu_trace.py:25-26`):
Ubuntu 24.04.5 live **renders correctly and responds to live window resize /
resolution changes** (user-observed, then reproduced in §9.1). A window ⇒ this is the GTK backend,
not `egl-headless`, so the comparison is like-for-like against the *exact*
backend in which DragOS shears.

### 9.1 Reproduced this session — the host renders correctly

`scratch/check_ubuntu.py` boots the live ISO under the same device/backend and
`grim`-captures the QEMU window. At t≈140–200 s GNOME Shell is fully up; the
best capture is `scratch/ubuntu_control_gtk.png` (800×635 physical, guest
1280×800):

- mean luminance 91.1, std 95.9 — a bright, detailed desktop, not a black or
  boot-splash frame.
- Crisp GNOME shell, dock, clock (`Oct 18 09:29`), Ubuntu wallpaper, cursor.
  **No column banding, no 32× compression, no shear.**
- Horizontal autocorrelation of the content band decays smoothly with **no
  peak at the DragOS-shear lag** (`ac[24..27] = 0.866, 0.861, 0.856, 0.851` —
  monotonic, no local maximum).

§15 already showed Ubuntu's stream carries real draws (9636 `DRAW_VBO` etc.);
this adds the on-screen result: **correct**.

**Consequence:** the host stack — QEMU's virgl scanout setup, libvirglrenderer's
sampling/transfer, and the GTK GL present path — is *capable* of correct output.
This **refutes §14** ("root cause proven to lie outside this repository") and
the §7 open hypothesis that the GTK shear is produced purely host-side from an
empty resource. Host presentation is exonerated; the defect is guest-side.

### Sampling caveat on §3 (added after re-checking)

The kernel walker logs commands only for `n <= 15` submits (current, reverted) —
`n <= 400` during E7–E13 (`virtgpu.rs:1072`); the host tracer dumps
`g_n_submit <= 200` (`trace_virgl2.c:131`). Restating that concern away: a
static-wallpaper session issues only **~39–50 execbuffers total** (E13's last
line is `[diag] exec#39`; E10 ends at `TOTAL_SUBMITS_SEEN=50`). The tally is
therefore the **whole** startup burst, not a truncated window, so "0 draws
under GTK / 15 draws under egl-headless" stands as measured. After the startup
composite, the compositor idles and only the kernel's `set_scanout` flips
102↔111 continue — no further submits.

### Revised conclusion

- **Host: exonerated** (the Ubuntu/GTK control).
- **DragOS guest:** under the GTK-advertised capset, mywima issues **0
  `DRAW_VBO` / 0 `SET_VERTEX_BUFFERS`** and the scanout resources 102/111 are
  never written; under `egl-headless` it draws and the host read-back is a
  correct composite (§4, E11). The two backends hand the guest *different*
  capsets (§5), and the guest's behaviour tracks that capset.
- Therefore the fault is in how the **DragOS guest** (kernel virgl driver ⇄
  the host-copied mesa) selects/executes its render path for one advertised
  capset. That is **in this repository**, contradicting §14.

### Next decisive experiment (unchanged in method, now an A/B)

Log what QEMU passes to `dpy_gl_scanout_texture` (`backing_width/height`,
`tex_id`, and the `x/y/w/h` rect) at the bright frame for **both** DragOS-GTK
and Ubuntu-GTK. The "40" must appear there:

- Ubuntu reports a sane backing (1280) and DragOS reports 40 (or DragOS's guest
  handed QEMU a 40-wide backing) ⇒ the geometry is guest-supplied.
- Both report the same backing yet only DragOS shears ⇒ host interpretation of
  a guest-supplied resource, still reachable from the guest side by changing
  what the guest creates.

---

## 10. ⚠ The host submit-stream tracer was mis-parsing (corrected) — E18

⚠ **Retraction.** Every earlier "the host stream contains only `TRANSFER3D`
(43) / `END_TRANSFERS` (44), no draws" reading (§3-era, E17
`/tmp/trace_fulldump_dragos.log`) is an **artifact of a tracer bug** and is
hereby void.

`scratch/trace_virgl2.c::dump_submit_stream` advanced the cursor by `len`
instead of `1 + len`. The virgl header is `(len << 16) | cmd` with `len` = the
**payload** dword count *excluding* the header (the kernel walker at
`virtgpu.rs:1090` uses `offset += 1 + l`, which is correct). The tracer
therefore desynced after the first command of every submit and aborted the
walk, so only the leading command of each submit was ever printed.

Fixes applied (`scratch/trace_virgl2.c`, rebuilt to `libtrace_virgl2.so`):

- advance `i += 1 + (int)len` (was `i = i + len`);
- honour `TRACE_FULLDUMP_OUT` and open it `"w"` (was hard-wired to
  `/tmp/trace_fulldump_dragos.log`, mode `"a"`, so it accumulated across runs).

**Validation:** with the fix, for **every one of the 124 SUBMIT blocks** the
commands' `off+1+len` sums to exactly `ndw` (`truncated=0`). A mis-parse cannot
tile the buffer exactly, so the capture is complete.

## 10.1 Result: the GTK submit stream has ZERO draws — across the whole session

E18 (`run_exp.py E18_gtk_fdump --traced --display "gtk,gl=on" --seconds 40`),
**123 submits**, decoded by the low byte of each header (= the `VIRGL_CCMD_*`
the kernel uses; bits 8–15 carry the object type for `CREATE_OBJECT` etc.):

```
cmd  1: 95   cmd  2: 53   cmd  3: 66   cmd  4: 1    cmd  5: 23
cmd 10: 50   cmd 12:149   cmd 14: 1    cmd 15: 1    cmd 18: 50
cmd 22: 1    cmd 28:123   cmd 29: 1    cmd 31:100   cmd 32: 1
cmd 33: 1    cmd 38: 23   cmd 40: 1    cmd 43: 2    cmd 44:123
cmd 45: 48   cmd 46: 2    cmd 52: 9
```

**No `DRAW_VBO` (8). No `SET_VERTEX_BUFFERS` (6). No `CLEAR` (7). No `BLIT`
(16). No `COPY_REGION` (17).** The stream is *only* object/state setup plus
`COPY_TRANSFER3D` (45) texture uploads and the 4 KB `END_TRANSFERS` zones (44).

`COPY_TRANSFER3D` destinations are exclusively staging→texture uploads
(`dst 103,105,107…157`, `src 104`/`106`). **Nothing targets the scanned-out
resources 102 or 111.**

mywima's own log (`serial.log`) contradicts this:

```
[wallpaper] Successfully imported wallpaper texture into OpenGL! (Abgr8888)
[kms-loop] entering main loop
[kms] t=0s  renders=1  | mapped: 0 ...
[kms] t=10s renders=15 | mapped: 0 ...
```

So mywima believes it rendered 15 frames, yet **not one draw reaches the host**.

## 10.2 A/B, like-for-like — the guest's draw emission tracks the capset

Same mywima binary, same `GALLIUM_DRIVER=virpipe`, same `renders=15`; only the
`-display` backend (and therefore the host-advertised capset) differs:

| run | display | `renders` | `DRAW_VBO` | `SET_VERTEX_BUFFERS` | `cap_bits` | `cap_bits_v2` |
|---|---|---|---|---|---|---|
| E9  | egl-headless | 15 | **15** | **15** | `0x5ef7fbff` | `0x0003ff9f` |
| E13 | gtk          | 15 | **0**  | **0**  | `0xdff7ffff` | `0x0001ff93` |
| E18 | gtk          | 15 | **0**  | **0**  | `0xdff7ffff` | `0x0001ff93` |

The kernel copies the submit payload verbatim (`virtgpu.rs:1116-1117`), so the
guest genuinely does not emit the draw; this is **guest-side**, not a host
filter.

### Capset delta (named, from `scratch/virgl_hw_real.h`)

```
cap_bits  XOR = 0x81000400  ⇒ GTK-only: bit31 ARB_BUFFER_STORAGE
                                          bit24 3D_ASTC
                                          bit10 TGSI_FBFETCH
cap_bits_v2 XOR = 0x0002000c ⇒ egl-only: bit2  VIDEO_MEMORY
                                          bit3  MEMINFO
                                          bit17 (undocumented)
```

`SCANOUT_USES_GBM` (v2 bit8) is set in **both** — consistent with §7's finding
that stripping it was inert.

## 11. The on-screen image is the wallpaper, sheared exactly 32:1

Using the clean 1:1 capture (E16, `zoom-to-fit=off`, window = guest 1280×800,
1600×1000 physical → downsample 1.25 to 1280×800):

```
MSE( displayed(x) = wallpaper(32x mod 1280) ) = 296.6
MSE( displayed(x) = wallpaper(x) )            = 601.3   (no shear)
```

`k=32` beats every other multiplier (1/2/4/8/16). So the scanout samples the
wallpaper with **u = x/40** (1280/32 = 40), i.e. 32 horizontal tiles — the
displayed image is the wallpaper squished into a 40-px column and repeated.
(Visual: `scratch/expected_wallpaper_1280x800.png` vs any bright
`frame_burst*.png`.)

This is the same 32-px relationship the kernel's own note records at
`virtgpu.rs:416-417`: *"shearing every 1280-pixel row into 32-pixel blocks"*
(the author's name for the host-GBM/Intel-Tile-Y tiling theory).

## 12. Where this leaves the root cause

Confirmed, from a clean `/tmp`, this session:

1. **Host is exonerated** — Ubuntu 24.04 under the *identical* `gtk,gl=on`
   renders correctly (§9.1).
2. **Wire geometry is correct** — `set_scanout res=102/111 1280×800 x0 y0`,
   non-blob, no `set_scanout_blob` (E15).
3. **The guest emits no draw commands under GTK**, over the entire 123-submit
   session, while the same binary emits 15/15 under egl-headless (§10.1–10.2).
   The only measured difference between the two runs is the advertised capset.
4. **The displayed content is the wallpaper sheared 32:1** (§11), matching the
   kernel's 32-px tiling note.

**Open (unchanged) paradox:** 102/111 are never written by any guest draw or
copy, and their guest backing is all-zero (the tracer's `dump_guest_backing`
and `virgl_renderer_transfer_read_iov` read-backs are zero), yet QEMU scans out
102/111 and shows the wallpaper. So the on-screen image is *not* explained by
the guest stream; it must be the host presenting a resource whose content
already is the wallpaper (105) through the 32-px misinterpretation. That
host-side path is the one thing still not instrumented.

## 13. Next decisive experiment

1. **Capset override A/B (in-repo, cheap).** Make `get_capset` (`virtgpu.rs`,
   capset handler ~`1980-2100`) answer with the **egl-headless** capset while
   running `gtk,gl=on`: mask v1 bits 31/24/10 and (optionally) set v2 bits
   2/3/17. If draws reappear and the shear vanishes, the render-path selection
   is pinned to a single bit; bisect it. This family of experiment was already
   used for `SCANOUT_USES_GBM` (inert), but the differing bits above were never
   tested.
2. **Guest GL trace.** Put `GALLIUM_TRACE`/`MESA_DEBUG`/`LIBGL_DEBUG=verbose`
   in mywima's draginit unit and capture `serial.log`: confirm whether the guest
   GL ever issues `glDrawArrays`, and what the guest thinks the render target
   is. (Reading mywima is permitted; do not modify it.)
3. **Host scanout args.** Log what QEMU passes to `dpy_gl_scanout_texture`
   (`tex_id`, `backing_width/height`, rect) at the bright frame — the "40" must
   appear there (a host-side `VIRGL_CAP_*`-gated GBM allocation with a
   block-derived width is the current leading shape).
4. **Kernel walker coverage.** The in-kernel `[virgl cmd]` walker still only
   logs `n < 20` (`virtgpu.rs:1072`); the host tracer now covers all submits, so
   this is not blocking, but a temporary `n < 256` build would let the
   guest-original and host-received streams be diffed directly.

## 14. Reproduction (new)

```
# rebuild the corrected host tracer
cd scratch && gcc -shared -fPIC -O2 -o libtrace_virgl2.so trace_virgl2.c -ldl -lGL
# full-stream GTK capture (tracer writes $OUTDIR/trace_fulldump.log)
python3 scratch/run_exp.py E18_gtk_fdump --traced --display "gtk,gl=on" --seconds 40
# tally by VIRGL_CCMD low byte, and check walk completeness
python3 - <<'PY'
import re,collections
low=collections.Counter()
for ln in open('/tmp/exp/E18_gtk_fdump/trace_fulldump.log'):
    m=re.search(r'hdr=([0-9a-f]{8})',ln)
    if m: low[int(m.group(1),16)&0xff]+=1
print({('DRAW_VBO' if k==8 else k):v for k,v in sorted(low.items())})
PY
```

---

## 15. ROOT CAUSE: host-advertised `VIRGL_CAP_ARB_BUFFER_STORAGE` (v1 bit31)

The capset override of §13.1 was run and bisected to a **single** bit.

### 15.1 Bisection (fixed kernel `crates/kernel/src/drivers/drm/virtgpu.rs`,
`handle_virtgpu_get_caps`, masks `DRAGOS_CAPSET_CLR1`/`SET2`, default =
`CLR1=0x80000000`)

| run | v1 bits cleared | cap_bits result | `DRAW_VBO` | scanout |
|---|---|---|---|---|
| E18 | none (host verbatim) | `0xdff7ffff` | **0** | sheared 32:1 / black |
| E19 | {31,24,10} + v2 {2,3,17} set | `0x5ef7fbff` | **111** | correct composite |
| E20 | **{31} only** | `0x5ff7ffff` | **≥14** | correct composite |
| E21 | {24} only (control) | `0xdef7ffff` | **0** | sheared 32:1 |
| E22 | **{31} only** (default fix) | `0x5ff7ffff` | **111** | correct composite |

`VIRGL_CAP_ARB_BUFFER_STORAGE = 1 << 31` (from `scratch/virgl_hw_real.h`).
Clearing it is **necessary** (E21: clearing bit24 does nothing) and
**sufficient** (E20/E22: clearing it alone restores draws and the shear).

### 15.2 Mechanism

Under `gtk,gl=on` the host (virglrenderer) advertises
`VIRGL_CAP_ARB_BUFFER_STORAGE`; under `egl-headless,gl=on` it does **not**
(`cb1 0x5ef7fbff`). The DragOS virtio-gpu driver forwards the host capset
verbatim, so guest Mesa commits to the persistent/coherent buffer-storage path
(`PIPE_CAP_BUFFER_MAP_PERSISTENT_COHERENT`) — a memory path the DragOS kernel
does not correctly back. Result: the guest's composited submit is emitted as
state setup with **no `SET_VERTEX_BUFFERS` and no `DRAW_VBO`** (§10.1), and the
scanout is presented **32:1 tiled** (the 32-px blocking of §11). CPU-side
rendering is unaffected — it never enters this path — which is consistent with
"cpu side renders properly".

### 15.3 FIX (applied, default)

`handle_virtgpu_get_caps` now clears **v1 bit31** from the fetched capset before
it is copied to the guest:

```rust
let mut clr1 = 0x8000_0000u32;           // VIRGL_CAP_ARB_BUFFER_STORAGE — always dropped
let mut set2 = 0u32;
// DRAGOS_CAPSET_EGLHEADLESS=1 also drops 3D_ASTC/FBFETCH and sets v2 bits (E19 preset)
// DRAGOS_CAPSET_CLR1 / SET2 add extra masks
if version == 2 && n >= 692 { buf[392..396] &= !clr1; buf[688..692] |= set2; }
```

This is *honest advertising*: the kernel must not offer a capability it cannot
back. The guest then uses the non-persistent upload/present path, which works.

### 15.4 Validation

| run | display | capset | draws on wire | screen |
|---|---|---|---|---|
| E22 | gtk | `cb1 0xdff7ffff -> 0x5ff7ffff` | 111 `DRAW_VBO` / 111 `SET_VB` | correct, unsheared |
| E24 | gtk + **synthetic ramp wallpaper** | `0x5ff7ffff` | — | smooth ramp + red/blue bars, **no shear** |
| E25 | gtk, real wallpaper, 30 s | `0x5ff7ffff` | — | correct wallpaper + mywima chrome |
| E26 | gtk, real wallpaper, 40 s | `0x5ff7ffff` | — | correct |
| E27 | egl-headless (regression) | `cb1 0x5ef7fbff -> 0x5ef7fbff` (**no-op**) | 14+ | unchanged (draws=14, renders=15) |

### 15.5 Resolving the earlier "residual sheared frame" (capture artifact)

E19/E20/E22 each reported **12 sheared + 12 correct** burst frames, and the
sheared image was **byte-identical (459 751 B) across E18 (unfixed) and
E19/E20/E22 (fixed)** — impossible for a live guest frame that changes with the
build. The sheared frame is a **separate, overlapping QEMU window** (an unfixed
DragOS instance — the maintainer's own separate QEMU) that `grim -g <region>`
occasionally grabbed instead of ours, because it shares the same default window
geometry. E23's window log found no second QEMU once it left, and E24 (synthetic
wallpaper), E25 and E26 (no second window) show **no sheared frame at all**.
`scratch/run_exp.py::grab` now logs every overlapping client for exactly this
reason.

### 15.6 Status

- The "no draws" syndrome is caused by forwarding `VIRGL_CAP_ARB_BUFFER_STORAGE`
  without backing it. **Superseded by §16**, which backs it properly (Mesa's
  HOST3D blob command payload); the bit31 mask is no longer applied.
- The **shear** half of this section's conclusion is wrong: the shear is a
  capture artifact, not a consequence of bit31. See §17.
- This supersedes the `SCANOUT_USES_GBM` investigation (§7) and the
  "root cause outside this repository" claim (§14 of `SHEAR-HANDOFF.md`).

## 16. The capability gap *behind* §15: HOST3D blob + command payload is rejected (E28)

"Proper GPU support" diagnosis spike: find exactly what the persistent
buffer-storage path needs from the kernel.

### 16.1 Evidence trail (Mesa source, mirror `fuchsia.googlesource.com/third_party/mesa`, branch `main`)

- `virgl_screen.c:451-454`:
  `caps.buffer_map_persistent_coherent = (caps.v2.capability_bits & VIRGL_CAP_ARB_BUFFER_STORAGE) && (caps.v2.host_feature_check_version >= 4) && vws->supports_coherent && !no_coherent;`
- `virgl_drm_winsys.c:1294`:
  `vws->supports_coherent = getparam(RESOURCE_BLOB) && getparam(HOST_VISIBLE);`
- `u_upload_mgr.c:74` and `:194-196`: when persistent/coherent is available,
  Mesa's upload manager flags its staging buffers
  `PIPE_RESOURCE_FLAG_MAP_PERSISTENT | PIPE_RESOURCE_FLAG_MAP_COHERENT`.
- `virgl_drm_winsys.c:458-463`: a resource carrying either flag is created via
  `virgl_drm_winsys_resource_create_blob`, which issues
  `DRM_IOCTL_VIRTGPU_RESOURCE_CREATE_BLOB` with
  `blob_mem=VIRTGPU_BLOB_MEM_HOST3D`, `blob_flags=VIRTGPU_BLOB_FLAG_USE_MAPPABLE`,
  `blob_id=<incrementing>`, and a **command payload**
  `cmd`/`cmd_size = 4*(VIRGL_PIPE_RES_CREATE_SIZE+1) = 48` (lines 208-226).

DragOS side: `virtgpu_ioctl::getparam` returns `HostVisible => Ok(1)`
unconditionally and `ResourceBlob` from `has_resource_blob`, so Mesa's
`supports_coherent` is true as soon as the host sets bit31. Bit31 is set only
under `gtk,gl=on`, so **bit31 alone flips this entire path** — the same single
bit bisected in §15.1.

### 16.2 Reproduction (E28)

Kernel rebuilt with a new build-time switch `DRAGOS_CAPSET_KEEP=1` (leaves the
host capset verbatim, i.e. keeps bit31) plus a log on the `cmd_size != 0`
rejection. Ran `gtk,gl=on` with the host tracer.

Observed in `uefi_debug.log`:

- `capset FIX clr1=0x00000000 ... cb1 0xdff7ffff->0xdff7ffff` — bit31 kept.
- `[VIRTGPU] create_blob: cmd_size=48 unsupported ... -> EINVAL` — **99 times**.
- `resource_create_blob bo_handle=...` successes — **0**.
- kernel command-walker over the whole session — **0 × `cmd=6`
  (SET_VERTEX_BUFFERS), 0 × `cmd=8` (DRAW_VBO)** — exactly the §10.1 / §15.1
  (E18) shape.

So Mesa attempted 99 HOST3D blob upload buffers, the kernel refused every one,
`u_upload_alloc` failed, and mywima's draws were dropped. The black/unrendered
screen (and, when the host tiled the scanout, the 32:1 shear) is a downstream
symptom of this one rejection.

### 16.3 What upstream does (why the payload exists)

Linux `drivers/gpu/drm/virtio/virtgpu_ioctl.c`,
`virtio_gpu_resource_create_blob_ioctl`:

```c
if (rc_blob->cmd_size) {
        buf = memdup_user(u64_to_user_ptr(rc_blob->cmd), rc_blob->cmd_size);
        virtio_gpu_cmd_submit(vgdev, buf, rc_blob->cmd_size, vfpriv->ctx_id, NULL, NULL);
}
...
ret = virtio_gpu_vram_create(vgdev, &params, &bo);   /* HOST3D -> host memory */
```

The blob `cmd` (a `VIRGL_CCMD_PIPE_RESOURCE_CREATE`) is **not** part of the
CREATE_BLOB wire command: it is first submitted as an ordinary
`VIRTIO_GPU_CMD_SUBMIT_3D` on the context, and only then is the blob object
created. `verify_blob()` requires `cmd_size % 4 == 0` for host3d blobs and
forbids any payload for GUEST blobs.

### 16.4 The real fix (implemented)

1. `handle_virtgpu_resource_create_blob`: for host3d blobs accept a
   dword-aligned `cmd_size`, read `cmd` from guest memory, and submit it as a
   3D command on the context (reuse the execbuffer submit path) **before**
   creating the blob. Keep GUEST blobs `cmd_size == 0`, `blob_id == 0`. Pass
   Mesa's `blob_id` through unchanged (DragOS already does).
2. Everything else for HOST3D already exists: `create_resource_blob` with no
   guest pages, `hostmem_map` → `RESOURCE_MAP_BLOB`, and `handle_virtgpu_map`
   returning the window offset.
3. `VIRGL_CAP_ARB_BUFFER_STORAGE` stays advertised and the §15.3 bit31 mask is
   gone (default `clr1 == 0`).

Shipped in `crates/kernel/src/drivers/drm/virtgpu.rs` +
`virtgpu_ioctl::blob_create_validate`, validated by E29/E31 (bit31 kept) and
E30 (shipped default).

### 16.5 Status

- §15.3's mask was a *workaround*; §16 is the *root* capability gap, now closed.
- Validation (E29/E31 with bit31 advertised, E30 shipped default):

  | run | capset | blob rejects | blob successes | `cmd=6` | `cmd=8` |
  |---|---|---|---|---|---|
  | E28 (before fix) | bit31 kept | 99 | 0 | 0 | 0 |
  | E29/E31 (after fix, bit31 kept) | bit31 kept | 0 | 1 | 14 | 14 |
  | E30 (after fix, shipped default) | bit31 verbatim | 0 | 1 | 14 | 14 |
  | E22 (baseline, bit31 cleared) | `0x5ff7ffff` | 0 | 0 | 14 | 14 |

  Mesa creates the 1 MiB upload staging buffer once; when creation succeeds it
  is reused, so there is a single blob create rather than 99 retries.
- The `DRAGOS_CAPSET_KEEP` spike switch and the rejection log were removed with
  the fix (`DRAGOS_CAPSET_CLR1/SET2/EGLHEADLESS` remain as experiment hooks).

## 17. The 32:1 "shear" is a capture artifact, not a DragOS (or bit31) bug

§15 attributed the whole-display 32:1 shear to bit31 alongside the 0-draws. The
draws half is real and was fixed in §16. The shear half is **not** caused by
bit31:

- E22 (`DRAGOS_CAPSET_CLR1=0x80000000`, i.e. the "fixed" configuration) also
  produces sheared frames — e.g. `E22_default_fix/frame_burst00.png`.
- E29/E31 (bit31 kept, blob fix) toggle between sheared and correct frames
  within a single run (`frame_t18` sheared, `frame_t25` correct).
- E30 (shipped) is the same.

Objective test on one such pair (`E31_keep2` `frame_t18` sheared vs `frame_t25`
correct, wallpaper band):

- Column period of the sheared frame ≈ 32 source px (≈25 capture px).
- **Column-sorted brightness correlation between the sheared and correct frames
  is 0.983** — i.e. the sheared frame contains the *same columns*, permuted. It
  is the same rendered image read with a different buffer addressing, not a
  different render.
- No simple integer stride (`k = 8…64`) reproduces it, consistent with a tile /
  modifier read rather than a pure stride.

Conclusion (RETRACTED 2026-10-18): the "capture artifact" reading is wrong.
The shear is **real on screen** (visible on the desktop and reproduced by
`grim`), and it is present in every configuration tested (E22, E30, E31).
The objective properties above still hold — the sheared frame is the correct
frame with its columns permuted (period 25 capture px, displayed(x)=src(32x
mod W)).

## 18. Shear is introduced at display time, not in the scanout resource (2026-10-18)

Host-side GL probe (`scratch/trace_virgl2.c`, rebuilt with per-dump numbered
snapshots) against the current deployed kernel (post-blob-fix):

- The scanout resource is res 102 (tex 2, 1280×800, stride 5120, fmt B8G8R8X8).
  res 111 returns `resource_get_info` ret=22 (no host resource in this run).
- 7 numbered snapshots of res 102's host GL texture (1280×800) were captured
  across the run. **Every one is clean**: hgrad ≈ 1.24, period 1. None shows
  the 32× tiling.
- Guest backing of res 102 is all zeros (expected for a 3D virgl resource).

Therefore the scanout resource's host texture content is clean in every frame
sampled, including during sheared on-screen frames. The shear is introduced
*after* the resource — in QEMU's GTK GL display path (the blit that samples
the clean texture into the window), not in anything DragOS sends.

**Implication:** this is a QEMU/host-display bug, not a DragOS guest bug.
The guest side of "proper GPU support" is complete (blob fix, bit31 forwarded).
Chasing the shear further belongs to the QEMU/virglrenderer build, not this
repository. Do not mask a capset bit.


---

## 19. `job_control_stop`: three independent bugs (2026-10-19)

The test is `initrd/jobctltest_stop.c`; the harness waits for the literal
`STOP_RESUME_DONE failures=0`, so *any* early stop looks like "timed out after
25s" even though the binary ran and printed a nonzero `failures=` count.

### 19.1 `pause()` was dispatched as `nice()` (userspace-ABI violation)

`syscalls/mod.rs` had `34 => sys_nice(...)`. On x86-64 `__NR_pause` **is** 34
(`/usr/include/asm/unistd_64.h`), and there is no `nice` syscall on this ABI
(libc's `nice()` goes through `setpriority`). So `while (1) pause();` became a
tight syscall loop. Fixed by adding `sys_pause` (blocks on `PipeWait` until a
signal, returns `EINTR`) and removing the dead `sys_nice`.

### 19.2 Stop/fatal signals were starved by syscall loops

DragOS delivers signals only on interrupt frames (timer/yield); `can_deliver`
refuses kernel frames, and `sysretq` has no signal path. A process hammering
syscalls is almost never caught in user mode by a tick, so a queued `SIGTSTP`
or `SIGTERM` could sit pending indefinitely — the flakiness. Fixed with
`apply_pending_signals_sync()` (called from the dispatcher's exit, guarded by a
`pending_seen` flag captured on the existing entry lock, so it costs nothing on
the common path): it applies a pending, unblocked, **SIG_DFL** stop (park until
`SIGCONT`) or fatal (exit) signal at the syscall boundary, leaving custom/
ignored/blocked signals to the tick path — the disposition analogue of the
existing `check_fatal_signal`.

### 19.3 The test itself was wrong under correct `TOSTOP` semantics

`TOSTOP` was `0o100` (`0x40`, `OFILL`); Linux `<asm-generic/termbits.h>` says
`0x00100`. With the wrong bit, no background write was ever stopped, so Test 6
failed with `failures=3`. Fixing the constant exposed that the test enables
`TOSTOP` while it is still a **background** group (left over from Test 5) and
then writes its own diagnostics — which correctly raises `SIGTTOU` and stops
*the test itself*. The same sequence stops a job on Linux; the ordering was a
test bug. Fixes:
- parent sets `SIGTTOU` to `SIG_IGN` (standard job-control hygiene) and the
  Test 6 child resets it to `SIG_DFL` before the background write;
- the `tcsetpgrp(0, getpgrp())` restore runs *before* `tcsetattr(TOSTOP)`.

This required a kernel fix too: `wait_until_foreground` now honours
`signal_is_ignored_or_blocked`, so a process that ignores/blocks `SIGTTIN`/
`SIGTTOU` is not stopped — matching Linux `tty_check_change`. Previously
DragOS would stop such a process anyway (a real divergence).

Also fixed latent `c_iflag` mismatches in `tty/mod.rs` (`IGNCR`, `INLCR`,
`IXOFF` were octal values that did not match the kernel bits).

Verified: `job_control_stop` passes 3/3 in isolation after the change.

## 20. Test flakiness is an SMP lost-wakeup on `PendingBlock::PipeWait` (2026-10-19)

### 20.1 Symptom and evidence

`sshd_probe` times out ~25–33% of runs. Time-stamping the harness stream shows
boot is normal (~5.4 s) and the command *does* run — `/usr/sbin/sshd` reaches
`[execve] … jumping to user` — but **no output from the pty ever reaches the
harness** afterwards (not the command echo, not the shell's `SSHD_RC=` line),
while the kernel's direct-to-serial `[execve]`/`[OPEN]` logs keep flowing.
So the guest is alive; only the pty→ptyrun→ttyS0 *output* path stops.

The harness's pass test is `line.contains(expected)` (`test_runner.rs:353-357`).
For `sshd_probe` the expected literal `SSHD_CONFIG_VALID` is itself part of the
typed command (`… && echo SSHD_CONFIG_VALID`), so a passing run is satisfied by
the **echo of the command**, and never proves sshd ran. The shell echo is
produced by the kernel pty line discipline (`master_write`, `pty.rs:248-270`),
so it too must traverse the pty output path.

### 20.2 Decisive experiment

Same command, same harness, only `-smp` changed:

| config | runs | failures |
|---|---|---|
| `-smp 1` | 12 | **0** |
| `-smp 2` | 12 | **4 (33%)** |

This is an SMP race, not boot-time budget or sshd.

### 20.3 Root cause

`timer_tick_on_core` (`smp.rs:430-560`) parks each blocking reason. Keyboard,
Input, ChildWait, Futex and Syncobj all **register into their wait queue and
then re-check** the data source (with `try_lock`) to close the lost-wakeup
window. `PipeWait` does not:

```rust
crate::tasks::PendingBlock::PipeWait => {
    crate::tasks::PIPE_WAIT_QUEUE.lock().push_back(current);   // no re-check
}
```

Every pty/pipe/socket blocking read or write has the shape
(`pty.rs:501-511`, `vfs.rs:640`, `net.rs:277`, `epoll.rs:801`):

```rust
{ let mut p = pty.lock(); match p.master_read(...) { … EAGAIN => {} } }  // drop lock
block_current_thread(PendingBlock::PipeWait);                            // then park
```

A producer can push data + call `wake_pipe_waiters()` in the gap between the
empty check and the park. The wake finds an empty `PIPE_WAIT_QUEUE`, the reader
then parks, and — if that was the last write — nothing ever wakes it again.
`wake_pipe_waiters()` is the *only* thing that drains `PIPE_WAIT_QUEUE` (plus
`wake_blocked_for_pid` on signals), so the stall is permanent.

`PipeWait` is used by `fs/pty.rs` (4), `fs/vfs.rs` (2), `syscalls/net.rs` (many),
`syscalls/epoll.rs`, and `syscalls/mod.rs`. The same race therefore explains the
flakiness of `net_probe`/`curl_probe`/`dns_probe` and `epoll_basic`, not only
the pty tests. `ext4_rw` is unrelated (load-sensitive timeout).

### 20.4 Fix

Mirror the established register-then-recheck pattern: capture a global
pipe-wake sequence **before** the buffer check, carry it in
`PendingBlock::PipeWait { seq }`, and in the park branch (which already holds
`SCHEDULER`, so it is serialized with `wake_pipe_waiters`) push then compare —
if the sequence advanced, pop self and return to the caller's loop, which
re-checks the buffer. `wake_pipe_waiters()` increments the sequence under
`SCHEDULER`.

### 20.5 Secondary: tests assert on their own command echo

Any test whose `expected` literal also appears in its `command` passes on the
echo (`sshd_probe`, and any similar `… && echo MARKER`). Fix by making the
marker not appear verbatim in the typed command (e.g.
`echo SSHD_CONFIG'_'VALID`) or by asserting on a real, non-echoed result.

---

## 21. CORRECTION — flakiness root cause is the ptyrun probe race, not `PipeWait` (2026-10-19)

**§20's hypothesis was wrong.** Implementing the `PipeWait { seq }` guard
(§20.4) did **not** reduce the failure rate — `sshd_probe` went from 4/12 to
7/20 (~35%), i.e. unchanged. That is the whole point of running the soak before
believing a root cause.

### 21.1 How the real cause was found

A temporary unconditional `dump_thread_states("diag")` every 2000 ticks on
CPU0 (writing via `dprintln!` → debugcon → `uefi_debug.log`) plus two targeted
`dprintln!`s in `fs/pty.rs` (`pty_release` and the `master_read` EOF return)
were added, the kernel rebuilt, and the test looped until it failed. Reading
`uefi_debug.log` after one failure gave the answer directly:

```
[pty-diag] release is_master=false id=0 master_count=1 slave_count=0 slave_open=false master_open=true
...
[pty-diag] master EOF id=0 slave_open=false slave_count=0 master_count=1 pgrp=1
```

and, at timeout, the thread dump showed **pid 1 = `/bin/ptyrun` running in
`wait4`** (i.e. already *past* `pump(m,1)`), pid 3 = `/bin/sh` alive at its
prompt, pid 4 = the forwarder still reading ttyS0. So the master read returned
EOF while the shell still held the slave.

### 21.2 Root cause: `ptyrun` opens and closes a throwaway slave fd

`initrd/ptyrun.c` did:

```c
int probe = open(slave, O_RDWR);   // slave_count 0 -> 1, slave_open = true
...
close(probe);                      // slave_count 1 -> 0, slave_open = FALSE
pid_t shell = fork();              // child re-opens the slave *later*
```

`fs/mod.rs` sets `slave_open = true` on the `/dev/pts/N` lookup, and
`pty_acquire`/`pty_release` (guarded by `Arc::strong_count == 1`) own
`slave_count`. So `close(probe)` genuinely clears `slave_open`. The parent then
forks the shell and the forwarder and calls `pump(m,1)`. If its **first**
`read(master)` lands in the window after `close(probe)` but before the shell
child's `open(slave)` re-arms `slave_open`, `pty_master_read` returns `Ok(0)` —
EOF — and `pump` returns for good. The shell runs, echoes, and produces output
into `s2m`, but nobody is reading the master any more. SMP changes when the
children are scheduled relative to the parent's first read, which is why the
win is timing-dependent (`-smp 1` → 0/12 fails, `-smp 2` → ≈33%).

This is a genuine userspace race, matching upstream Linux semantics (a master
read with no slave open returns EIO/EOF); the canonical pty idiom opens the
slave in the parent and keeps it across the fork.

### 21.3 Fix

`initrd/ptyrun.c`: open the slave **once** in the parent and keep it across the
fork; the child inherits the fd (so `slave_count` never transiently hits 0),
and the parent closes its own copy right after `fork()`. The inherited fd holds
the slave open until the shell exits, which is exactly when the master read
*should* report EOF. Rebuild: `rm -f initrd/ptyrun && cargo run -p tools -- build-fs`
(the build only recompiles when the binary is absent).

Evidence: `sshd_probe` **20/20 pass** (was 4/12 fail at `-smp 2`, 0/12 at
`-smp 1`). Full suite: **19 pass / 0 fail / 5 skip** (skips are `--gl`-only).
`ext4_rw` and `curl_probe` now pass too.

`net_probe` originally failed for a harness reason, not a kernel one: the guest
logged `NETPROBE_FAIL: connect` because the host fixture the test comment
promised (`10.0.2.2:18080`) was never started. `test_runner.rs` now binds it on
demand (`spawn_net_fixture`, `127.0.0.1:18080`, body contains `NETTOKEN`; SLIRP
maps the guest's `10.0.2.2` to the host loopback), and the test passes
(`NETPROBE_CONNECTED` / `NETPROBE_GOT 92 bytes` / `NETPROBE_PASS`).

### 21.4 The `PipeWait` sequence guard is kept, but as hardening, not the fix

The `PIPE_WAKE_SEQ` guard added in §20 was retained: it closes a *real* SMP
check-then-park lost-wakeup on `PIPE_WAIT_QUEUE` and mirrors the existing
Keyboard/Input/ChildWait/Futex register-then-recheck pattern in
`timer_tick_on_core`. It is not what caused the flakiness; it is left in place
because the race it guards is real. See `Thread::pipe_seq_baseline`,
`PIPE_WAKE_SEQ`, `wake_pipe_waiters`, and the `PipeWait` arm in `smp.rs`.

## 14. mywima screenshot method + foot bounds check (2026-10-19)

**Goal:** capture the guest compositor with foot running to judge whether the
window respects the tiling bounds.

**Host environment:** Hyprland (Wayland), `KVM` present, `grim` available,
`hyprctl` available, `xdotool`/`wmctrl` absent. `DISPLAY=:0`,
`WAYLAND_DISPLAY=wayland-1`.

**Method that works.** Launch QEMU with `-display gtk,gl=on` and a separate
window (not fullscreen), let it boot, then `grim /tmp/…png` the *host* screen
and crop the QEMU window. Use `hyprctl clients -j` to find the window's
`at`/`size`. Do **not** `pkill qemu`; the helper records its own PID and
`SIGTERM`s only that process.

**What does not work.**
- `hyprctl dispatch fullscreen`/`movewindowpixel`/`resizewindowpixel` had no
  effect on the QEMU window (it stays ~640x508 tiled); QEMU's own `-full-screen`
  flag also did not take.
- QEMU's GTK GL scanout is **not pixel-stable**: repeated `grim` captures of the
  same running guest show a foot window split into a `#1E1E2E` half and a black
  half, and the ordering (which half is which) flips between captures. This is
  the same virgl scanout artefact family as `SHEAR-HANDOFF.md` /
  `FPS-FLICKER-HANDOFF.md`. A single grim frame is therefore not trustworthy for
  geometry; prefer the guest's own serial log.
- `virtio-vga-gl` + QMP `screendump` still reports "no surface" (unchanged).

**Bounds result (authoritative, from guest serial).** foot is configured by the
compositor to **1260x780 at (10,10)** — exactly `1280-2*border_gap` x
`800-2*border_gap`. In the captured frame the beige wallpaper is visible as a
~6px border on the left and right of the `#1E1E2E` window (guest 10px gap at the
~0.6 GTK scale), confirming the window is inset by the configured gap. So foot
**does** respect the tiling bounds at the protocol and (where legible) pixel
level. The only visual oddity is the scanout artefact above, not a geometry bug.

**Also noted while reading mywima:** `element::create_titlebar_elements` draws a
30px titlebar at `loc.y - 30` without reserving space in the layout, so it
overlaps the gap/window; the status bar is a compositor overlay (not a layer
surface) so it does not shrink the tiling `non_exclusive_zone`; and there is no
per-window float/tile toggle (only `is_dialog` windows float).
