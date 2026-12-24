//! Line-by-line translation of Linux `drivers/gpu/drm/virtio/virtgpu_gem.c`.
//!
//! Source: `/tmp/opencode/linuxfull/virtgpu_gem.c` (kernel master, 296 lines).
//!
//! ## Status: SPECIFICATION, with a one-real-divergence that is now resolved
//!
//! The file is mostly object-array plumbing (`virtio_gpu_array_*`, the
//! reservation-locking helpers). Those are listed in `NOT_YET_PORTED` because
//! they need a GEM-object lifetime model we do not have yet.
//!
//! `virtio_gpu_mode_dumb_create` is transcribed in full, because it is the only
//! place in the whole driver where a **pitch** is computed, and pitch is the
//! quantity the shear investigation kept coming back to.
//!
//! Our dumb-create path previously used a second arithmetic (`dumb_create_ours`)
//! that 64-byte-aligned the pitch and left the reported size unpage-aligned
//! (divergences G1/G2). Both are now resolved: `handle_create_dumb` calls
//! `dumb_create_upstream`, so pitch/size match `virtgpu_gem.c` exactly.

use alloc::vec::Vec;

/// Present in `virtgpu_gem.c` but not yet translated.
pub const NOT_YET_PORTED: &[&str] = &[
    "virtio_gpu_gem_create()",
    "virtio_gpu_gem_object_open() / virtio_gpu_gem_object_close()",
    "virtio_gpu_array_alloc() / _free() / _add_obj() / _lock_resv() / _unlock_resv()",
    "virtio_gpu_lock_one_resv_uninterruptible()",
    "virtio_gpu_array_add_fence()",
    "virtio_gpu_array_put_free() / _put_free_delayed() / _put_free_work()",
    "virtio_gpu_object_array",
];

/// `virtio_gpu_mode_dumb_create` (virtgpu_gem.c:61-100).
///
/// ```c
/// if (args->bpp != 32)
///         return -EINVAL;
///
/// pitch = args->width * 4;
/// args->size = pitch * args->height;
/// args->size = ALIGN(args->size, PAGE_SIZE);
///
/// params.format = virtio_gpu_translate_format(DRM_FORMAT_HOST_XRGB8888);
/// params.width  = args->width;
/// params.height = args->height;
/// params.size   = args->size;
/// params.dumb   = true;
///
/// if (vgdev->has_resource_blob && !vgdev->has_virgl_3d) {
///         params.blob_mem  = VIRTGPU_BLOB_MEM_GUEST;
///         params.blob_flags = VIRTGPU_BLOB_FLAG_USE_SHAREABLE;
///         params.blob = true;
/// }
///
/// ret = virtio_gpu_gem_create(file_priv, dev, &params, &gobj, &args->handle);
/// if (ret) goto fail;
///
/// args->pitch = pitch;
/// return ret;
/// ```
///
/// **Pitch — `width * 4`, with NO alignment.** This is the whole reason
/// this function is transcribed. Note also that alignment is applied to the
/// **total size**, not to the row pitch:
///
/// ```c
/// args->size = pitch * args->height;
/// args->size = ALIGN(args->size, PAGE_SIZE);
/// ```
///
/// So upstream's pitch is exactly `width * 4`, and the page alignment only
/// pads the allocation, never the rows.
///
/// This is the arithmetic `handle_create_dumb` now uses (we previously aligned
/// the pitch to 64 bytes — divergence G1, resolved; see `divergences`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct DumbCreateParams {
    pub width: u32,
    pub height: u32,
    pub bpp: u32,
    pub has_resource_blob: bool,
    pub has_virgl_3d: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct DumbCreateResult {
    /// `args->pitch` -- what the client is told, and what it will use.
    pub pitch: u32,
    /// `args->size` -- the allocation, page-aligned.
    pub size: u64,
    /// `params.blob` -- true when blob memory is requested.
    pub blob: bool,
}

/// Upstream's arithmetic, transcribed exactly.
pub fn dumb_create_upstream(p: DumbCreateParams) -> Result<DumbCreateResult, ()> {
    if p.bpp != 32 {
        return Err(());
    }
    // G1: no alignment on the pitch.
    let pitch = p.width * 4;
    let size = ((pitch as u64) * (p.height as u64) + PAGE_SIZE as u64 - 1)
        & !(PAGE_SIZE as u64 - 1);
    let blob = p.has_resource_blob && !p.has_virgl_3d;
    Ok(DumbCreateResult { pitch, size, blob })
}

/// Page size used for the `ALIGN(args->size, PAGE_SIZE)` above.
pub const PAGE_SIZE: u32 = 4096;

/// Divergences from `virtgpu_gem.c`.
pub mod divergences {
    /// G1/G2 formerly diverged (pitch 64-byte aligned; size unpage-aligned).
    ///
    /// Both are **resolved**: `handle_create_dumb` now uses
    /// `dumb_create_upstream` (pitch = `width*4`, size = `ALIGN(pitch*height,
    /// PAGE_SIZE)`), so there is no remaining behavioural difference on the
    /// dumb-create path. The divergence existed because we had a second
    /// `dumb_create_ours` (pitch aligned to 64, size left unaligned); at every
    /// realistic display width (a multiple of 16 px) the two produced the same
    /// pitch, so it was inert at our resolution, but it was a silent difference
    /// from the reference driver and could have confused a client reading back
    /// `args->pitch`/`args->size`. `dumb_create_ours` is deleted; the single
    /// authoritative arithmetic is upstream's.
    pub const G_PITCH_AND_SIZE_MATCH_UPSTREAM: &str =
        "dumb-create pitch/size now match virtgpu_gem.c exactly (width*4 / ALIGN PAGE_SIZE)";
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(width: u32) -> DumbCreateParams {
        DumbCreateParams {
            width,
            height: 800,
            bpp: 32,
            has_resource_blob: true,
            has_virgl_3d: true,
        }
    }

    #[test]
    fn upstream_pitch_is_exactly_width_times_four() {
        // G1: no alignment whatsoever.
        assert_eq!(dumb_create_upstream(p(1280)).unwrap().pitch, 5120);
        assert_eq!(dumb_create_upstream(p(100)).unwrap().pitch, 400);
        assert_eq!(dumb_create_upstream(p(1)).unwrap().pitch, 4);
    }

    #[test]
    fn upstream_size_is_page_aligned() {
        // G2
        let r = dumb_create_upstream(p(100)).unwrap();
        assert_eq!(r.size % PAGE_SIZE as u64, 0);
        assert_eq!(r.size, 320 * 1024); // 400*800 rounded up to 4096
    }

    #[test]
    fn non_32bpp_is_rejected() {
        for bpp in [0u32, 8, 16, 24, 64] {
            let mut q = p(1280);
            q.bpp = bpp;
            assert!(dumb_create_upstream(q).is_err(), "bpp={}", bpp);
        }
    }

    #[test]
    fn blob_requires_resource_blob_and_no_virgl() {
        // Upstream: `has_resource_blob && !has_virgl_3d`
        let mut q = p(1280);
        q.has_virgl_3d = false;
        assert!(dumb_create_upstream(q).unwrap().blob);
        q.has_resource_blob = false;
        assert!(!dumb_create_upstream(q).unwrap().blob);
        // We run with virgl, so dumb buffers are never blobs -- which is why
        // the 2D path transfers and flushes rather than using SET_SCANOUT_BLOB.
        q = p(1280);
        assert!(!dumb_create_upstream(q).unwrap().blob);
    }
}