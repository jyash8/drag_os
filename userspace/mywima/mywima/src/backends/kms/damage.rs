// Damage wire protocol (matches kernel DIRTYFB in drm-uapi; Linux ABI shapes).
pub const DRM_IOCTL_MODE_GETCRTC: libc::c_ulong = 0xC06864A1;
pub const DRM_IOCTL_MODE_DIRTYFB: libc::c_ulong = 0xC01864B1;
pub const DRM_FB_DIRTY_FULL: u32 = 0x1;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmClipRect {
    pub x1: u16,
    pub y1: u16,
    pub x2: u16,
    pub y2: u16,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmFbDirtyCmd {
    pub fb_id: u32,
    pub flags: u32,
    pub color: u32,
    pub num_clips: u32,
    pub clips_ptr: u64,
}

/// DrmModeCrtc mirror for GETCRTC (106 bytes incl. mode; must match kernel).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CrtcReq {
    pub set_connectors_ptr: u64,
    pub count_connectors: u32,
    pub crtc_id: u32,
    pub fb_id: u32,
    pub x: u32,
    pub y: u32,
    pub gamma_size: u32,
    pub mode_valid: u32,
    pub mode: [u8; 70],
}

/// Send present damage for the next flip. Best-effort by design: any failure
/// falls back to a kernel full-frame transfer (today's behavior), so errors
/// are silent. `full` (damage unknown) sends the FULL flag to invalidate.
pub fn send_frame_damage(
    drm_fd: std::os::unix::io::RawFd,
    crtc_id: u32,
    full: bool,
    clips: &[DrmClipRect],
) {
    if !full && clips.is_empty() {
        return; // nothing changed that the kernel must transfer
    }
    debug_assert_eq!(std::mem::size_of::<CrtcReq>(), 106);
    let mut crtc = CrtcReq {
        set_connectors_ptr: 0,
        count_connectors: 0,
        crtc_id,
        fb_id: 0,
        x: 0,
        y: 0,
        gamma_size: 0,
        mode_valid: 0,
        mode: [0; 70],
    };
    let fb_id = unsafe {
        if libc::ioctl(drm_fd, DRM_IOCTL_MODE_GETCRTC, &mut crtc) < 0 {
            return;
        }
        crtc.fb_id
    };
    if fb_id == 0 {
        return;
    }
    let (flags, num, ptr) = if full {
        (DRM_FB_DIRTY_FULL, 0u32, 0u64)
    } else {
        (0u32, clips.len() as u32, clips.as_ptr() as u64)
    };
    let mut dirty = DrmFbDirtyCmd { fb_id, flags, color: 0, num_clips: num, clips_ptr: ptr };
    unsafe {
        libc::ioctl(drm_fd, DRM_IOCTL_MODE_DIRTYFB, &mut dirty);
    }
}
