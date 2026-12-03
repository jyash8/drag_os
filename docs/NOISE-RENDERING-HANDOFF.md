# NOISE-RENDERING-HANDOFF — white-noise / column-shear in the virgl scanout

**Status: OPEN.** Handoff for another agent to continue the investigation.
Last narrowed: 2026-12-03 (§17 of `docs/SHEAR-HANDOFF.md`).

---

## TL;DR

The DragOS desktop renders a visible artifact: **white-noise / horizontally sheared /
column-repeated** content (32 px vertical columns, period 25 capture px). A
compositor-independent test has proven the **kernel DRM presentation is clean** —
both the 2D dumb-buffer flip (`dynrainbow`) and the 3D texture-transfer flip
(`dynrainbow3d`) render correctly. The defect is therefore **not** in the kernel
DRM/virtgpu driver.

The corruption is narrowed to the **host-side Mesa GL / virgl command
(`EXECBUFFER`) path** that the compositor (mywima) uses — i.e. QEMU's
`virglrenderer` (host) executing the guest's GL command stream. This is a host-side
investigation, not a DragOS kernel code change.

---

## What is already established (do not re-litigate)

- **Kernel DRM presentation is clean.**
  - `dynrainbow`: 2D dumb buffer updated every frame, presented with DRM
    `PAGE_FLIP` — renders clean.
  - `dynrainbow3d`: 3D texture created via `VIRTGPU_RESOURCE_CREATE`, mapped via
    `VIRTGPU_MAP`, uploaded via `TRANSFER_TO_HOST`, flipped — renders clean.
  - Both are compositor-independent, so the kernel 2D flip and 3D texture
    transfer paths do **not** introduce the noise/shear.
- **The guest's wallpaper reaches the host cleanly** (host texture `tex 4` is
  clean), yet the fb texture used for scanout acquires sheared content — so the
  corruption is introduced *after* the guest upload, during host GL processing.
- **Host OpenGL texture readback** (`scratch/libtrace_tex105.so` via
  `glReadPixels`) showed the directly-allocated scanout texture (`res 105`) is
  clean/unsheared, while the compositor's fb framebuffers (`res 102`/`111`)
  contain the sheared wallpaper.
- **Instrumented GL trace (epoxy hooks)** of the QEMU process shows:
  - Five distinct GL contexts (A–E); context A (vrend) services the compositor's
    frame-buffer binds and the 104×28 corner-clock re-uploads; context C/D do the
    clear+blit dance (VIEWPORT 1280×960 vs 1280×1016).
  - **Zero glu/s/copies** observed across the complete hooked entry-point set
    (DrawRangeElements, instanced, basevertex, multi*, indirect,
    CopyTexSubImage2D, CopyImageSubData, TexSubImage3D, TexImage3D). The writer
    that fills the scanout fb with sheared content is in a remaining blind spot.
  - Swapchain alternation is visible: one buffer holds the sheared wallpaper, the
    other is ~black + widgets.
- **Command-stream anomaly (correlational, not causal):** in a guest command
  stream comparison, DragOS issued **0 `SET_VERTEX_BUFFERS` and 0 `DRAW_VBO`**
  vs Ubuntu's **7497 / 9636** (SHEAR §15.2). A missing/broken draw path is a
  candidate mechanism for "missed draws → stale/sheared fb" but has not been
  proven causal.

---

## Candidate hypotheses (next agent should test these)

1. **A scaled + tiled blit** — a blit scaled 1280→40 and tiled ×32 would yield
   exactly the observed `src(32x mod 1280)` pattern. A blit into a **mis-sized
   FBO attachment** is now observable (BIND_FBO + blit rects are hooked). This
   is the top hypothesis class for the next run.
2. **An unhooked writer** — the scanout fb is filled by a path not yet hooked:
   a blit into an fb-attached FBO whose geometry wasn't attributable before
   `glBindFramebuffer` was hooked, an upload into a bind target now seen via
   `glBindTexture`, or a db2 entry point not yet instrumented.
3. **Missing draw / vertex-buffer state** — the guest sends no
   `SET_VERTEX_BUFFERS`/`DRAW_VBO`; if the compositor relies on state the host
   does not fully preserve, the scanout could retain stale/sheared content.
4. **Stride / modifier negotiation** — host advertises
   `VIRGL_CAP_V2_SCANOUT_USES_GBM=1`; if the guest does not negotiate the GBM
   modifier, virglrenderer may allocate/sample with a wrong stride (earlier
   flag-clearing did **not** fix the shear, so this is weakened).

---

## Instrumentation already built

- `scratch/libtrace_tex105.so` — host OpenGL texture probe (`glReadPixels`).
- `scratch/verify_graphics.py` — launches QEMU, verifies window capture, measures
  luminance/shearing
  (`/home/jyash8/.local/state/quickshell/.venv/bin/python3 scratch/verify_graphics.py`).
- Epoxy GL hook instrument (context attribution, FBO/blit/tex hooks; see SHEAR
  §16). *Error to be aware of:* the `[FB]` attachment probe initially used wrong
  constants (`OBJECT_TYPE` is `0x8CD0`, not `0x8740`); re-probed correctly in run 9.
- Live captures: `fixed_qemu_live.png` (window), `/tmp/dragos_screen.png`.

---

## Suggested next steps

1. **Reproduce under the instrument** and capture a full run with all hooks
   enabled (BIND_FBO, blit rects, TexSubImage, bind targets). Look for any write
   whose source rect is 1280×800 and whose destination is a mis-sized FBO.
2. **Test hypothesis 1 explicitly:** instrument `glBlitFramebuffer` source/dest
   dims and the currently-bound FBO attachment size at each blit. A 1280→40
   scale + ×32 tile would be the smoking gun.
3. **Test the missing-draw hypothesis:** capture the guest's `VIRTGPU_EXECBUFFER`
   cmd-stream contents (kernel-side or via a host-side virgl protocol tracer) and
   grep for `DRAW_VBO`/`SET_VERTEX_BUFFERS`. If the compositor truly sends none,
   determine how it expects geometry to be rasterized.
4. **Cross-check with a host-side reference** compositor (e.g. run a known-good
   guest GL compositor under the same QEMU/virglrenderer) to confirm whether the
   artifact is DragOS-guest-specific or host-universal.

---

## Reproduce

```
cargo run -p tools -- run   # launches QEMU (2GB, SMP2, VirtIO, Audio)
# desktop compositor mywima runs with XDG_RUNTIME_DIR=/tmp (see AGENTS.md)
python3 scratch/verify_graphics.py   # measure luminance/shearing
```

---

## Relevant files & references

- `docs/SHEAR-HANDOFF.md` — the primary, most detailed investigation log (today's
  decisive narrowing is §17; history §1–§16).
- `docs/virgl-vs-linux.md` — kernel DRM/virtgpu vs Linux `virtgpu` comparison.
- `docs/linux-vs-dragos-syscalls.md` — syscall ABI deltas.
- `artifacts/linux_abi_divergences.md` — F1–F16 divergence audit (F15:
  `SUPPORTED_CAPSET_IDS` hardcoded in `virtgpu_ioctl.rs:289-300`).
- Kernel virtgpu: `crates/kernel/src/drivers/drm/virtgpu_ioctl.rs`,
  `virtgpu_object.rs`, `virtgpu_plane.rs` (kernel verified clean; host path is the
  target).

---

## Constraint for the next agent

This is a **host-side / QEMU-virglrenderer** investigation. Do not spend time
changing the DragOS kernel DRM driver to "fix" this — the kernel presentation is
proven clean. If you cannot reproduce against the host, document what you tried
and re-open the command-stream hypothesis with evidence.
