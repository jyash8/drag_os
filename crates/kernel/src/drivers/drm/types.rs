#![allow(unused)]

use alloc::{collections::{BTreeMap, BTreeSet}, sync::Arc, vec::Vec};
use core::mem::size_of;
use crate::arch::sync::spinlock::SpinLock;
use crate::drivers::drm::resv::{DmaResv, DmaResvUsage};
use crate::drivers::linuxkpi::fence::DmaFence;
use drm_uapi::{
    DRM_FORMAT_ABGR8888, DRM_FORMAT_ARGB8888, DRM_FORMAT_RGB565, DRM_FORMAT_XBGR8888,
    DRM_FORMAT_XRGB8888,
};
use shared::boot::boot_info::{FramebufferInfo, HHDM_BASE, PixelFormat};
use shared::memory::address::PhysAddr;

// Reuse the VirtIO-GPU rectangle type so DRM framebuffers and the VirtIO-GPU
// driver share the same rect type.
pub use crate::drivers::virtio::gpu::VirtioGpuRect;

#[derive(Debug, Clone, Copy)]
pub struct DrmModeResolution {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub clock_khz: u32,
    pub preferred: bool,
}

/// Which DRM driver owns the card.
///
/// The ioctl core is shared: VirtIO-GPU is used when the PCI device is
/// present, and `SimpleDrm` (the firmware-framebuffer driver) is used on
/// systems with no GPU driver. Clients fingerprint the driver through
/// `DRM_IOCTL_VERSION`, so the name reported there must match the driver
/// actually bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrmDriver {
    VirtioGpu,
    SimpleDrm,
}

impl DrmDriver {
    /// Driver name reported by `DRM_IOCTL_VERSION` (matches Linux's
    /// `drm_driver.name` for the equivalent driver).
    pub fn name(self) -> &'static str {
        match self {
            Self::VirtioGpu => "virtio_gpu",
            Self::SimpleDrm => "simpledrm",
        }
    }

    pub fn desc(self) -> &'static str {
        match self {
            Self::VirtioGpu => "virtio_gpu",
            Self::SimpleDrm => "simple framebuffer driver",
        }
    }
}

/// The firmware (UEFI GOP) linear framebuffer, resolved from boot info.
///
/// `FramebufferInfo` carries the physical base, geometry, stride and a coarse
/// `PixelFormat`, but no bits-per-pixel. The bpp is derived from the
/// allocation (`size / (stride * height)`), which is exact for the GOP buffers
/// OVMF hands over; when the division is not a recognised width the format's
/// natural default (32 bpp for the RGB/BGR modes, 16 for bitmask) is used and
/// the discrepancy is logged.
#[derive(Debug, Clone, Copy)]
pub struct FirmwareFb {
    pub address: PhysAddr,
    pub width: u32,
    pub height: u32,
    /// Pixels per scanline (`FramebufferInfo::stride`), not bytes.
    pub stride: u32,
    /// Bytes the firmware says the framebuffer occupies
    /// (`FramebufferInfo::size`), used to bound scanout writes.
    pub size: usize,
    /// Bytes per pixel actually used by the scanout: 2 (RGB565) or 4.
    pub bytes_per_pixel: u32,
    /// DRM fourcc describing the memory layout of one pixel.
    pub fourcc: u32,
}

impl FirmwareFb {
    /// Resolve the firmware framebuffer's pixel geometry and format.
    pub fn from_info(info: FramebufferInfo) -> Self {
        let stride = info.stride as u64;
        let height = info.height as u64;
        let per_pixel = if stride > 0 && height > 0 {
            (info.size as u64) / stride.saturating_mul(height)
        } else {
            0
        };
        // 2 and 4 are the widths the console and the scanout blit can address.
        // A 3-byte (24 bpp) GOP mode is possible in UEFI but the text console
        // already assumes 32-bit pixels, so treat it as 32 bpp and say so
        // rather than silently scattering the image.
        let bytes_per_pixel = match per_pixel {
            2 => 2,
            4 => 4,
            _ => {
                let default = match info.format {
                    PixelFormat::Bitmask => 2,
                    _ => 4,
                };
                crate::dprintln!(
                    "[drm] firmware framebuffer: cannot derive bpp from size={} stride={} height={} ({} bytes/px); assuming {}",
                    info.size, info.stride, info.height, per_pixel, default
                );
                default
            }
        };
        Self {
            address: info.address,
            width: info.width as u32,
            height: info.height as u32,
            stride: info.stride as u32,
            size: info.size,
            bytes_per_pixel,
            fourcc: fourcc_for_gop(info.format, bytes_per_pixel * 8),
        }
    }

    /// Bytes per scanline of the scanout.
    pub fn pitch(&self) -> u32 {
        self.stride.saturating_mul(self.bytes_per_pixel)
    }

    /// Kernel virtual address of the scanout buffer.
    ///
    /// # Safety
    /// AGENTS §16.5: a `PhysAddr` is never dereferenced directly. The caller
    /// must only use the returned pointer while the HHDM mapping for this
    /// physical range is live (it is installed at boot for all physical
    /// memory and never torn down), and must stay within
    /// `pitch() * height` bytes.
    pub unsafe fn scanout_ptr(&self) -> *mut u8 {
        // SAFETY: this body performs no unsafe operation -- it only adds the
        // HHDM base to a physical address. The caller contract is the
        // `# Safety` section above.
        (HHDM_BASE.0 + self.address.0) as *mut u8
    }
}

/// Map the firmware framebuffer's pixel format to the DRM fourcc for the
/// same memory layout.
///
/// The UEFI GOP `PixelFormat` names the bit-field order of the 8-bit-per-
/// color modes; on little-endian x86 a 32-bit pixel with
/// `PixelBlueGreenRedReserved8BitPerColor` is laid out in memory as
/// B,G,R,X, which is DRM's `XRGB8888`. `PixelRedGreenBlue...` is R,G,B,X =
/// `XBGR8888`. Bitmask modes carry no component layout in boot info; the
/// common 16-bit one is RGB565 and is what the 16-bpp case assumes.
pub fn fourcc_for_gop(format: PixelFormat, bpp: u32) -> u32 {
    match (format, bpp) {
        (_, 16) => DRM_FORMAT_RGB565,
        (PixelFormat::Bgr, _) => DRM_FORMAT_XRGB8888,
        (PixelFormat::Rgb, _) => DRM_FORMAT_XBGR8888,
        // No component layout is available for bitmask modes. XRGB8888 is
        // what the rest of the framebuffer console already assumes.
        (PixelFormat::Bitmask, _) => DRM_FORMAT_XRGB8888,
    }
}

/// Bytes per pixel for a fourcc this kernel can scan out, or `None`.
pub fn fourcc_bpp(fourcc: u32) -> Option<u32> {
    match fourcc {
        DRM_FORMAT_RGB565 => Some(2),
        DRM_FORMAT_XRGB8888 | DRM_FORMAT_ARGB8888 | DRM_FORMAT_XBGR8888 | DRM_FORMAT_ABGR8888 => {
            Some(4)
        }
        _ => None,
    }
}

/// The fourcc a legacy ADDFB describes, mirroring Linux's
/// `drm_mode_legacy_fb_format(bpp, depth)` for the formats this driver
/// accepts. ADDFB carries depth/bpp instead of a pixel format; GETFB2 has to
/// report something, and the scanout paths assume 32-bpp XRGB8888 for
/// everything they cannot classify.
pub fn legacy_fb_format(bpp: u32, depth: u32) -> u32 {
    match (bpp, depth) {
        (32, 32) => DRM_FORMAT_ARGB8888,
        (16, 16) => DRM_FORMAT_RGB565,
        // 24-bit depth (the usual 32-bpp/24-depth pair) and unknowns.
        _ => DRM_FORMAT_XRGB8888,
    }
}

/// Human-readable fourcc for logs (`XRGB8888` etc.), without allocating.
pub fn fourcc_name(fourcc: u32) -> &'static str {
    match fourcc {
        DRM_FORMAT_XRGB8888 => "XRGB8888",
        DRM_FORMAT_ARGB8888 => "ARGB8888",
        DRM_FORMAT_XBGR8888 => "XBGR8888",
        DRM_FORMAT_ABGR8888 => "ABGR8888",
        DRM_FORMAT_RGB565 => "RGB565",
        _ => "unknown",
    }
}

#[derive(Debug, Clone, Copy)]
pub struct DrmCrtcState {
    pub id: u32,
    pub connector_id: u32,
    pub encoder_id: u32,
    pub fb_id: u32,
    pub mode: Option<DrmModeResolution>,
    pub mode_blob_id: u32,
    pub active: bool,
    pub x: u32,
    pub y: u32,
}

#[derive(Debug, Clone)]
pub struct DrmConnectorState {
    pub id: u32,
    pub crtc_id: u32,
    pub connected: bool,
    pub connector_type: u32,
    pub encoder_id: u32,
    pub modes: Vec<DrmModeResolution>,
}

#[derive(Debug, Clone, Copy)]
pub struct DrmEncoderState {
    pub id: u32,
    pub encoder_type: u32,
    pub crtc_id: u32,
    pub possible_crtcs: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct DrmFramebuffer {
    pub id: u32,
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub bpp: u32,
    pub depth: u32,
    pub handle: u32,
    /// DRM fourcc of the pixel layout this fb was registered with: ADDFB2's
    /// `pixel_format` verbatim, or the legacy depth/bpp-derived format for
    /// ADDFB. `GETFB2` reports it back unchanged.
    pub pixel_format: u32,
    /// Open-file id that registered this fb through ADDFB/ADDFB2
    /// (`VNode::DrmDevice::file_id`). Last close of that file reclaims the
    /// fb (`release_file_resources`); 0 marks a record with no owner.
    pub owner_file_id: u64,
    pub rect: VirtioGpuRect,
}

#[derive(Debug, Clone, Copy)]
pub struct DumbBuffer {
    pub id: u32,
    pub width: u32,
    pub height: u32,
    pub bpp: u32,
    pub pitch: u32,
    pub size: u64,
    pub phys: PhysAddr,
    pub pages: usize,
    pub virtio_rid: Option<u32>,
    /// True when rid is a guest-blob resource (host reads backing directly;
    /// no TRANSFER/FLUSH required, only SET_SCANOUT_BLOB).
    pub blob: bool,
    /// True when rid came from VIRGL_RESOURCE_CREATE_3D, i.e. it is a
    /// host-managed virgl texture rather than a 2D resource with guest
    /// backing. No TRANSFER_TO_HOST_2D: there is no guest memory for the
    /// host to copy from, the rendered content is already resident in the
    /// resource. RESOURCE_FLUSH *is* required and is not 2D-only -- it is
    /// what makes QEMU blit the registered scanout texture to the display
    /// (see `virgl_cmd_resource_flush` in hw/display/virtio-gpu-virgl.c).
    pub is_3d: bool,
    /// Number of live `mmap`s of this dumb buffer's pages. While nonzero the
    /// backing frames must not be returned to the frame allocator, because
    /// live userspace PTEs still point at them (use-after-free on reuse).
    /// Incremented on `mmap` of a dumb buffer, decremented on `munmap`.
    /// Accessed only under `GLOBAL_DRM`.
    pub map_count: usize,
    /// PID of the process that created this dumb buffer, so that process
    /// exit can release all GEM resources the process owned.
    pub owner_pid: u32,
    /// Open-file id that created this buffer (`VNode::DrmDevice::file_id`),
    /// so the file's last close releases it even while the process lives
    /// (`release_file_resources`). 0 = no file owner recorded (resources
    /// created outside a file-scoped ioctl); those rely on `owner_pid`
    /// cleanup at process exit.
    pub owner_file_id: u64,
}

/// A GEM object created via `DRM_IOCTL_GEM_CREATE`, keyed by handle.
///
/// Backed by a contiguous run of guest pages allocated from the frame
/// allocator. Unlike dumb buffers there is no host virtio-gpu resource here
/// (virtio_rid is None) unless a later PRIME/virtio path assigns one.
#[derive(Debug, Clone)]
pub struct GemObject {
    pub handle: u32,
    pub size: u64,
    pub pages: u64,
    pub phys: PhysAddr,
    pub virtio_rid: Option<u32>,
    /// PID that created this GEM object via DRM_IOCTL_GEM_CREATE, so
    /// process-exit cleanup can release its pages (mirrors DumbBuffer.owner_pid).
    pub owner_pid: u32,
    /// Open-file id that created this object (mirrors
    /// `DumbBuffer::owner_file_id`): the file's last close releases it.
    pub owner_file_id: u64,
}

/// A PRIME DMA-BUF file descriptor backing.
///
/// Wraps a virtio-gpu resource handle (res_id) and/or GEM handle so that
/// `DRM_IOCTL_PRIME_HANDLE_TO_FD` can hand out a real VFS fd, `fcntl
/// F_DUPFD_CLOEXEC` can duplicate it across the Wayland socket, and
/// `DRM_IOCTL_PRIME_FD_TO_HANDLE` can recover the handle on the receiving
/// side (mywima).
#[derive(Debug)]
pub struct DmaBufFile {
    /// The GEM / DRM handle (bo_handle) used internally by the kernel.
    pub handle: u32,
    /// The virtio-gpu resource ID (res_id) when this fd was exported.
    /// Always `None` in the current export path: the live id is manager
    /// state keyed by `handle` and is resolved there on use, so the fd
    /// never carries a stale copy that the exit-path teardown could
    /// unref out from under another reference.
    pub res_id: Option<u32>,
    /// Size of the buffer in bytes.
    pub size: u64,
    /// Whether this is a blob resource (vs a dumb buffer).
    pub is_blob: bool,
    /// Guest physical address backing this buffer. Carried on the fd itself
    /// so `mmap` resolves it without a global registry lookup — and, crucially,
    /// so a dma-buf fd transferred to another process over SCM_RIGHTS maps to
    /// the same physical memory there. This is what makes a PRIME fd behave
    /// like Linux's real `dma_buf` (which carries a `struct page`/iommu mapping)
    /// rather than a handle the receiving side has to re-resolve.
    pub phys: shared::memory::address::PhysAddr,
}

impl Drop for DmaBufFile {
    fn drop(&mut self) {
        // Drop the pin taken when this fd was exported (HANDLE_TO_FD does
        // `map_count += 1`). Keyed by the fd's own handle, never by a phys
        // search: once the original frames were freed and reused, a phys
        // lookup can decrement an unrelated buffer's pin and let live device
        // PTEs outlive their frames (AGENTS §16.10 META_DEVICE_OWNED).
        {
            let mut drm = crate::drivers::drm::GLOBAL_DRM.lock();
            if let Some(dev) = drm.as_mut() {
                if let Some(db) = dev.find_dumb_mut(self.handle) {
                    db.map_count = db.map_count.saturating_sub(1);
                }
            }
        }
        // Release the manager reference taken at export (HANDLE_TO_FD does
        // `refcount += 1` whenever a manager entry exists). Then let a
        // GEM_CLOSE that was deferred behind this fd's pin complete: it
        // consumes its own reference through `retry_deferred_close`.
        {
            let mut mgr = crate::drivers::drm::virtgpu::VIRTGPU_MANAGER.lock();
            if let Some(r) = mgr.resources.get_mut(&self.handle) {
                r.refcount = r.refcount.saturating_sub(1);
            }
        }
        crate::drivers::drm::retry_deferred_close(self.handle);
    }
}

/// What a file's hold on a handle can do at close time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandleHold {
    /// The hold owns a reference that a close must consume through
    /// `release_handle` (a created handle, a PRIME import of a
    /// manager-backed resource, a GETFB2 handle with an extra reference).
    Referenced,
    /// The hold is an alias with no reference of its own: a PRIME import of
    /// a dumb-only 2D buffer (the export's `map_count` pin owns the fd's
    /// lifetime, the import takes nothing) or a GETFB2 handle on such a
    /// buffer. Dropping it at file close must NOT call `release_handle` --
    /// there is no reference to consume and `release_handle` would tear
    /// down the exporter's entry instead.
    Alias,
}

/// One open DRM file's GEM handle table -- this kernel's `drm_file.object_idr`.
///
/// Linux gives every open file its own handle namespace: a GEM handle is
/// valid only in the file that created or imported it, a foreign handle is
/// `-ENOENT` (never another file's object), and `drm_gem_release` drops every
/// handle the file still holds on its last close. This kernel keeps one
/// global handle number per object (the number is the key into
/// `dumb_buffers`, `gem_objects` and the virtgpu manager), so the namespace
/// is emulated by recording per file which handles that file may use.
///
/// Holds are **counted**, not boolean:
/// * a PRIME fd imported twice into the same file is two handles in Linux but
///   collapses to one number here, so each import must be counted for its
///   `GEM_CLOSE` to be balanced;
/// * `dup`/`fork` share the `OpenFile` and therefore this table (OFD
///   semantics), while a second `open(2)` of the node gets a fresh one;
/// * a second `GEM_CLOSE` finds no hold and is rejected instead of silently
///   charging another file's reference.
///
/// Accessed only under `GLOBAL_DRM`.
#[derive(Debug, Clone, Default)]
pub struct FileHandleTable {
    /// handle -> (referenced holds, alias holds).
    holds: BTreeMap<u32, (u32, u32)>,
}

impl FileHandleTable {
    /// Record one reference-owning hold; returns the new referenced count.
    pub fn acquire(&mut self, handle: u32) -> u32 {
        let e = self.holds.entry(handle).or_insert((0, 0));
        e.0 = e.0.saturating_add(1);
        e.0
    }

    /// Record one alias hold (no reference); returns the new alias count.
    pub fn acquire_alias(&mut self, handle: u32) -> u32 {
        let e = self.holds.entry(handle).or_insert((0, 0));
        e.1 = e.1.saturating_add(1);
        e.1
    }

    /// Drop one hold, preferring a referenced one (a close must consume a
    /// real reference when the file has both kinds of hold on the handle).
    /// `None` means this file did not hold the handle at all (Linux's idr
    /// miss on a duplicate `GEM_CLOSE`).
    pub fn release(&mut self, handle: u32) -> Option<(HandleHold, u32)> {
        let e = self.holds.get_mut(&handle)?;
        let out = if e.0 > 0 {
            e.0 -= 1;
            (HandleHold::Referenced, e.0 + e.1)
        } else if e.1 > 0 {
            e.1 -= 1;
            (HandleHold::Alias, e.0 + e.1)
        } else {
            return None;
        };
        if e.0 == 0 && e.1 == 0 {
            self.holds.remove(&handle);
        }
        Some(out)
    }

    /// Does this file hold `handle` (referenced or alias)?
    pub fn holds(&self, handle: u32) -> bool {
        self.holds.contains_key(&handle)
    }

    /// Referenced holds this file has for `handle` (0 = none).
    pub fn referenced_count(&self, handle: u32) -> u32 {
        self.holds.get(&handle).map(|e| e.0).unwrap_or(0)
    }

    /// Alias holds this file has for `handle` (0 = none).
    pub fn alias_count(&self, handle: u32) -> u32 {
        self.holds.get(&handle).map(|e| e.1).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.holds.is_empty()
    }

    /// Drain the table at last close: one entry per **referenced** hold (a
    /// handle held twice appears twice), which the caller releases through
    /// the ordinary deferred-close protocol, plus the number of alias holds
    /// dropped without any release. A drained table can never be released
    /// again, so the last-close path is idempotent by construction.
    pub fn drain_for_close(&mut self) -> (Vec<u32>, u32) {
        let mut references = Vec::new();
        let mut aliases = 0u32;
        for (handle, (n_ref, n_alias)) in core::mem::take(&mut self.holds) {
            for _ in 0..n_ref {
                references.push(handle);
            }
            aliases = aliases.saturating_add(n_alias);
        }
        (references, aliases)
    }
}

#[derive(Debug, Clone)]
pub struct DrmPlaneState {
    pub id: u32,
    pub crtc_id: u32,
    pub fb_id: u32,
    pub crtc_x: i32,
    pub crtc_y: i32,
    pub crtc_w: u32,
    pub crtc_h: u32,
    pub src_x: u32,
    pub src_y: u32,
    pub src_w: u32,
    pub src_h: u32,
    pub possible_crtcs: u32,
    pub plane_type: u32,
    pub formats: Vec<u32>,
}

pub struct DrmDevice {
    /// Which driver owns this card (reported by `DRM_IOCTL_VERSION`).
    pub driver: DrmDriver,
    pub crtcs: Vec<DrmCrtcState>,
    pub connectors: Vec<DrmConnectorState>,
    pub encoders: Vec<DrmEncoderState>,
    pub planes: Vec<DrmPlaneState>,
    pub framebuffers: BTreeMap<u32, DrmFramebuffer>,
    /// Dumb buffers / GEM objects registered with DRM, keyed by handle id.
    pub dumb_buffers: BTreeMap<u32, DumbBuffer>,
    /// GEM objects created via DRM_IOCTL_GEM_CREATE, keyed by handle.
    pub gem_objects: BTreeMap<u32, GemObject>,
    /// Reservation objects (implicit fences), one per buffer object.
    ///
    /// Keyed by the object's global handle -- the same key space as
    /// `dumb_buffers` and `gem_objects`, never by an fd number. Every open
    /// file that imports the same dma-buf resolves the same handle, so all of
    /// them share the same `Arc<DmaResv>`: the reservation travels with the
    /// buffer identity, not with the fd. The `Arc` is the lifetime: the
    /// registry holds one reference, importers/exporters/submitters hold
    /// clones, and the last drop releases the object exactly once.
    ///
    /// Entries are created on first use (`resv_for`) and removed by
    /// `release_handle`'s free path (`drop_resv`) alongside the dumb/GEM
    /// entries; `alloc_id` never reuses a number that still has one.
    ///
    /// Accessed only under `GLOBAL_DRM`. The reservation object's own list
    /// lock is a leaf taken inside: never park or take `GLOBAL_DRM` while
    /// holding it (`DmaResv::wait` drops it before parking).
    pub resv_objects: BTreeMap<u32, Arc<DmaResv>>,
    /// Per-open-file handle namespace (Linux's `drm_file.object_idr`): which
    /// handles each file may use, and how many references it holds for them.
    /// A handle is only valid in a file present here -- foreign use is
    /// `ENOENT`, and the file's last close drains its table exactly once.
    /// See [`FileHandleTable`].
    pub file_handles: BTreeMap<u64, FileHandleTable>,
    pub next_id: u32,
    /// PID of the current DRM master (None = no master / restored to text mode).
    pub master_pid: Option<u64>,
    /// Open-file id of the current DRM master, Linux's per-`drm_file` master
    /// (`file_priv`). Permission checks compare the CALLER's file id, which
    /// is what makes an fd passed between processes (seatd -> compositor via
    /// SCM_RIGHTS) stay master: it is the same open file. `master_pid` alone
    /// misattributed that case and every ALLOW_MODESET commit from the
    /// receiving process got EPERM.
    pub master_file: Option<u64>,
    /// Previous keyboard mode before the master switched to graphics (KD_GRAPHICS=1).
    /// Restored on DROP_MASTER or process exit.
    pub prev_kb_mode: i32,
    /// Previous VT mode (VT_AUTO=0 vs VT_PROCESS=1). Restored on DROP_MASTER.
    pub prev_vt_mode: i32,
    pub property_blobs: BTreeMap<u32, Vec<u8>>,
    pub atomic_enabled: bool,
    /// Synthetic VMA offset allocator for DRM dumb/GEM mmap.
    pub next_mmap_offset: u64,
    /// Maps synthetic mmap offset -> (handle, phys, size, owner_file_id).
    /// The handle is part of the record so resolution can re-check that the
    /// buffer it was minted for is still the one at `phys`: after a free and
    /// frame reuse a phys-only record silently maps another buffer's frames.
    pub mmap_offsets: BTreeMap<u64, (u32, u64, u64, u64)>,
    /// Handles with a GEM_CLOSE/DESTROY_DUMB close whose accounting is
    /// pending because an FB or a live mmap still references them.
    /// Retried from RMFB / munmap-to-zero / dma-buf fd drop
    /// (mod.rs `release_handle` / `retry_deferred_close`).
    pub deferred_closes: BTreeSet<u32>,
    /// File ids whose last close has already run while some of their
    /// framebuffers were still pinned as scanout. Such an fb is never freed
    /// under the host scanout; it is reclaimed by `reclaim_closed_fbs` once
    /// a later modeset unbinds it.
    pub closed_files: BTreeSet<u64>,
    /// Framebuffers explicitly dropped by the owning file via MODE_CLOSEFB
    /// while still bound to a CRTC/plane. Upstream drops the file reference
    /// and leaves the fb alive on the plane/CRTC references; we cannot free
    /// a live scanout, so the id waits here until a modeset unbinds it
    /// (swept by `reclaim_closed_fbs`, same policy as `closed_files`).
    pub closed_fbs: BTreeSet<u32>,
}

impl DrmDevice {
pub fn new() -> Self {
        Self {
            driver: DrmDriver::VirtioGpu,
            crtcs: Vec::new(),
            connectors: Vec::new(),
            encoders: Vec::new(),
            planes: Vec::new(),
            framebuffers: BTreeMap::new(),
            dumb_buffers: BTreeMap::new(),
            gem_objects: BTreeMap::new(),
            resv_objects: BTreeMap::new(),
            file_handles: BTreeMap::new(),
            property_blobs: BTreeMap::new(),
            next_id: 1,
            master_pid: None,
            master_file: None,
            prev_kb_mode: 0,
            prev_vt_mode: 0,
            atomic_enabled: false,
            next_mmap_offset: 0x1_0000_0000,
            mmap_offsets: BTreeMap::new(),
            deferred_closes: BTreeSet::new(),
            closed_files: BTreeSet::new(),
            closed_fbs: BTreeSet::new(),
        }
    }

    pub fn alloc_id(&mut self) -> u32 {
        // GEM_CREATE hands out the lowest free handle number, so a
        // monotonically allocated id can land on an existing GEM object.
        // Two objects under one handle makes every handle->object lookup
        // ambiguous (and a PRIME import resolves through exactly that
        // lookup). Dumb/manager ids all come from this same counter, so
        // they cannot collide with each other.
        loop {
            let id = self.next_id;
            self.next_id = self.next_id.wrapping_add(1);
            // A reservation entry can outlive its object while an fd or a
            // parked waiter still holds it. Reusing the number would make a
            // new object inherit the old buffer's fences: a stale waiter
            // would then believe it had synchronized with the new client's
            // writes. Never hand out a handle that still has a live resv.
            if !self.gem_objects.contains_key(&id) && !self.resv_objects.contains_key(&id) {
                return id;
            }
        }
    }

    /// Find a dumb buffer by handle.
    pub fn find_dumb(&self, handle: u32) -> Option<&DumbBuffer> {
        self.dumb_buffers.get(&handle)
    }

    /// Find a dumb buffer by handle (mutable).
    pub fn find_dumb_mut(&mut self, handle: u32) -> Option<&mut DumbBuffer> {
        self.dumb_buffers.get_mut(&handle)
    }

    /// Find a dumb buffer mutably by a physical address falling within its
    /// backing range. Used by the mmap/munmap paths to track `map_count`.
    pub fn find_dumb_by_phys_mut(&mut self, phys: u64) -> Option<&mut DumbBuffer> {
        self.dumb_buffers.values_mut().find(|b| {
            let base = b.phys.0;
            let end = base.checked_add(b.size).unwrap_or(0);
            phys >= base && phys < end
        })
    }

    /// Check if a dumb buffer with handle exists.
    pub fn has_dumb(&self, handle: u32) -> bool {
        self.dumb_buffers.contains_key(&handle)
    }

    // ── Per-file handle namespace (Linux `drm_file.object_idr`) ─────────────
    //
    // Every handle-taking ioctl must ask `file_holds_handle` before it
    // resolves the handle, and every site that creates or imports a handle
    // must `file_handle_acquire` it. `file_id == 0` is the kernel-internal
    // pseudo-file (`drm_ioctl()` with no VNode): it owns nothing and is
    // trusted, mirroring `release_file_resources`' early return.

    /// May `file_id` use `handle`? Foreign handles answer false, which the
    /// ioctl turns into `ENOENT` exactly like Linux's failed idr lookup.
    pub fn file_holds_handle(&self, file_id: u64, handle: u32) -> bool {
        if file_id == 0 {
            return true;
        }
        self.file_handles
            .get(&file_id)
            .map(|t| t.holds(handle))
            .unwrap_or(false)
    }

    /// Record one reference-owning hold on `handle` for `file_id` (create,
    /// manager-backed import, GETFB2 with an extra reference).
    pub fn file_handle_acquire(&mut self, file_id: u64, handle: u32) -> u32 {
        if file_id == 0 {
            return 1;
        }
        self.file_handles.entry(file_id).or_default().acquire(handle)
    }

    /// Record one alias hold on `handle` for `file_id` (dumb-only import or
    /// GETFB2 handle with no reference of its own).
    pub fn file_handle_acquire_alias(&mut self, file_id: u64, handle: u32) -> u32 {
        if file_id == 0 {
            return 1;
        }
        self.file_handles
            .entry(file_id)
            .or_default()
            .acquire_alias(handle)
    }

    /// Drop one hold on `handle` for `file_id`. `None` = the file did not
    /// hold it (duplicate close -> `EINVAL`, never a second charge).
    pub fn file_handle_release(
        &mut self,
        file_id: u64,
        handle: u32,
    ) -> Option<(HandleHold, u32)> {
        if file_id == 0 {
            return Some((HandleHold::Referenced, 0));
        }
        let left = self.file_handles.get_mut(&file_id).and_then(|t| t.release(handle));
        if self
            .file_handles
            .get(&file_id)
            .map(FileHandleTable::is_empty)
            .unwrap_or(false)
        {
            self.file_handles.remove(&file_id);
        }
        left
    }

    /// Drain everything `file_id` still holds (last close): the referenced
    /// holds to release through the ordinary deferred-close protocol, and
    /// the count of alias holds dropped without a release. A second call
    /// returns empty, so the close path is idempotent.
    pub fn take_file_handles(&mut self, file_id: u64) -> (Vec<u32>, u32) {
        if file_id == 0 {
            return (Vec::new(), 0);
        }
        self.file_handles
            .remove(&file_id)
            .map(|mut t| t.drain_for_close())
            .unwrap_or((Vec::new(), 0))
    }

    /// Validate a userspace mmap of the DRM node and resolve it to the
    /// physical range it is allowed to touch.
    ///
    /// `MAP_DUMB` reports the buffer's *physical base* as the mmap offset (see
    /// `handle_map_dumb`), so `offset` arrives as a physical address. Passing
    /// it straight to `mmap_device` would let any process holding a DRM fd
    /// map arbitrary physical memory read-write, so require instead that it
    /// fall inside a currently-live dumb buffer, and clamp the length to that
    /// buffer's end.
    ///
    /// Returns `Some((phys, len))` when the range is inside a live buffer.
    pub fn alloc_mmap_offset(&mut self, handle: u32, phys: u64, size: u64, file_id: u64) -> u64 {
        let aligned = (size + 4095) & !4095;
        let off = self.next_mmap_offset;
        self.next_mmap_offset = self.next_mmap_offset.saturating_add(aligned.max(4096));
        self.mmap_offsets.insert(off, (handle, phys, size, file_id));
        off
    }

    pub fn resolve_dumb_mmap(&self, offset: u64, len: usize) -> Option<(PhysAddr, usize)> {
        if let Some(&(handle, phys, size, _)) = self.mmap_offsets.get(&offset) {
            // The offset record belongs to one open file and can outlive the
            // buffer it was minted for (another file may have closed it).
            // Answer only while the SAME handle still resolves to the SAME
            // backing; otherwise a freed-and-reused frame range would be
            // mapped as if it were the imported buffer.
            let still_live = self
                .dumb_buffers
                .get(&handle)
                .map(|b| b.phys.0 == phys)
                .unwrap_or(false);
            if !still_live {
                return None;
            }
            let clamped = len.min(size as usize);
            return Some((PhysAddr(phys), clamped));
        }
        let db = self
            .dumb_buffers
            .values()
            .find(|b| {
                let base = b.phys.0;
                let end = base.checked_add(b.size);
                match end {
                    Some(end) => offset >= base && offset < end,
                    None => false,
                }
            })?;
        let end = db.phys.0.checked_add(db.size)?;
        let phys = offset;
        let remaining = (end - phys) as usize;
        Some((PhysAddr(phys), core::cmp::min(len, remaining)))
    }

    // ── Reservation objects (implicit fences) ──────────────────────────────

    /// The reservation object of `handle`, creating it on first use.
    ///
    /// One object per buffer identity: callers resolve the handle first (a
    /// foreign handle is `ENOENT`, exactly like the dumb/GEM lookups above),
    /// so an entry is only ever created for an object the caller may use.
    /// The returned clone stays valid after the `GLOBAL_DRM` guard is
    /// dropped -- `DmaResv` is self-locking, and its `wait` parks, which must
    /// never happen under `GLOBAL_DRM`.
    pub fn resv_for(&mut self, handle: u32) -> Arc<DmaResv> {
        self.resv_objects
            .entry(handle)
            .or_insert_with(|| Arc::new(DmaResv::new()))
            .clone()
    }

    /// The reservation object of `handle`, if any fences were ever attached.
    /// `None` = the identity carries no implicit dependencies.
    pub fn resv_lookup(&self, handle: u32) -> Option<Arc<DmaResv>> {
        self.resv_objects.get(&handle).cloned()
    }

    /// Drop the registry's reference to `handle`'s reservation object.
    ///
    /// Called exactly once from `release_handle`'s free path, next to the
    /// dumb/GEM removals. Other holders (an fd, a parked waiter, a submit)
    /// keep the object alive; the last drop releases it exactly once.
    pub fn drop_resv(&mut self, handle: u32) -> Option<Arc<DmaResv>> {
        self.resv_objects.remove(&handle)
    }

    /// Attach one submit's out-fence to every buffer object of that submit.
    ///
    /// `obj` is the fence id the submit is tracked by (the same id
    /// `PendingFence` carries), `fence` the completion primitive signalled
    /// when the host confirms the work. One entry per object, so a fence
    /// covering several buffers is retired exactly once per object. Returns
    /// how many handles were processed (a handle listed twice keeps a single
    /// entry: the second add replaces the first).
    ///
    /// Call under `GLOBAL_DRM`; `DmaResv::add_fence` takes only its own leaf
    /// lock (no park), so this nesting is legal.
    pub fn resv_attach(
        &mut self,
        handles: &[u32],
        obj: u64,
        fence: Arc<DmaFence>,
        usage: DmaResvUsage,
    ) -> usize {
        let mut attached = 0;
        for &h in handles {
            self.resv_for(h).add_fence(obj, fence.clone(), usage);
            attached += 1;
        }
        attached
    }

    /// initial mode-set), followed by common fallback modes.
    pub fn add_standard_modes(native_w: u32, native_h: u32) -> Vec<DrmModeResolution> {
        let mut modes = Vec::new();
        // Native mode first (preferred)
        modes.push(DrmModeResolution {
            width: native_w,
            height: native_h,
            refresh_hz: 60,
            clock_khz: clock_for(native_w, native_h),
            preferred: true,
        });
        // Common fallbacks (skip if same as native)
        for &(w, h, clk) in &[
            (1920u32, 1080u32, 148500u32),
            (1280u32,  800u32,  83500u32),
            (1280u32,  720u32,  74250u32),
            (1024u32,  768u32,  65000u32),
            ( 800u32,  600u32,  40000u32),
        ] {
            if w != native_w || h != native_h {
                modes.push(DrmModeResolution {
                    width: w,
                    height: h,
                    refresh_hz: 60,
                    clock_khz: clk,
                    preferred: false,
                });
            }
        }
        modes
    }
}

fn clock_for(w: u32, h: u32) -> u32 {
    // Rough pixel-clock estimate: w × h × 60 Hz × 1.1 (blanking) / 1000
    (w as u64 * h as u64 * 66 / 1000) as u32
}
