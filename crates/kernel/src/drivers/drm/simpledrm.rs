//! simpledrm: DRM/KMS driver for the firmware linear framebuffer.
//!
//! Linux's simpledrm binds a DRM device to the EFI GOP (or SIMPLEFB) memory
//! region so a machine with no GPU driver still has a KMS device: one CRTC,
//! one primary plane and one connector, with the firmware's fixed mode and
//! pixel format, and a CPU copy for page flips. This is that driver for
//! DragOS.
//!
//! It registers **only when no VirtIO-GPU device exists** (the real GPU driver
//! is always preferred), and it reuses the shared DRM ioctl core in
//! `super::mod`: dumb buffers come from the frame allocator, `MAP_DUMB` +
//! `mmap` go through the generic DRM mmap path, and `PAGE_FLIP`/atomic commits
//! copy the dumb buffer into the firmware scanout and queue the usual
//! flip-complete events.
//!
//! The firmware framebuffer is a `PhysAddr` and is **never** dereferenced
//! directly: every access goes through the HHDM direct map (AGENTS §16.5).

use alloc::vec;
use drm_uapi::{
    DRM_CONNECTOR_TYPE_Unknown, DRM_FORMAT_ARGB8888, DRM_FORMAT_RGB565,
    DRM_FORMAT_XBGR8888, DRM_FORMAT_XRGB8888, DRM_MODE_ENCODER_NONE,
    DRM_PLANE_TYPE_PRIMARY,
};
use shared::boot::boot_info::FramebufferInfo;
use shared::memory::address::PhysAddr;

use super::kms;
use super::types::{
    DrmConnectorState, DrmCrtcState, DrmDevice, DrmDriver, DrmEncoderState,
    DrmModeResolution, DrmPlaneState, FirmwareFb,
};
use super::GLOBAL_DRM;
use crate::arch::sync::spinlock::SpinLock;

/// The firmware framebuffer captured at registration.
///
/// Kept separately from `graphics::FRAMEBUFFER_INFO` because the DRM modeset
/// path rewrites that global's width/height (`handle_set_crtc`); the GOP
/// geometry is a property of the firmware and cannot change with a DRM
/// mode, so the scanout copy must not follow those writes.
static FIRMWARE_FB: SpinLock<Option<FirmwareFb>> = SpinLock::named("FIRMWARE_FB", None);

/// Result of looking for a firmware framebuffer to drive.
pub enum ProbeResult {
    /// The GOP framebuffer exists and no GPU driver has claimed the card.
    Available(FramebufferInfo),
    /// A GPU driver is present; simpledrm must not shadow it.
    GpuPresent,
    /// Boot info carried no framebuffer.
    NoFramebuffer,
}

/// Probe for a firmware framebuffer that no GPU driver has claimed.
///
/// Returns `Available` only when VirtIO-GPU is absent: the GPU driver is
/// preferred and simpledrm must not shadow it. The other variants exist so
/// the caller can say *why* simpledrm did not register.
pub fn probe() -> ProbeResult {
    // Bind the guard in a scope: never hold GLOBAL_VIRTIO_GPU across the
    // framebuffer read or the caller's registration work (AGENTS §16.12).
    let gpu_present = { crate::drivers::virtio::gpu::GLOBAL_VIRTIO_GPU.lock().is_some() };
    if gpu_present {
        return ProbeResult::GpuPresent;
    }
    // SAFETY: FRAMEBUFFER_INFO is written once at boot by `Display::new`
    // before this runs; `FramebufferInfo` is Copy so this is a plain load of
    // a boot-time static (same contract as the other readers in mod.rs).
    match unsafe { crate::graphics::FRAMEBUFFER_INFO } {
        Some(info) => ProbeResult::Available(info),
        None => ProbeResult::NoFramebuffer,
    }
}

/// Build the simpledrm device model for `info` and install it as the DRM card.
///
/// Returns false if a GPU driver is present (simpledrm must never shadow it)
/// or the framebuffer geometry is unusable.
pub fn init(info: FramebufferInfo) -> bool {
    let gpu_present = { crate::drivers::virtio::gpu::GLOBAL_VIRTIO_GPU.lock().is_some() };
    if gpu_present {
        return false;
    }
    if info.width == 0 || info.height == 0 || info.stride == 0 || info.size == 0 {
        return false;
    }
    let fw = FirmwareFb::from_info(info);

    // The scanout writes pitch*height bytes. Boot info's size is the only
    // statement about how much memory the firmware actually gave us, so
    // refuse a geometry that would write past it -- this can only trip when
    // the bpp was a guess (see FirmwareFb::from_info).
    if (fw.pitch() as usize).saturating_mul(fw.height as usize) > info.size {
        crate::dprintln!(
            "[drm] simpledrm: refusing {}x{} stride={} {} {}-bpp: pitch*height exceeds size={}",
            fw.width,
            fw.height,
            fw.stride,
            super::types::fourcc_name(fw.fourcc),
            fw.bytes_per_pixel * 8,
            info.size
        );
        return false;
    }

    let dev = build_device(&fw);
    *GLOBAL_DRM.lock() = Some(dev);
    *FIRMWARE_FB.lock() = Some(fw);

    // No VirtIO-GPU exists (checked above), so this installs the GOP bridge.
    kms::init_kms_backend();

    crate::dprintln!(
        "[drm] simpledrm: registered firmware framebuffer card0 as \"Firmware framebuffer\": {}x{} stride={} pitch={} {} {}-bpp phys={:#x}",
        fw.width,
        fw.height,
        fw.stride,
        fw.pitch(),
        super::types::fourcc_name(fw.fourcc),
        fw.bytes_per_pixel * 8,
        fw.address.0
    );
    // The harness reads COM1, not debugcon (AGENTS §0a), so mirror the one
    // registration line to serial. Other display drivers print to serial
    // here too (virtgpu.rs:806, audio.rs:158).
    crate::println!(
        "[drm] simpledrm: registered {}x{} {} {}-bpp",
        fw.width,
        fw.height,
        super::types::fourcc_name(fw.fourcc),
        fw.bytes_per_pixel * 8
    );
    true
}

/// Build the simpledrm device model: one CRTC, one encoder, one connector and
/// one primary plane, all fixed to the firmware mode.
fn build_device(fw: &FirmwareFb) -> DrmDevice {
    let mut dev = DrmDevice::new();
    dev.driver = DrmDriver::SimpleDrm;

    let mode = DrmModeResolution {
        width: fw.width,
        height: fw.height,
        refresh_hz: 60,
        // Same rough pixel-clock estimate the rest of the DRM core uses.
        clock_khz: (fw.width as u64 * fw.height as u64 * 66 / 1000) as u32,
        preferred: true,
    };

    let crtc_id = dev.alloc_id();
    dev.crtcs.push(DrmCrtcState {
        id: crtc_id,
        connector_id: 0,
        encoder_id: 0,
        fb_id: 0,
        mode: Some(mode),
        mode_blob_id: 0,
        active: true,
        x: 0,
        y: 0,
    });

    // simple-pipe style encoder: no real signal converter behind the
    // firmware framebuffer, but DRM clients expect connector -> encoder ->
    // CRTC links to resolve.
    let encoder_id = dev.alloc_id();
    dev.encoders.push(DrmEncoderState {
        id: encoder_id,
        encoder_type: DRM_MODE_ENCODER_NONE,
        crtc_id,
        possible_crtcs: 1,
    });

    let connector_id = dev.alloc_id();
    dev.connectors.push(DrmConnectorState {
        id: connector_id,
        crtc_id,
        connected: true,
        // Linux's simpledrm uses DRM_MODE_CONNECTOR_Unknown; the UAPI has no
        // free-form connector name, so "Firmware framebuffer" lives in the
        // kernel log and documentation rather than in the connector object.
        connector_type: DRM_CONNECTOR_TYPE_Unknown,
        encoder_id,
        modes: vec![mode],
    });

    let plane_id = dev.alloc_id();
    dev.planes.push(DrmPlaneState {
        id: plane_id,
        crtc_id,
        fb_id: 0,
        crtc_x: 0,
        crtc_y: 0,
        crtc_w: fw.width,
        crtc_h: fw.height,
        src_x: 0,
        src_y: 0,
        src_w: fw.width << 16,
        src_h: fw.height << 16,
        possible_crtcs: 1,
        plane_type: DRM_PLANE_TYPE_PRIMARY,
        // Source formats the scanout copy understands. Dumb buffers are
        // 32-bpp BGRX in memory (`handle_create_dumb` only accepts bpp=32),
        // which is XRGB8888 or ARGB8888; the *destination* format is the
        // firmware framebuffer's and is converted by the blit below.
        formats: vec![DRM_FORMAT_XRGB8888, DRM_FORMAT_ARGB8888],
    });

    if let Some(crtc) = dev.crtcs.first_mut() {
        crtc.connector_id = connector_id;
        crtc.encoder_id = encoder_id;
    }
    dev
}

/// The firmware framebuffer in use: the geometry captured at simpledrm
/// registration when simpledrm owns the card, else the boot framebuffer
/// (VirtIO-GPU path, where the GOP blit is only a fallback for rid-less
/// dumb buffers).
fn firmware_fb() -> Option<FirmwareFb> {
    if let Some(fw) = *FIRMWARE_FB.lock() {
        return Some(fw);
    }
    // SAFETY: FRAMEBUFFER_INFO is written once at boot by `Display::new`;
    // this is the same read the previous blit did inline.
    unsafe { crate::graphics::FRAMEBUFFER_INFO }.map(FirmwareFb::from_info)
}

/// Copy a whole dumb buffer to the firmware scanout.
pub fn blit_dumb_to_gop(src_phys: PhysAddr, width: u32, height: u32, src_pitch: u32) -> bool {
    blit_dumb_rows_to_gop(src_phys, width, 0, height, src_pitch)
}

/// Copy rows `[y0, y1)` of a 32-bpp BGRX dumb buffer to the firmware scanout.
///
/// The source layout is fixed: `handle_create_dumb` accepts only 32 bpp and
/// DRM clients render XRGB8888/ARGB8888 into it (little-endian bytes B,G,R,X).
/// The firmware scanout may be 32-bpp XRGB8888/XBGR8888 or 16-bpp RGB565, so
/// the copy converts when the layouts differ and is a plain row memcpy for
/// the common BGRX case.
///
/// Returns false when there is no firmware framebuffer or the blit is empty,
/// so a caller can tell a real flip from a no-op.
pub fn blit_dumb_rows_to_gop(
    src_phys: PhysAddr,
    width: u32,
    y0: u32,
    y1: u32,
    src_pitch: u32,
) -> bool {
    let Some(fw) = firmware_fb() else {
        return false;
    };
    // Restoring the firmware framebuffer onto itself (the DRM-master exit
    // path hands the GOP address to the KMS backend): there is nothing to
    // copy, and `copy_nonoverlapping` with equal pointers would be UB.
    if src_phys.0 == fw.address.0 {
        return true;
    }
    let blit_w = width.min(fw.width) as usize;
    let y_lo = (y0 as usize).min(fw.height as usize);
    let y_hi = (y1 as usize).min(fw.height as usize).max(y_lo);
    if blit_w == 0 || y_hi == y_lo {
        return false;
    }
    let src_pitch = src_pitch as usize;
    if src_pitch < blit_w * 4 {
        return false;
    }
    let dst_pitch = fw.pitch() as usize;
    if dst_pitch < blit_w * fw.bytes_per_pixel as usize {
        return false;
    }
    // Bound the write by the framebuffer size the firmware reported. The
    // registration path already checks pitch*height against it, but the
    // VirtIO-GPU fallback path derives geometry from FRAMEBUFFER_INFO, which a
    // modeset can rewrite to a mode larger than the GOP.
    let last_byte = (y_hi - 1)
        .saturating_mul(dst_pitch)
        .saturating_add(blit_w * fw.bytes_per_pixel as usize);
    if last_byte > fw.size {
        return false;
    }

    // SAFETY: `src_phys` backs a live dumb buffer (every caller resolved it
    // through GLOBAL_DRM first) and `fw.address` is the firmware GOP range;
    // both are covered by the HHDM direct map installed at boot for all
    // physical memory and never torn down (AGENTS §16.5). The row/length
    // arithmetic above clamps the copy to the firmware framebuffer, and the
    // source pitch/length were validated against the dumb buffer's allocation
    // by `validate_fb`.
    let src_base = (shared::boot::boot_info::HHDM_BASE.0 + src_phys.0) as *const u8;
    // SAFETY: see above; scanout_ptr only adds HHDM to the physical address.
    let dst_base = unsafe { fw.scanout_ptr() };

    match fw.fourcc {
        // XRGB8888: the dumb buffer's B,G,R,X bytes are already the
        // scanout's memory layout.
        DRM_FORMAT_XRGB8888 => {
            for row in y_lo..y_hi {
                // SAFETY: both rows are in HHDM (see above), bounded by the
                // clamped blit width/pitch, and the source dumb buffer and
                // firmware scanout are distinct allocations.
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        src_base.add(row * src_pitch),
                        dst_base.add(row * dst_pitch),
                        blit_w * 4,
                    );
                }
            }
        }
        // XBGR8888: the scanout wants R,G,B,X but the source is B,G,R,X;
        // swap the red and blue byte of every pixel.
        DRM_FORMAT_XBGR8888 => {
            for row in y_lo..y_hi {
                for col in 0..blit_w {
                    // SAFETY: pixel (row, col) is inside both the source
                    // buffer (4 bytes per pixel, checked pitch) and the
                    // scanout (4 bytes per pixel, checked pitch), both in
                    // HHDM.
                    unsafe {
                        let px = core::ptr::read_unaligned(
                            src_base.add(row * src_pitch + col * 4) as *const u32,
                        );
                        let swapped = (px & 0xFF00_FF00)
                            | ((px >> 16) & 0x0000_00FF)
                            | ((px & 0x0000_00FF) << 16);
                        core::ptr::write_unaligned(
                            dst_base.add(row * dst_pitch + col * 4) as *mut u32,
                            swapped,
                        );
                    }
                }
            }
        }
        // RGB565: repack each 32-bpp BGRX pixel into 16 bits.
        DRM_FORMAT_RGB565 => {
            for row in y_lo..y_hi {
                for col in 0..blit_w {
                    // SAFETY: 4 source bytes and 2 destination bytes per
                    // pixel, both inside the checked pitches, both in HHDM.
                    unsafe {
                        let px = core::ptr::read_unaligned(
                            src_base.add(row * src_pitch + col * 4) as *const u32,
                        );
                        let b = (px & 0xFF) as u32;
                        let g = ((px >> 8) & 0xFF) as u32;
                        let r = ((px >> 16) & 0xFF) as u32;
                        let out = (((r >> 3) << 11) | ((g >> 2) << 5) | (b >> 3)) as u16;
                        core::ptr::write_unaligned(
                            dst_base.add(row * dst_pitch + col * 2) as *mut u16,
                            out,
                        );
                    }
                }
            }
        }
        // Unknown destination layout: fall back to the 32-bpp row copy (the
        // console and every previous GOP blit make the same assumption), but
        // only when the scanout really is 32 bpp -- a 16-bpp destination with
        // an unknown fourcc must not be written 4 bytes per pixel.
        _ => {
            if fw.bytes_per_pixel != 4 {
                return false;
            }
            for row in y_lo..y_hi {
                // SAFETY: same argument as the XRGB8888 arm above.
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        src_base.add(row * src_pitch),
                        dst_base.add(row * dst_pitch),
                        blit_w * 4,
                    );
                }
            }
        }
    }
    true
}
