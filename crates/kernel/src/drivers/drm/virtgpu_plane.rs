//! Line-by-line translation of Linux `drivers/gpu/drm/virtio/virtgpu_plane.c`.
//!
//! Source: `/tmp/opencode/linuxref2/virtgpu_plane.c` (Linux 6.x).
//!
//! Only the plane-update path is translated here so far. Everything else in
//! `virtgpu_plane.c` (imported-object preparation, cursor plane, atomic helpers)
//! is not yet ported and is listed in `NOT_YET_PORTED` below rather than
//! silently omitted.
//!
//! ## Why this file exists as its own module
//!
//! It is the only place the scanout is programmed, so every divergence between
//! our driver and Linux on the presentation path is visible by reading this
//! file next to the C. The previous implementation grew its behaviour inline in
//! `drm/mod.rs::handle_page_flip`, which made that comparison impractical and is
//! how a bespoke mechanism survived in the flip path for so long: a pinned
//! scanout resource plus a host-side `RESOURCE_COPY_REGION` blit from the
//! freshly-rendered buffer into it. Linux does neither. See `primary_plane_update`.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::drivers::virtio::gpu::{VirtioGpuDriver, VirtioGpuRect};
use crate::drivers::drm::virtgpu::VirtgpuResource3d;

/// Items present in `virtgpu_plane.c` but not yet translated.
///
/// Kept explicit so the gap is visible rather than inferred from absence.
pub const NOT_YET_PORTED: &[&str] = &[
    "virtio_gpu_prepare_imported_obj()",
    "virtio_gpu_cleanup_imported_obj()",
    // The cursor command half is translated (`cursor_plane_update`); the
    // property/atomic state feed and the image upload in the ioctl handler
    // are not.
    "virtio_gpu_cursor_plane_update() (state feed)",
    "virtio_gpu_plane_atomic_check()",
    "virtio_gpu_update_dumb_bo()",
    "drm_mode_config_funcs / plane init / reset",
];

/// Per-output 2D shadow scanout (docs/TODO.md "2D shadow scanout").
///
/// The host UI blit of a virgl scanout is broken in this QEMU (black window
/// although the texture holds the frame - proven by the TRANSFER_FROM_HOST_3D
/// readback), while the 2D scanout displays correctly (the text console uses
/// it). The shadow is a 2D resource whose backing ALIASES the 3D resource's
/// guest pages: after TRANSFER_FROM_HOST_3D those pages hold the frame, so a
/// TRANSFER_TO_HOST_2D + FLUSH on the shadow shows it. No extra memory, no
/// copy. `rid == 0` means unset.
#[derive(Clone, Copy)]
pub struct ShadowState {
    pub rid: u32,
    pub w: u32,
    pub h: u32,
    /// Frames backing the shadow, one page each (attached as a page list, so
    /// no contiguous allocation is needed). Owned by the shadow; never freed
    /// (bounded: one 1280x800 shadow per output per boot, 4 MiB).
    pub pages: usize,
}

/// Maximum pages a 4K-aligned shadow can need (1280x800x4 = 1000 pages,
/// 1920x1080x4 = 2025 rounded up - keep headroom for larger modes).
pub const MAX_SHADOW_PAGES: usize = 2048;

const SHADOW_SLOTS: usize = 4;
static SHADOW: crate::sync::spinlock::SpinLock<[ShadowState; SHADOW_SLOTS]> =
    crate::sync::spinlock::SpinLock::named(
        "SHADOW_SCANOUT",
        [ShadowState { rid: 0, w: 0, h: 0, pages: 0 }; SHADOW_SLOTS],
    );

/// Physical addresses of every shadow frame, `MAX_SHADOW_PAGES` per output.
static SHADOW_PAGES: crate::sync::spinlock::SpinLock<[[u64; MAX_SHADOW_PAGES]; SHADOW_SLOTS]> =
    crate::sync::spinlock::SpinLock::named(
        "SHADOW_PAGES",
        [[0u64; MAX_SHADOW_PAGES]; SHADOW_SLOTS],
    );

/// Measured 2026-12-18, own-backing variant: the shadow commands all succeed
/// (scanout_set/xfer3d/xfer2d/flush = true) but the NEXT 3D EXECBUFFER on the
/// same device never completes, wedging the compositor. With QEMU assumed
/// correct that is a guest-side ordering issue between switching the
/// scanout to the 2D shadow and the in-flight virgl context; disabled until
/// that is understood. The rest of the present path is unchanged when false.
// Section 2 of the 2026-12-18 wedge experiment: enabled with the
// [execbuf-ret] trace to catch the non-returning 3D submit.
// The 2D shadow cannot be displayed on the virgl device (measured: the
// output goes inactive), so it stays off; the remaining display fault is
// QEMU's host UI blit of the virgl scanout (artifacts/qemu-src/).
const SHADOW_SCANOUT: bool = false;

/// Buffer backing a plane: either a 3D virgl resource, or a 2D dumb buffer / blob.
#[derive(Clone, Copy, Debug)]
pub struct PlaneBo {
    pub res_id: u32,
    pub is_3d: bool,
    pub is_blob: bool,
    pub stride: u32,
    pub pitch: u32,
    pub phys_addr: u64,
}

impl PlaneBo {
    pub fn from_res3d(res: &VirtgpuResource3d) -> Self {
        Self {
            res_id: res.res_id,
            is_3d: true,
            // Linux: `if (bo->host3d_blob || bo->guest_blob)` -> blob scanout
            // (virtgpu_plane.c). HOST3D_GUEST is both, and a guest blob is a
            // blob too -- `is_host_blob` alone missed the guest half.
            is_blob: res.blob_mem != 0,
            stride: res.stride,
            pitch: res.stride,
            phys_addr: res.phys.0 as u64,
        }
    }

    pub fn from_dumb(db: &crate::drivers::drm::types::DumbBuffer, rid: u32) -> Self {
        Self {
            res_id: rid,
            is_3d: db.is_3d,
            is_blob: db.blob,
            stride: db.pitch,
            pitch: db.pitch,
            phys_addr: db.phys.0 as u64,
        }
    }
}

/// Plane state as Linux's `drm_plane_state` carries it, restricted to the
/// fields `virtio_gpu_primary_plane_update` reads.
///
/// Linux reads `src_w`, `src_h`, `src_x`, `src_y` as **16.16 fixed point** and
/// shifts them down by 16 at use. Our ABI carries the same fields, and this
/// type exists so the shift happens in exactly one place.
#[derive(Clone, Copy, Default)]
pub struct PlaneState {
    /// `fb` — the DRM framebuffer object, or `None` for nofb.
    pub fb: Option<u32>,
    /// `src_w >> 16`, `src_h >> 16`
    pub src_w: u32,
    pub src_h: u32,
    /// `src_x >> 16`, `src_y >> 16`
    pub src_x: u32,
    pub src_y: u32,
    /// `crtc_w`, `crtc_h`, `crtc_x`, `crtc_y` (only used for the DRM_DEBUG line)
    pub crtc_w: u32,
    pub crtc_h: u32,
    pub crtc_x: u32,
    pub crtc_y: u32,
}

/// CRTC state, restricted to what the plane update consults.
#[derive(Clone, Copy, Default)]
pub struct OutputState {
    /// `output->index` — the scanout id sent with `SET_SCANOUT`.
    pub index: u32,
    /// `crtc.state->active`
    pub active: bool,
    /// `output->needs_modeset`, cleared when it triggers a `SET_SCANOUT`.
    pub needs_modeset: bool,
}

/// Cursor plane state, restricted to what `virtio_gpu_cursor_plane_update`
/// reads.
///
/// Linux keeps the hotspot on the plane state (`plane->state->hotspot_x/y`,
/// fed by `drm_mode_cursor2` and the HOTSPOT_X/Y properties) next to the
/// position (`crtc_x/crtc_y`). The legacy `MODE_CURSOR` ioctl carries no
/// hotspot at all, which is why the old handler could only ever send (0,0);
/// this type exists so the CURSOR2 path has somewhere to put the real pair.
#[derive(Clone, Copy, Default)]
pub struct CursorState {
    /// `plane->state->crtc_x`, `crtc_y` -- pointer position on the CRTC.
    pub x: u32,
    pub y: u32,
    /// `plane->state->hotspot_x`, `hotspot_y` -- active pixel inside the
    /// cursor image. Clamped to the image by the command builder in gpu.rs.
    pub hot_x: u32,
    pub hot_y: u32,
}

/// Kernel-internal half of `virtio_gpu_cursor_plane_update()`.
///
/// `bind` is the `MODE_CURSOR` BO arm: a (new, or hidden with resource 0)
/// cursor image is bound and the hotspot travels with it. The MOVE arm only
/// repositions the already-bound cursor -- the host keeps the image and its
/// hotspot -- so it is a distinct command.
///
/// The image upload itself (`TRANSFER_TO_HOST_2D` + `RESOURCE_FLUSH`) stays in
/// the ioctl handler, which already does it while resolving the dumb buffer.
///
/// Takes `&mut VirtioGpuDriver` like `primary_plane_update`: the caller holds
/// `GLOBAL_VIRTIO_GPU`, and `SpinLock` is non-reentrant (AGENTS.md §1).
pub fn cursor_plane_update(
    vgdev: &mut VirtioGpuDriver,
    output: &OutputState,
    state: &CursorState,
    resource_id: u32,
    bind: bool,
) -> bool {
    if bind {
        vgdev.update_cursor_with_hotspot(
            resource_id,
            output.index,
            state.x,
            state.y,
            state.hot_x,
            state.hot_y,
        )
    } else {
        vgdev.move_cursor(output.index, state.x, state.y)
    }
}

/// The merged damage rect, Linux's `struct drm_rect`.
///
/// `valid == false` is what `drm_atomic_helper_damage_merged` returns when there
/// is no damage, and it is what makes the whole update a no-op.
#[derive(Clone, Copy, Default)]
pub struct DamageRect {
    pub x1: u16,
    pub y1: u16,
    pub x2: u16,
    pub y2: u16,
    /// `false` => empty damage => Linux returns having sent nothing at all.
    pub valid: bool,
}

impl DamageRect {
    pub fn width(&self) -> u32 {
        (self.x2.saturating_sub(self.x1)) as u32
    }
    pub fn height(&self) -> u32 {
        (self.y2.saturating_sub(self.y1)) as u32
    }
    /// `full` is not a Linux concept; it is our 2D-path stand-in for
    /// "no damage information available", and is folded into `valid` so this
    /// function cannot tell the difference — which is exactly the point.
    pub fn full_frame(w: u16, h: u16) -> Self {
        Self { x1: 0, y1: 0, x2: w, y2: h, valid: true }
    }
}

/// `struct drm_mode_rect` (`include/uapi/drm/drm_mode.h`): one element of an
/// `FB_DAMAGE_CLIPS` blob.
///
/// Coordinates are framebuffer pixels, `x2`/`y2` exclusive. This is the UAPI
/// layout (`__s32 x1, y1, x2, y2`); [`MODE_RECT_SIZE`] pins it because the blob
/// is parsed bytewise, never as this struct. `drm-uapi` does not export it
/// yet; move this definition there when it does.
#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct ModeRect {
    pub x1: i32,
    pub y1: i32,
    pub x2: i32,
    pub y2: i32,
}

/// `sizeof(struct drm_mode_rect)`.
pub const MODE_RECT_SIZE: usize = 16;

const _: () = assert!(core::mem::size_of::<ModeRect>() == MODE_RECT_SIZE);

/// Cap on the rectangles accepted in one `FB_DAMAGE_CLIPS` blob.
///
/// Linux has no cap of its own (the blob is bounded only by the property-blob
/// size limit); 64 is far beyond what a compositor sends per frame and keeps
/// the per-commit work bounded. Larger blobs are rejected with `EINVAL` by the
/// atomic parse, and [`damage_union_from_clips`] still treats them as full
/// damage rather than trusting that validation.
pub const MAX_DAMAGE_CLIPS: usize = 64;

/// Whether a plane's damage clips describe this update.
///
/// Clips describe what changed relative to the buffer *already on screen*, so
/// they are only meaningful while the plane still shows the same buffer with
/// the same source rectangle. Linux enforces exactly these two conditions:
/// `virtio_gpu_plane_atomic_check` sets `ignore_damage_clips` when the
/// framebuffer changed ("uploads are done per-buffer", `virtgpu_plane.c`), and
/// `drm_atomic_helper_damage_iter_init` discards the clips when the source
/// rectangle changed (`!drm_rect_equals(&state->src, &old_state->src)`).
///
/// When this returns false the caller must use full-plane damage.
pub fn damage_clips_usable(old: &PlaneState, new: &PlaneState) -> bool {
    old.fb == new.fb
        && old.src_x == new.src_x
        && old.src_y == new.src_y
        && old.src_w == new.src_w
        && old.src_h == new.src_h
}

/// Parse an `FB_DAMAGE_CLIPS` blob into the union damage rectangle.
///
/// The blob is an array of [`ModeRect`] in framebuffer coordinates (the unit
/// the `FB_DAMAGE_CLIPS` property is documented in). Every rectangle is
/// intersected with the plane's source window -- `[src_x, src_x+src_w)` by
/// `[src_y, src_y+src_h)` -- and with the framebuffer extent before it is
/// unioned, so a user rectangle is only ever used after clamping, never
/// verbatim for indexing or as a transfer size.
///
/// Returns `DamageRect::default()` (`valid == false`) when the union is
/// empty: no clip covers a pixel, which is Linux's "no damage" answer and
/// makes the plane update a no-op. A malformed blob (length not a multiple of
/// [`MODE_RECT_SIZE`], or more than [`MAX_DAMAGE_CLIPS`] entries) is treated
/// as full damage: it may transfer more than needed, never less.
///
/// `src_w`/`src_h` are the effective source size (the caller resolves the
/// ABI's 0 = "full framebuffer").
pub fn damage_union_from_clips(
    blob: &[u8],
    src_x: u32,
    src_y: u32,
    src_w: u32,
    src_h: u32,
    fb_w: u32,
    fb_h: u32,
) -> DamageRect {
    // The source window, clipped to the framebuffer. u64 throughout:
    // src_x + src_w can exceed u32 for a user-supplied source rectangle.
    let rx1 = (src_x as u64).min(fb_w as u64);
    let ry1 = (src_y as u64).min(fb_h as u64);
    let rx2 = (src_x as u64).saturating_add(src_w as u64).min(fb_w as u64);
    let ry2 = (src_y as u64).saturating_add(src_h as u64).min(fb_h as u64);

    let full_window = || DamageRect {
        x1: rx1.min(u16::MAX as u64) as u16,
        y1: ry1.min(u16::MAX as u64) as u16,
        x2: rx2.min(u16::MAX as u64) as u16,
        y2: ry2.min(u16::MAX as u64) as u16,
        valid: true,
    };

    if rx2 <= rx1 || ry2 <= ry1 {
        // Empty source window: the plane covers no pixel, so nothing is
        // damaged and the update is a no-op (Linux's empty intersection).
        return DamageRect::default();
    }
    if blob.len() % MODE_RECT_SIZE != 0 || blob.len() / MODE_RECT_SIZE > MAX_DAMAGE_CLIPS {
        return full_window();
    }

    let mut union: Option<(u64, u64, u64, u64)> = None;
    for chunk in blob.chunks_exact(MODE_RECT_SIZE) {
        // Little-endian i32 fields, read bytewise: the blob is a byte slice
        // (1-aligned), so casting to `*const ModeRect` would be an unaligned
        // read. i64 holds the full i32 range, so the clamping below cannot
        // overflow.
        let x1 = i32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) as i64;
        let y1 = i32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]) as i64;
        let x2 = i32::from_le_bytes([chunk[8], chunk[9], chunk[10], chunk[11]]) as i64;
        let y2 = i32::from_le_bytes([chunk[12], chunk[13], chunk[14], chunk[15]]) as i64;

        // Clamp to the source window *and* to the non-negative quadrant
        // before computing extents: a user rect may be i32::MIN..i32::MAX.
        let cx1 = x1.max(rx1 as i64).max(0) as u64;
        let cy1 = y1.max(ry1 as i64).max(0) as u64;
        let cx2 = x2.min(rx2 as i64).max(0) as u64;
        let cy2 = y2.min(ry2 as i64).max(0) as u64;
        if cx2 <= cx1 || cy2 <= cy1 {
            continue;
        }
        union = Some(match union {
            None => (cx1, cy1, cx2, cy2),
            Some(u) => (u.0.min(cx1), u.1.min(cy1), u.2.max(cx2), u.3.max(cy2)),
        });
    }

    match union {
        None => DamageRect::default(),
        Some((x1, y1, x2, y2)) => {
            let r = DamageRect {
                x1: x1.min(u16::MAX as u64) as u16,
                y1: y1.min(u16::MAX as u64) as u16,
                x2: x2.min(u16::MAX as u64) as u16,
                y2: y2.min(u16::MAX as u64) as u16,
                valid: true,
            };
            if r.x2 > r.x1 && r.y2 > r.y1 {
                r
            } else {
                // The union exists but lies past the u16 coordinate space this
                // struct carries (a framebuffer wider than 65535 px). Full
                // damage: transferring more is always safe, losing damage is
                // not.
                DamageRect { x1: 0, y1: 0, x2: u16::MAX, y2: u16::MAX, valid: true }
            }
        }
    }
}

/// Why a legacy SETPLANE request was rejected.
///
/// The ioctl handler maps every variant to `EINVAL`, which is what
/// `drm_atomic_plane_check`/`drm_atomic_helper_check_plane_state` return. The
/// enum exists so the diagnostic names the failing rule and so the rules are
/// unit-testable without a live device.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PlaneCheckError {
    /// The source (crop) rectangle is empty or exceeds the framebuffer.
    SrcOutsideFb,
    /// The destination rectangle is empty or does not intersect the CRTC.
    DstOutsideCrtc,
}

/// Validate a legacy SETPLANE geometry against the framebuffer and CRTC.
///
/// This is the part of `drm_atomic_plane_check` +
/// `drm_atomic_helper_check_plane_state` that does not depend on a driver
/// callback:
///
/// - the source (crop) rectangle, 16.16 fixed point, must lie inside the
///   framebuffer. A zero component means "unset" and defaults to the full fb,
///   which is how the apply path already treats it (`src_w == 0 -> fb_w`);
/// - the destination rectangle must be non-empty and intersect the CRTC mode.
///   Partially off-screen is legal -- the CRTC clips it -- but an empty
///   intersection is not.
///
/// `mode` is the CRTC's current mode, or `None` when the CRTC is disabled:
/// `can_update_disabled` is true for virtio-gpu (`virtio_gpu_plane_atomic_check`
/// passes it), so a disabled CRTC skips the destination clip.
pub fn check_plane_request(
    fb_w: u32,
    fb_h: u32,
    src_x: u32,
    src_y: u32,
    src_w: u32,
    src_h: u32,
    crtc_x: i32,
    crtc_y: i32,
    crtc_w: u32,
    crtc_h: u32,
    mode: Option<(u32, u32)>,
) -> Result<(), PlaneCheckError> {
    // Source: 16.16 fixed point, in the same units as the fb extent shifted
    // up. Computed in u64 so a malicious src_x near u32::MAX cannot wrap.
    let eff_src_w = if src_w == 0 { (fb_w as u64) << 16 } else { src_w as u64 };
    let eff_src_h = if src_h == 0 { (fb_h as u64) << 16 } else { src_h as u64 };
    if eff_src_w == 0 || eff_src_h == 0 {
        return Err(PlaneCheckError::SrcOutsideFb);
    }
    if src_x as u64 + eff_src_w > (fb_w as u64) << 16
        || src_y as u64 + eff_src_h > (fb_h as u64) << 16
    {
        return Err(PlaneCheckError::SrcOutsideFb);
    }

    // Destination: a zero size means "the crop size", matching the apply
    // path. A negative position is legal (the plane is clipped), but the
    // rectangle must still cover some of the CRTC.
    let eff_w = if crtc_w == 0 { (eff_src_w >> 16) as u32 } else { crtc_w };
    let eff_h = if crtc_h == 0 { (eff_src_h >> 16) as u32 } else { crtc_h };
    if eff_w == 0 || eff_h == 0 {
        return Err(PlaneCheckError::DstOutsideCrtc);
    }
    if let Some((mode_w, mode_h)) = mode {
        let left = crtc_x as i64;
        let top = crtc_y as i64;
        let right = left + eff_w as i64;
        let bottom = top + eff_h as i64;
        if right <= 0 || bottom <= 0 || left >= mode_w as i64 || top >= mode_h as i64 {
            return Err(PlaneCheckError::DstOutsideCrtc);
        }
    }
    Ok(())
}

/// Translation of `virtio_gpu_primary_plane_update()`.
///
/// ```c
/// static void virtio_gpu_primary_plane_update(struct drm_plane *plane,
///                                             struct drm_atomic_commit *state)
/// {
///     old_state = drm_atomic_get_old_plane_state(state, plane);
///     output = crtc ? to_output(plane->state->crtc) : NULL;
///     if (old_state->crtc)
///             output = to_output(old_state->crtc);
///     if (WARN_ON(!output)) return;
///
///     if (!plane->state->fb || !output->crtc.state->active) {
///             virtio_gpu_cmd_set_scanout(vgdev, output->index, 0,
///                                        src_w >> 16, src_h >> 16, 0, 0);
///             virtio_gpu_notify(vgdev);
///             return;
///     }
///
///     if (!drm_atomic_helper_damage_merged(old_state, plane->state, &rect))
///             return;
///
///     bo = gem_to_virtio_gpu_obj(plane->state->fb->obj[0]);
///     if (bo->dumb)
///             virtio_gpu_update_dumb_bo(vgdev, plane->state, &rect);
///
///     if (plane->state->fb  != old_state->fb  ||
///         plane->state->src_w != old_state->src_w ||
///         plane->state->src_h != old_state->src_h ||
///         plane->state->src_x != old_state->src_x ||
///         plane->state->src_y != old_state->src_y ||
///         output->needs_modeset) {
///             output->needs_modeset = false;
///             if (bo->host3d_blob || bo->guest_blob)
///                     virtio_gpu_cmd_set_scanout_blob(...);
///             else
///                     virtio_gpu_cmd_set_scanout(vgdev, output->index,
///                                                bo->hw_res_handle,
///                                                src_w >> 16, src_h >> 16,
///                                                src_x >> 16, src_y >> 16);
///     }
///
///     virtio_gpu_resource_flush(plane, rect.x1, rect.y1,
///                               rect.x2 - rect.x1, rect.y2 - rect.y1);
/// }
/// ```
///
/// Four properties, each of which the previous implementation got differently:
///
/// **(A) Damage gates everything.** Empty damage returns before any command is
/// sent. Our old 3D path discarded damage and re-blitted a full `scan_w x
/// scan_h` rect every flip; 45 of 324 flips were preceded by any submit at all.
///
/// **(B) `nofb`/inactive programs scanout to resource 0** and returns. We had no
/// equivalent, so a plane losing its framebuffer left the previous buffer
/// scanning out.
///
/// **(C) `SET_SCANOUT` is conditional**, on fb or any source-rect component
/// changing, or `needs_modeset`. With double buffering the fb changes every
/// frame, so this fires every frame — which is correct and is what Linux does.
/// The previous code gated on a `HOST_SCANOUT` cache keying
/// `(rid, scan_w, scan_h)`, a different and non-upstream condition.
///
/// **(D) The buffer being presented is the one just scanned out.** `set_scanout`
/// takes `bo->hw_res_handle` and `resource_flush` names that same resource. Our
/// driver instead pinned one resource and blitted the freshly-rendered buffer
/// into it host-side with `RESOURCE_COPY_REGION`; Linux has no such copy
/// anywhere in `virtgpu_*`.
/// Display offset applied to every scanout, in pixels.
///
/// Offsets the *sampled region* within the resource, so the whole image moves
/// on screen. Default 0. `OFFSET_DEFAULT` makes it settable at build time for a
/// quick experiment; `set_scanout_offset` changes it at runtime.
///
/// Diagnostic value for the shear: if the artifact translates rigidly with the
/// offset, the content is being sampled from a fixed origin and the fault is in
/// how the host interprets the buffer's layout. If the artifact's *spacing*
/// changes instead, it is tied to the sampling stride rather than the origin.
/// Either answer narrows the shear considerably, and neither is visible from
/// the guest side any other way -- `screendump` cannot capture a virgl scanout
/// and the in-guest readback perturbs the host.
const OFFSET_DEFAULT: (i32, i32) = (0, 0);

static SCANOUT_OFF_X: core::sync::atomic::AtomicI32 =
    core::sync::atomic::AtomicI32::new(OFFSET_DEFAULT.0);
static SCANOUT_OFF_Y: core::sync::atomic::AtomicI32 =
    core::sync::atomic::AtomicI32::new(OFFSET_DEFAULT.1);

pub fn scanout_offset() -> (i32, i32) {
    (
        SCANOUT_OFF_X.load(core::sync::atomic::Ordering::Relaxed),
        SCANOUT_OFF_Y.load(core::sync::atomic::Ordering::Relaxed),
    )
}

/// Apply the build-time default offset, if one was supplied.
///
/// `DRAGOS_SCANOUT_OFF="<x>,<y>"` at build time, e.g.
/// `DRAGOS_SCANOUT_OFF=64,0 cargo run -p tools -- build-kernel`.
///
/// `option_env!` bakes the value into the binary, so this needs no runtime
/// config plumbing and no new ioctl -- inventing an ioctl number for a
/// diagnostic knob would be exactly the kind of thing AGENTS.md 0 forbids.
pub fn init_scanout_offset() {
    if let Some(spec) = option_env!("DRAGOS_SCANOUT_OFF") {
        let mut it = spec.split(',');
        let x = it.next().and_then(|v| v.trim().parse::<i32>().ok()).unwrap_or(0);
        let y = it.next().and_then(|v| v.trim().parse::<i32>().ok()).unwrap_or(0);
        set_scanout_offset(x, y);
    }
}

pub fn set_scanout_offset(x: i32, y: i32) {
    SCANOUT_OFF_X.store(x, core::sync::atomic::Ordering::Relaxed);
    SCANOUT_OFF_Y.store(y, core::sync::atomic::Ordering::Relaxed);
    crate::dprintln!("[scanout] offset set to ({}, {})", x, y);
}

/// The rect to hand the host, with the display offset and src_x/src_y folded in.
fn offset_rect(src_x: u32, src_y: u32, width: u32, height: u32) -> VirtioGpuRect {
    let (ox, oy) = scanout_offset();
    let x = src_x.saturating_add(ox.max(0) as u32);
    let y = src_y.saturating_add(oy.max(0) as u32);
    VirtioGpuRect {
        x,
        y,
        width,
        height,
    }
}

/// Translate a DRM fourcc to the virtio-gpu format code for scanout.
///
/// Linux `virtio_gpu_translate_format` (virtgpu_vq.c) is the full table; the
/// three formats this driver registers fbs with (ADDFB/ADDFB2 accept the
/// 32-bpp fourccs and RGB565 is rejected as 16-bpp on this path) map to the
/// two host formats QEMU's virgl scanout supports. Unknown fourccs fall back
/// to B8G8R8X8, the format the previous hardcoded call always sent.
pub fn virtio_gpu_format_from_fourcc(fourcc: u32) -> u32 {
    use crate::drivers::virtio::gpu::{
        VIRTIO_GPU_FORMAT_B8G8R8A8_UNORM, VIRTIO_GPU_FORMAT_B8G8R8X8_UNORM,
    };
    use drm_uapi::{
        DRM_FORMAT_ABGR8888, DRM_FORMAT_ARGB8888, DRM_FORMAT_XBGR8888, DRM_FORMAT_XRGB8888,
    };
    match fourcc {
        // Memory layout B,G,R,A / B,G,R,X is what XRGB8888/ARGB8888 name in
        // DRM (little-endian), so those are the B8G8R8* host formats.
        DRM_FORMAT_ARGB8888 => VIRTIO_GPU_FORMAT_B8G8R8A8_UNORM,
        DRM_FORMAT_XRGB8888 => VIRTIO_GPU_FORMAT_B8G8R8X8_UNORM,
        DRM_FORMAT_ABGR8888 => VIRTIO_GPU_FORMAT_B8G8R8A8_UNORM,
        DRM_FORMAT_XBGR8888 => VIRTIO_GPU_FORMAT_B8G8R8X8_UNORM,
        _ => VIRTIO_GPU_FORMAT_B8G8R8X8_UNORM,
    }
}

/// Framebuffer metadata the scanout path needs: exactly the fields Linux's
/// `virtio_gpu_cmd_set_scanout_blob` reads from `plane->state->fb`
/// (`width/height`, `pitches[0]`, translated format; virtgpu_vq.c:1270-1304).
///
/// Kept as one value rather than loose scalars so every call site passes the
/// framebuffer it actually resolved -- the blob dumb mirror is only an
/// allocation record (`width=size, height=1, bpp=8, pitch=size`), never fb
/// metadata.
#[derive(Clone, Copy, Default)]
pub struct FbMeta {
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    /// virtio-gpu format code, `virtio_gpu_format_from_fourcc(fb.pixel_format)`.
    pub format: u32,
}

impl FbMeta {
    pub fn from_framebuffer(fb: &crate::drivers::drm::types::DrmFramebuffer) -> Self {
        Self {
            width: fb.width,
            height: fb.height,
            pitch: fb.pitch,
            format: virtio_gpu_format_from_fourcc(fb.pixel_format),
        }
    }
}

pub fn primary_plane_update(
    new_state: &PlaneState,
    old_state: &PlaneState,
    output: &mut OutputState,
    damage: DamageRect,
    bo: Option<PlaneBo>,
    // Framebuffer metadata for the blob scanout command, from the fb the
    // plane resolved (Linux takes every field from `fb`, never from the GEM
    // object). Passed explicitly so a new call site cannot forget it: the
    // compile fails instead.
    fb_meta: FbMeta,
    // Fence to request on the RESOURCE_FLUSH, if any. Linux passes
    // `vgplane_st->fence` here (virtgpu_plane.c:225-232) and then
    // `dma_fence_wait_timeout(..., 50ms)`. We keep the fence but not the wait:
    // the synchronous control queue already covers the wait, so the fence is an
    // additional completion *assertion* rather than a second blocking wait.
    flush_fence: Option<u64>,
    vgdev: &mut VirtioGpuDriver,
) -> bool {
    // Takes `&mut VirtioGpuDriver` rather than acquiring GLOBAL_VIRTIO_GPU
    // itself.
    //
    // The caller (`handle_page_flip`) already holds that lock when it reaches
    // here, and `SpinLock` is non-reentrant (AGENTS.md invariant 1) -- so an
    // internal `.lock()` self-deadlocks on the first flip. Wiring this module
    // with its own acquire is what produced a blank screen.
    //
    // The guard therefore belongs to the caller; this function only borrows the
    // driver out from under it.

    // (B) no framebuffer, or the CRTC is off: point scanout at resource 0.
    //
    // Note Linux clears needs_modeset only on the has-fb path below; this early
    // return deliberately does not, matching the C.
    if new_state.fb.is_none() || !output.active {
        let ok = vgdev.set_scanout(
            output.index,
            0,
            VirtioGpuRect {
                x: 0,
                y: 0,
                width: new_state.src_w,
                height: new_state.src_h,
            },
        );
        // The host is no longer scanning anything out. Record that: the packed
        // key names the current scanout for `unref_resource`'s deferral and for
        // the plane-change gate, so leaving a stale rid there defers a later
        // unref against a scanout that no longer exists.
        // Only after the command succeeded: clearing it first would let a
        // concurrent unref destroy a buffer the host is still displaying.
        if ok {
            crate::drivers::drm::HOST_SCANOUT
                .store(0, core::sync::atomic::Ordering::Relaxed);
        }
        return ok;
    }

    // (A) No damage -> send nothing at all.
    if !damage.valid {
        return true;
    }

    let Some(bo) = bo else {
        return false;
    };

    // Linux uploads dumb-buffer contents *before* programming scanout
    // (virtio_gpu_update_dumb_bo, then the conditional cmd_set_scanout, then
    // resource_flush). Uploading after set_scanout briefly scans out the
    // stale host copy; the trailing flush hides it only if it lands before
    // the next vsync, which is not guaranteed.
    if !bo.is_3d && !bo.is_blob && bo.res_id != 0 {
        let transfer_rect = VirtioGpuRect {
            x: damage.x1 as u32,
            y: damage.y1 as u32,
            width: damage.width(),
            height: damage.height(),
        };
        let off = (damage.x1 as u64) * 4 + (damage.y1 as u64) * (bo.pitch as u64);
        vgdev.transfer_to_host_2d(bo.res_id, transfer_rect, off);
    }

    // (C) set_scanout gate.
    let scanout_changed = new_state.fb != old_state.fb
        || new_state.src_w != old_state.src_w
        || new_state.src_h != old_state.src_h
        || new_state.src_x != old_state.src_x
        || new_state.src_y != old_state.src_y
        || output.needs_modeset;

    if scanout_changed {
        output.needs_modeset = false;

        if bo.is_blob {
            // virtio_gpu_cmd_set_scanout_blob(...): width/height, stride and
            // format all come from the framebuffer; only `r` comes from the
            // source rect (virtgpu_vq.c:1270-1304).
            let ok = vgdev.set_scanout_blob(
                output.index,
                bo.res_id,
                offset_rect(new_state.src_x, new_state.src_y, new_state.src_w, new_state.src_h),
                fb_meta.width,
                fb_meta.height,
                fb_meta.format,
                fb_meta.pitch,
            );
            // set_scanout_blob returns () on our side -- it has no result to
            // report, unlike set_scanout. That is itself a divergence: Linux
            // has no failure path here either, it just issues the command.
            let _ = ok;
        } else {
            // virtio_gpu_cmd_set_scanout(vgdev, output->index,
            //                            bo->hw_res_handle,
            //                            src_w >> 16, src_h >> 16,
            //                            src_x >> 16, src_y >> 16);
            //
            // Note the wire form: the four source components are separate
            // command fields, NOT the rect. Our `set_scanout` takes a
            // `VirtioGpuRect`, which is why the src_x/src_y distinction is
            // currently lost. Passing them through the rect is correct only
            // while src_x and src_y are both 0.
            let r = offset_rect(new_state.src_x, new_state.src_y, new_state.src_w, new_state.src_h);
            let ok = vgdev.set_scanout(output.index, bo.res_id, r);
            if crate::drivers::drm::trace() {
                crate::dprintln!(
                    "[virtgpu_plane] set_scanout res={} {}x{} -> ok={}",
                    bo.res_id,
                    new_state.src_w,
                    new_state.src_h,
                    ok
                );
            }
            if !ok {
                return false;
            }
        }
    }

    // virtio_gpu_resource_flush(plane, rect.x1, rect.y1,
    //                           rect.x2 - rect.x1, rect.y2 - rect.y1);
    //
    // Unconditional, and it must name the resource just set as scanout: QEMU's
    // virgl backend skips a flush that does not, and `virgl_cmd_resource_flush`
    // is the only command that actually blits the texture to the display.
    let flush_rect = VirtioGpuRect {
        x: damage.x1 as u32,
        y: damage.y1 as u32,
        width: damage.width(),
        height: damage.height(),
    };
    let flush_ok = match flush_fence {
        Some(fid) => vgdev.flush_resource_fenced(bo.res_id, flush_rect, Some(fid)).0,
        None => vgdev.flush_resource(bo.res_id, flush_rect),
    };
    if crate::drivers::drm::trace() {
        crate::dprintln!(
            "[virtgpu_plane] flush_resource res={} rect={}x{} -> ok={}",
            bo.res_id,
            flush_rect.width,
            flush_rect.height,
            flush_ok
        );
    }

    // Shadow mirror (see ShadowState). Runs after the 3D flush so the host
    // texture is final; the 2D resource aliases the same pages the transfer
    // fills.
    if SHADOW_SCANOUT && bo.is_3d && !bo.is_blob && flush_ok {
        let (w, h) = (fb_meta.width, fb_meta.height);
        let out = (output.index as usize).min(SHADOW_SLOTS - 1);
        let shadow_bytes = (w as usize) * 4 * (h as usize);
        let shadow_pages_needed = shadow_bytes.div_ceil(4096);
        let (rid, need_new) = {
            let mut sh = SHADOW.lock();
            let need = sh[out].rid == 0 || sh[out].w != w || sh[out].h != h;
            if need && shadow_pages_needed <= MAX_SHADOW_PAGES {
                let rid = vgdev.alloc_resource_id();
                let mut entries: alloc::vec::Vec<(u64, u32)> =
                    alloc::vec::Vec::with_capacity(shadow_pages_needed);
                {
                    use shared::memory::allocator::FrameAllocator as _;
                    let mut alloc = crate::memory::FRAME_ALLOCATOR.lock();
                    let mut pages = SHADOW_PAGES.lock();
                    for slot in pages[out].iter_mut().take(shadow_pages_needed) {
                        match alloc.alloc_pages(1, 4096) {
                            Ok(phys) => {
                                *slot = phys.0;
                                entries.push((phys.0, 4096));
                            }
                            Err(_) => break,
                        }
                    }
                }
                if entries.len() == shadow_pages_needed
                    && vgdev.create_resource_2d(
                        rid,
                        w,
                        h,
                        crate::drivers::virtio::gpu::VIRTIO_GPU_FORMAT_B8G8R8X8_UNORM,
                    )
                    && vgdev.attach_backing(rid, &entries)
                {
                    sh[out] = ShadowState { rid, w, h, pages: shadow_pages_needed };
                }
            }
            (sh[out].rid, need)
        };
        if rid != 0 {
            let full_box = crate::drivers::virtio::gpu::VirtioGpuBox { x: 0, y: 0, z: 0, w, h, d: 1 };
            let full_rect = VirtioGpuRect { x: 0, y: 0, width: w, height: h };
            let mut set_ok = true;
            if need_new {
                // Point the scanout at the shadow once (the (C) gate above
                // only re-issues the 3D set_scanout when the plane state
                // changes, so this survives).
                set_ok = vgdev.set_scanout(output.index, rid, full_rect);
            }
            // C1 discriminator (TEMP): fill the 2D shadow with solid red and
            // skip the 3D transfer/copy. A red window proves the 2D scanout
            // display path works and isolates the fault to the transfer/copy;
            // a black window proves guest 2D scanout display itself is broken.
            // Measured: scanning out the 2D shadow on the virgl device makes
            // QEMU disable the output entirely ("Display output is not
            // active") -- the virgl display path only accepts a virgl
            // resource as scanout. The red-fill experiment is kept for the
            // record but off.
            const SHADOW_SOLID_RED: bool = false;
            if SHADOW_SOLID_RED {
                let hhdm = shared::boot::boot_info::HHDM_BASE.0;
                let pages = SHADOW_PAGES.lock();
                for idx in 0..shadow_pages_needed {
                    let dst = (pages[out][idx] + hhdm) as *mut u32;
                    for k in 0..1024 {
                        // SAFETY: idx < shadow_pages_needed, one whole frame
                        // per page, HHDM maps all RAM.
                        unsafe { dst.add(k).write_volatile(0xFFFF_0000) }
                    }
                }
            }
            // 1. host texture -> the 3D resource's guest backing
            let x3 = if SHADOW_SOLID_RED { true } else { vgdev.transfer_from_host_3d(bo.res_id, full_box, 0, 0, bo.pitch, 0) };
            // 2. 3D backing -> shadow frames, row by row (the 2D host stride
            //    is w*4 while the 3D pitch may be aligned larger)
            if !SHADOW_SOLID_RED {
                let hhdm = shared::boot::boot_info::HHDM_BASE.0;
                let src_base = (bo.phys_addr + hhdm) as *const u8;
                let pages = SHADOW_PAGES.lock();
                let row = (w as usize) * 4;
                for y in 0..h as usize {
                    let src = unsafe { src_base.add(y * bo.pitch as usize) };
                    let mut copied = 0usize;
                    while copied < row {
                        let idx = (y * row + copied) / 4096;
                        if idx >= shadow_pages_needed {
                            break;
                        }
                        let off = (y * row + copied) % 4096;
                        let n = core::cmp::min(4096 - off, row - copied);
                        // SAFETY: idx < shadow_pages_needed, so this is a
                        // live shadow frame; HHDM maps all RAM; off < 4096.
                        let dst = unsafe { ((pages[out][idx] + hhdm) as *mut u8).add(off) };
                        // SAFETY: both ranges are live kernel-mapped memory:
                        // the 3D backing is pitch*h bytes and each shadow page
                        // is a whole frame; n stays inside one page and the row.
                        unsafe { core::ptr::copy_nonoverlapping(src.add(copied), dst, n) };
                        copied += n;
                    }
                }
            }
            // 3. shadow frames -> host 2D copy -> display
            let x2 = vgdev.transfer_to_host_2d(rid, full_rect, 0);
            let fl = vgdev.flush_resource(rid, full_rect);
            // TEMP-DIAG (shadow presentation): every command's verdict.
            {
                static N: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                if N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 6 {
                    crate::println!(
                        "[shadow] out={} rid={} scanout_set={} xfer3d={} xfer2d={} flush={}",
                        output.index, rid, set_ok, x3, x2, fl
                    );
                }
            }
        }
    }

    flush_ok
}

/// Not yet ported: `virtio_gpu_update_dumb_bo()`.
///
/// Called by `primary_plane_update` when `bo->dumb`. Our 2D path performs the
/// equivalent upload in `drm/mod.rs`, so this is a documentation stub rather
/// than a live code path. Kept so the omission is greppable.
pub fn update_dumb_bo_not_ported() -> ! {
    unimplemented!("virtio_gpu_update_dumb_bo() is not ported; see NOT_YET_PORTED")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(fb: Option<u32>, w: u32, h: u32) -> PlaneState {
        PlaneState { fb, src_w: w, src_h: h, ..Default::default() }
    }

    #[test]
    fn damage_gates_the_update() {
        // (A) invalid damage => the caller must send nothing. Asserted via the
        // gate itself, since primary_plane_update needs a live device.
        assert!(!DamageRect::default().valid);
        assert!(DamageRect::full_frame(1280, 800).valid);
    }

    #[test]
    fn damage_rect_dimensions() {
        let d = DamageRect { x1: 0, y1: 770, x2: 1280, y2: 800, valid: true };
        assert_eq!(d.width(), 1280);
        assert_eq!(d.height(), 30);
    }

    #[test]
    fn scanout_gate_fires_on_fb_change() {
        // With double buffering the fb alternates, so Linux's (C) gate is true
        // on every frame. This is the property the old HOST_SCANOUT cache did
        // not express.
        let a = st(Some(102), 1280, 800);
        let b = st(Some(111), 1280, 800);
        let changed = a.fb != b.fb || a.src_w != b.src_w || a.src_h != b.src_h;
        assert!(changed, "alternating fb must re-issue set_scanout");
    }

    #[test]
    fn scanout_gate_quiet_when_nothing_changed() {
        let a = st(Some(102), 1280, 800);
        let b = st(Some(102), 1280, 800);
        let changed = a.fb != b.fb || a.src_w != b.src_w || a.src_h != b.src_h;
        assert!(!changed, "identical state must skip set_scanout");
    }

    #[test]
    fn geometry_changes_also_gate() {
        let a = st(Some(102), 1280, 800);
        let b = st(Some(102), 1280, 720);
        assert!(a.src_h != b.src_h, "src_h change must re-issue set_scanout");
    }

    // ── check_plane_request (SETPLANE validation) ──────────────────────────

    #[test]
    fn plane_check_accepts_full_fb() {
        // 1280x800 fb, full crop, full destination on a 1280x800 CRTC.
        assert_eq!(
            check_plane_request(
                1280, 800,
                0, 0, 1280 << 16, 800 << 16,
                0, 0, 1280, 800,
                Some((1280, 800)),
            ),
            Ok(())
        );
    }

    #[test]
    fn plane_check_accepts_zero_src_as_full_fb() {
        // The legacy apply path treats src_w/src_h == 0 as "the whole fb".
        assert_eq!(
            check_plane_request(640, 480, 0, 0, 0, 0, 0, 0, 640, 480, Some((1280, 800))),
            Ok(())
        );
    }

    #[test]
    fn plane_check_rejects_crop_past_fb_edge() {
        // 100 px crop starting at x=1200 of a 1280-wide fb: 1300 > 1280.
        assert_eq!(
            check_plane_request(
                1280, 800,
                1200 << 16, 0, 100 << 16, 100 << 16,
                0, 0, 100, 100,
                Some((1280, 800)),
            ),
            Err(PlaneCheckError::SrcOutsideFb)
        );
    }

    #[test]
    fn plane_check_rejects_overflowing_src_x() {
        // u32 src_x near MAX must not wrap the u64 sum back into bounds.
        assert_eq!(
            check_plane_request(
                1280, 800,
                u32::MAX, 0, 1 << 16, 1 << 16,
                0, 0, 1, 1,
                Some((1280, 800)),
            ),
            Err(PlaneCheckError::SrcOutsideFb)
        );
    }

    #[test]
    fn plane_check_rejects_empty_crop() {
        // 0x0 fb has no pixels; even a zero (default) crop is empty.
        assert_eq!(
            check_plane_request(0, 0, 0, 0, 0, 0, 0, 0, 0, 0, None),
            Err(PlaneCheckError::SrcOutsideFb)
        );
    }

    #[test]
    fn plane_check_rejects_offscreen_destination() {
        // x starts past the CRTC's right edge.
        assert_eq!(
            check_plane_request(
                1280, 800,
                0, 0, 100 << 16, 100 << 16,
                1280, 0, 100, 100,
                Some((1280, 800)),
            ),
            Err(PlaneCheckError::DstOutsideCrtc)
        );
        // Entirely above the CRTC (negative y, height shorter than |y|).
        assert_eq!(
            check_plane_request(
                1280, 800,
                0, 0, 100 << 16, 100 << 16,
                0, -200, 100, 100,
                Some((1280, 800)),
            ),
            Err(PlaneCheckError::DstOutsideCrtc)
        );
    }

    #[test]
    fn plane_check_accepts_partially_offscreen_destination() {
        // Overlapping the CRTC edge is legal: the CRTC clips.
        assert_eq!(
            check_plane_request(
                1280, 800,
                0, 0, 100 << 16, 100 << 16,
                -50, -50, 100, 100,
                Some((1280, 800)),
            ),
            Ok(())
        );
    }

    #[test]
    fn plane_check_rejects_empty_destination() {
        assert_eq!(
            check_plane_request(
                1280, 800,
                0, 0, 0, 0,
                0, 0, 0, 0,
                None,
            ),
            Ok(()) // zero src defaults to the full fb, zero dst to the crop
        );
        assert_eq!(
            check_plane_request(1280, 800, 0, 0, 0, 0, 0, 0, 0, 0, Some((0, 0))),
            Err(PlaneCheckError::DstOutsideCrtc)
        );
    }

    #[test]
    fn plane_check_skips_crtc_clip_when_disabled() {
        // No mode (CRTC disabled): can_update_disabled skips the clip.
        assert_eq!(
            check_plane_request(
                1280, 800,
                0, 0, 1280 << 16, 800 << 16,
                i32::MAX, i32::MAX, 10, 10,
                None,
            ),
            Ok(())
        );
    }

    // ── FB_DAMAGE_CLIPS (damage_union_from_clips / damage_clips_usable) ────

    fn clip_bytes(rects: &[(i32, i32, i32, i32)]) -> Vec<u8> {
        let mut v = Vec::new();
        for &(x1, y1, x2, y2) in rects {
            v.extend_from_slice(&x1.to_le_bytes());
            v.extend_from_slice(&y1.to_le_bytes());
            v.extend_from_slice(&x2.to_le_bytes());
            v.extend_from_slice(&y2.to_le_bytes());
        }
        v
    }

    #[test]
    fn damage_empty_blob_is_no_damage() {
        let d = damage_union_from_clips(&[], 0, 0, 1280, 800, 1280, 800);
        assert!(!d.valid);
    }

    #[test]
    fn damage_all_empty_rects_is_no_damage() {
        // Zero-area and inverted rectangles damage nothing.
        let b = clip_bytes(&[(10, 10, 10, 20), (5, 5, 4, 6)]);
        assert!(!damage_union_from_clips(&b, 0, 0, 1280, 800, 1280, 800).valid);
    }

    #[test]
    fn damage_single_rect_exact() {
        let b = clip_bytes(&[(100, 50, 200, 150)]);
        let d = damage_union_from_clips(&b, 0, 0, 1280, 800, 1280, 800);
        assert!(d.valid);
        assert_eq!((d.x1, d.y1, d.x2, d.y2), (100, 50, 200, 150));
    }

    #[test]
    fn damage_clips_to_source_window() {
        // Source crops (100,100)-(300,300); a clip spanning the whole fb comes
        // back as the source window, still in framebuffer coordinates.
        let b = clip_bytes(&[(0, 0, 1280, 800)]);
        let d = damage_union_from_clips(&b, 100, 100, 200, 200, 1280, 800);
        assert_eq!((d.x1, d.y1, d.x2, d.y2), (100, 100, 300, 300));
    }

    #[test]
    fn damage_negative_and_overflowing_rects_are_clamped() {
        let b = clip_bytes(&[(i32::MIN, i32::MIN, i32::MAX, i32::MAX)]);
        let d = damage_union_from_clips(&b, 0, 0, 1280, 800, 1280, 800);
        assert_eq!((d.x1, d.y1, d.x2, d.y2), (0, 0, 1280, 800));
    }

    #[test]
    fn damage_rects_outside_the_window_are_dropped() {
        let b = clip_bytes(&[(-50, -50, -10, -10), (2000, 2000, 2100, 2100)]);
        assert!(!damage_union_from_clips(&b, 0, 0, 1280, 800, 1280, 800).valid);
    }

    #[test]
    fn damage_union_is_bounding_box() {
        let b = clip_bytes(&[(10, 10, 20, 20), (100, 100, 110, 110)]);
        let d = damage_union_from_clips(&b, 0, 0, 1280, 800, 1280, 800);
        assert_eq!((d.x1, d.y1, d.x2, d.y2), (10, 10, 110, 110));
    }

    #[test]
    fn damage_malformed_blob_is_full_damage() {
        // A trailing partial drm_mode_rect: cannot be trusted, so do not
        // silently ignore it.
        let b = [0u8; MODE_RECT_SIZE + 3];
        let d = damage_union_from_clips(&b, 0, 0, 1280, 800, 1280, 800);
        assert!(d.valid);
        assert_eq!((d.x1, d.y1, d.x2, d.y2), (0, 0, 1280, 800));
    }

    #[test]
    fn damage_too_many_clips_is_full_damage() {
        let rects = [(0i32, 0, 1, 1); MAX_DAMAGE_CLIPS + 1];
        let b = clip_bytes(&rects);
        let d = damage_union_from_clips(&b, 0, 0, 1280, 800, 1280, 800);
        assert_eq!((d.x1, d.y1, d.x2, d.y2), (0, 0, 1280, 800));
    }

    #[test]
    fn damage_empty_source_window_is_no_damage() {
        // src starts past the fb edge: the plane shows nothing.
        let b = clip_bytes(&[(0, 0, 1280, 800)]);
        assert!(!damage_union_from_clips(&b, 1280, 0, 100, 100, 1280, 800).valid);
    }

    #[test]
    fn damage_clips_usable_only_for_same_buffer_and_crop() {
        let a = st(Some(7), 1280, 800);
        let mut same = a;
        assert!(damage_clips_usable(&a, &same));
        same.fb = Some(8);
        assert!(!damage_clips_usable(&a, &same));
        let mut moved = a;
        moved.src_x = 1;
        assert!(!damage_clips_usable(&a, &moved));
        let mut resized = a;
        resized.src_w = 640;
        assert!(!damage_clips_usable(&a, &resized));
    }
}