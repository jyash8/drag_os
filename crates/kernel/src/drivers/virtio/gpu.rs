//! VirtIO-GPU 2D driver (VirtIO 1.0 spec §5.7).
//!
//! Provides hardware-accelerated scanout in QEMU/KVM via:
//!   -device virtio-gpu-pci
//!   -device virtio-vga
//!
//! Integrates with the DRM/KMS core as a KmsBackend.

#![allow(unused)]

use alloc::vec::Vec;
use core::ptr::{read_volatile, write_volatile};

use shared::memory::address::VirtAddr;

use crate::arch::x86_64::pci::{find_device, PciAddress};
use crate::sync::spinlock::SpinLock;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use super::super::drm::kms::KmsBackend;
use super::super::drm::types::DrmModeResolution;

use super::{
    find_cap, CommonCfg, DmaBuf, VirtQueue, CAP_COMMON_CFG, CAP_DEVICE_CFG, CAP_ISR_CFG,
    CAP_NOTIFY_CFG, REG_DEVICE_FEATURE, REG_DEVICE_FEATURE_SELECT, REG_DEVICE_STATUS,
    REG_DRIVER_FEATURE, REG_DRIVER_FEATURE_SELECT, REG_QUEUE_ENABLE, REG_QUEUE_SELECT,
    STATUS_ACKNOWLEDGE, STATUS_DRIVER, STATUS_DRIVER_OK, STATUS_FEATURES_OK, VIRTIO_VENDOR_ID,
};

// Single monotonic resource-id allocator shared by the 2D dumb-buffer path
// (`VirtioGpuDriver::alloc_resource_id`) and the 3D/blob path
// (`VirtgpuManager::alloc_res_id`). One counter for both namespaces means a
// 2D rid and a 3D rid can never collide, no matter how many of either are
// created.
pub static RESOURCE_ID_COUNTER: AtomicU32 = AtomicU32::new(1);

// ============================================================================
// VirtIO-GPU PCI Device IDs
// ============================================================================

/// VirtIO PCI Vendor ID (Red Hat, Inc.)
pub const VIRTIO_GPU_VENDOR_ID: u16 = 0x1AF4;

/// VirtIO-GPU PCI Device ID (Modern transitional/non-transitional GPU device)
pub const VIRTIO_GPU_DEVICE_ID: u16 = 0x1050;

// ============================================================================
// VirtIO-GPU Command Types
// ============================================================================

/// 2D commands
pub const VIRTIO_GPU_CMD_GET_DISPLAY_INFO: u32 = 0x0100;
pub const VIRTIO_GPU_CMD_RESOURCE_CREATE_2D: u32 = 0x0101;
pub const VIRTIO_GPU_CMD_RESOURCE_UNREF: u32 = 0x0102;
pub const VIRTIO_GPU_CMD_SET_SCANOUT: u32 = 0x0103;
pub const VIRTIO_GPU_CMD_RESOURCE_FLUSH: u32 = 0x0104;
pub const VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D: u32 = 0x0105;
pub const VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING: u32 = 0x0106;
pub const VIRTIO_GPU_CMD_RESOURCE_DETACH_BACKING: u32 = 0x0107;

/// 3D commands (VirtIO 1.0 / 1.2 §5.7.6.7)
pub const VIRTIO_GPU_CMD_CTX_CREATE: u32 = 0x0200;
pub const VIRTIO_GPU_CMD_CTX_DESTROY: u32 = 0x0201;
pub const VIRTIO_GPU_CMD_CTX_ATTACH_RESOURCE: u32 = 0x0202;
pub const VIRTIO_GPU_CMD_CTX_DETACH_RESOURCE: u32 = 0x0203;

/// Response header flag: this command completed a fence.
///
/// Linux (virtgpu_vq.c:303) reaps it as
/// `if (resp->flags & VIRTIO_GPU_FLAG_FENCE) { fence_id = resp->fence_id; }`,
/// i.e. the fence comes back in the response header of the same command.
pub const VIRTIO_GPU_FLAG_FENCE: u32 = 1 << 0;
pub const VIRTIO_GPU_CMD_RESOURCE_CREATE_3D: u32 = 0x0204;
pub const VIRTIO_GPU_CMD_TRANSFER_TO_HOST_3D: u32 = 0x0205;
pub const VIRTIO_GPU_CMD_TRANSFER_FROM_HOST_3D: u32 = 0x0206;
pub const VIRTIO_GPU_CMD_SUBMIT_3D: u32 = 0x0207;
pub const VIRTIO_GPU_CMD_RESOURCE_MAP_BLOB: u32 = 0x0208;
pub const VIRTIO_GPU_CMD_RESOURCE_UNMAP_BLOB: u32 = 0x0209;

/// Capset IDs for hardware acceleration
pub const VIRTIO_GPU_CAPSET_VIRGL: u32 = 1;
pub const VIRTIO_GPU_CAPSET_VIRGL2: u32 = 2;
pub const VIRTIO_GPU_CAPSET_GFXSTREAM_VULKAN: u32 = 3;
pub const VIRTIO_GPU_CAPSET_VENUS: u32 = 4;
pub const VIRTIO_GPU_CAPSET_CROSS_DOMAIN: u32 = 5;

/// Success responses
// Response classification comes from the translated `virtgpu_vq`, so the
// OK_NODATA / OK-other / error rule is stated once (and unit-tested) rather
// than hand-written at each of the ten call sites that need it.
use crate::drivers::drm::virtgpu_vq::{classify_response, RespClass};

pub const VIRTIO_GPU_RESP_OK_NODATA: u32 = 0x1100;
pub const VIRTIO_GPU_RESP_OK_DISPLAY_INFO: u32 = 0x1101;
pub const VIRTIO_GPU_RESP_OK_CAPSET_INFO: u32 = 0x1102;
pub const VIRTIO_GPU_RESP_OK_CAPSET: u32 = 0x1103;
pub const VIRTIO_GPU_RESP_OK_EDID: u32 = 0x1104;

/// Error responses
pub const VIRTIO_GPU_RESP_ERR_UNSPEC: u32 = 0x1200;
pub const VIRTIO_GPU_RESP_ERR_OUT_OF_MEMORY: u32 = 0x1201;
pub const VIRTIO_GPU_RESP_ERR_INVALID_SCANOUT_ID: u32 = 0x1202;
pub const VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID: u32 = 0x1203;
pub const VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID: u32 = 0x1204;
pub const VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER: u32 = 0x1205;

/// Feature bits (low feature word)
pub const VIRTIO_GPU_F_VIRGL: u32 = 1 << 0;
pub const VIRTIO_GPU_F_EDID: u32 = 1 << 1;
pub const VIRTIO_GPU_F_RESOURCE_BLOB: u32 = 1 << 3;
pub const VIRTIO_GPU_F_RESOURCE_UUID: u32 = 1 << 2;
pub const VIRTIO_GPU_F_CONTEXT_INIT: u32 = 1 << 4;
/// Independent of RESOURCE_BLOB. Upstream requests it too (see the negotiate
/// comment below); until it is in `driver_features` `has_blob_alignment` is
/// always false and `VIRTGPU_PARAM_BLOB_ALIGNMENT` correctly answers -ENOENT.
pub const VIRTIO_GPU_F_BLOB_ALIGNMENT: u32 = 1 << 5;

/// Blob memory types (RESOURCE_CREATE_BLOB)
pub const VIRTIO_GPU_BLOB_MEM_GUEST: u32 = 0x0001;

/// Blob commands
pub const VIRTIO_GPU_CMD_RESOURCE_CREATE_BLOB: u32 = 0x010C;
pub const VIRTIO_GPU_CMD_SET_SCANOUT_BLOB: u32 = 0x010D;

/// Cursor commands (sent on the cursor virtqueue, queue 1)
pub const VIRTIO_GPU_CMD_UPDATE_CURSOR: u32 = 0x0300;
pub const VIRTIO_GPU_CMD_MOVE_CURSOR: u32 = 0x0301;

/// Query commands (in 2D range since the 0x09xx draft was renumbered)
pub const VIRTIO_GPU_CMD_GET_CAPSET_INFO: u32 = 0x0108;
pub const VIRTIO_GPU_CMD_GET_CAPSET: u32 = 0x0109;
pub const VIRTIO_GPU_CMD_GET_EDID: u32 = 0x010a;

// ============================================================================
// VirtIO-GPU Formats
// ============================================================================

/// 2D Resource pixel formats (VirtIO 1.0 §5.7.6.8)
pub const VIRTIO_GPU_FORMAT_B8G8R8A8_UNORM: u32 = 1;
pub const VIRTIO_GPU_FORMAT_B8G8R8X8_UNORM: u32 = 2;

/// Maximum number of scanouts supported by VirtIO-GPU
pub const VIRTIO_GPU_MAX_SCANOUTS: usize = 16;

/// How many capset slots we are willing to probe.
///
/// The virtio-gpu *spec* does not define a capset count -- QEMU's
/// `VIRTIO_GPU_MAX_CAPSETS` is host-internal and absent from the uapi header --
/// so there is no spec value to defer to here. What we can bound against is our
/// own enumeration depth, which is 8. Binding the index to that makes it
/// impossible for any caller, present or future, to walk past the slots we
/// actually probe.
pub const CAPSET_PROBE_LIMIT: u32 = 8;

// ============================================================================
// VirtIO-GPU Header Structures (C-compatible)
// ============================================================================

/// Standard control header prefixing every request and response.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VirtioGpuCtrlHdr {
    pub hdr_type: u32,
    pub flags: u32,
    pub fence_id: u64,
    pub ctx_id: u32,
    pub ring_idx: u8,
    pub padding: [u8; 3],
}

/// 2D rectangle describing screen coordinates and dimensions.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VirtioGpuRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// One scanout entry: `struct virtio_gpu_display_one`.
///
/// EIGHT le32 = 32 bytes: x, y, width, height, flag, type, physical_width,
/// physical_height.
///
/// This was previously modelled as a 24-byte `{enabled, flags, rect}` with no
/// `num_modes` in the enclosing struct. Both halves were wrong, and they
/// compounded: the header is 24 bytes and the spec puts `le32 num_modes`
/// immediately after it, so reading `pmodes[0]` at offset 24 meant our `enabled`
/// field was actually `num_modes` -- which is 0 on this host, hence "OK but no
/// enabled pmode" on every boot. The element being 24 rather than 32 also
/// walked every subsequent mode at the wrong stride.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VirtioGpuDisplayOne {
    pub rect: VirtioGpuRect,
    /// `VIRTUIO_GPU_MODE_F_ENABLED` (bit 0) is what says the mode is active.
    pub flag: u32,
    pub type_: u32,
    pub physical_width: u32,
    pub physical_height: u32,
}

impl VirtioGpuDisplayOne {
    pub const SIZE: usize = 32;
    pub const MODE_F_ENABLED: u32 = 1 << 0;
    pub fn enabled(&self) -> bool {
        self.flag & Self::MODE_F_ENABLED != 0
    }
}

/// `struct virtio_gpu_resp_display_info`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct VirtioGpuRespDisplayInfo {
    pub hdr: VirtioGpuCtrlHdr,
    /// Immediately after the 24-byte header. Its absence is why every parse
    /// of this response has been off by one word.
    pub num_modes: u32,
    pub modes: [VirtioGpuDisplayOne; VIRTIO_GPU_MAX_SCANOUTS],
}

/// Command struct: Create a 2D host resource.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VirtioGpuResourceCreate2d {
    pub hdr: VirtioGpuCtrlHdr,
    pub resource_id: u32,
    pub format: u32,
    pub width: u32,
    pub height: u32,
}

/// Command struct: Unreference / destroy a host resource.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VirtioGpuResourceUnref {
    pub hdr: VirtioGpuCtrlHdr,
    pub resource_id: u32,
    pub _pad: u32,
}

/// Command struct: Attach a host resource to a scanout output.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VirtioGpuSetScanout {
    pub hdr: VirtioGpuCtrlHdr,
    pub r: VirtioGpuRect,
    pub scanout_id: u32,
    pub resource_id: u32,
}

/// Command struct: Flush host resource modifications to the display window.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VirtioGpuResourceFlush {
    pub hdr: VirtioGpuCtrlHdr,
    pub r: VirtioGpuRect,
    pub resource_id: u32,
    pub _pad: u32,
}

/// Command struct: Transfer pixel data from guest backing memory to host 2D resource.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VirtioGpuTransferToHost2d {
    pub hdr: VirtioGpuCtrlHdr,
    pub r: VirtioGpuRect,
    pub offset: u64,
    pub resource_id: u32,
    pub _pad: u32,
}

/// Command struct: Attach guest memory pages as backing store for a resource.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VirtioGpuResourceAttachBacking {
    pub hdr: VirtioGpuCtrlHdr,
    pub resource_id: u32,
    pub nr_entries: u32,
}

/// Memory entry descriptor describing a guest physical memory slice.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VirtioGpuMemEntry {
    pub addr: u64,
    pub length: u32,
    pub _pad: u32,
}

/// Command struct: Create a guest-backed or host-backed blob resource.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VirtioGpuResourceCreateBlob {
    pub hdr: VirtioGpuCtrlHdr,
    pub resource_id: u32,
    pub blob_mem: u32,
    pub blob_flags: u32,
    pub nr_entries: u32,
    pub blob_id: u64,
    pub size: u64,
}

/// Command struct: map a host blob into the hostmem window at our offset.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VirtioGpuResourceMapBlob {
    pub hdr: VirtioGpuCtrlHdr,
    pub resource_id: u32,
    pub _pad: u32,
    pub offset: u64,
}

/// Command struct: Set scanout with explicit framebuffer metadata (blob resources).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VirtioGpuSetScanoutBlob {
    pub hdr: VirtioGpuCtrlHdr,
    pub r: VirtioGpuRect,
    pub scanout_id: u32,
    pub resource_id: u32,
    pub width: u32,
    pub height: u32,
    pub format: u32,
    pub _pad: u32,
    /// [4] plane strides in bytes; plane 0 = pitch
    pub strides: [u32; 4],
    /// [4] plane offsets from start of backing
    pub offsets: [u32; 4],
}

/// `virtio_gpu_cursor_pos` from <linux/virtio_gpu.h> (part of the
/// update/move-cursor commands).
///
/// `scanout_id` is the **first** field of the position, not a member of
/// `virtio_gpu_update_cursor`. The kernel previously modelled the position as
/// {x, y, pad} and then carried a stray `scanout_id` on the update struct,
/// which is not the wire layout at all: `update_cursor` is
/// {hdr, pos, resource_id, hot_x, hot_y, padding} = 56 bytes, and this code was
/// emitting 48.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VirtioGpuPosition {
    pub scanout_id: u32,
    pub x: u32,
    pub y: u32,
    pub _pad: u32,
}

/// `virtio_gpu_update_cursor` from <linux/virtio_gpu.h>: 56 bytes. Shows or
/// updates the hardware cursor image and position.
///
/// The hotspot and trailing padding are not decoration — the host reads them,
/// and omitting them shifts every following field. Found by
/// scripts/audit-virtio-gpu-abi.py, which diffs these layouts against the uapi
/// header; see that script for why the check exists.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VirtioGpuUpdateCursor {
    pub hdr: VirtioGpuCtrlHdr,
    pub pos: VirtioGpuPosition,
    /// Update only: the resource holding the new cursor image.
    pub resource_id: u32,
    pub hot_x: u32,
    pub hot_y: u32,
    pub _pad: u32,
}

/// Builds the `UPDATE_CURSOR` command (bind/hide an image at a position).
///
/// The hotspot is clamped to the cursor image: VirtIO-GPU caps it at 64x64
/// (`<linux/virtio_gpu.h>`), so 63 is the last coordinate that can name a
/// pixel, and an unclamped client value would otherwise claim an offset the
/// image does not have.
pub fn cursor_update_cmd(
    resource_id: u32,
    scanout_id: u32,
    x: u32,
    y: u32,
    hot_x: u32,
    hot_y: u32,
) -> VirtioGpuUpdateCursor {
    VirtioGpuUpdateCursor {
        hdr: VirtioGpuCtrlHdr { hdr_type: VIRTIO_GPU_CMD_UPDATE_CURSOR, ..Default::default() },
        // `scanout_id` belongs to the position, not to the command itself.
        pos: VirtioGpuPosition { scanout_id, x, y, _pad: 0 },
        resource_id,
        hot_x: hot_x.min(63),
        hot_y: hot_y.min(63),
        _pad: 0,
    }
}

/// Builds the `MOVE_CURSOR` command: reposition the already-bound cursor.
///
/// No resource and no hotspot travel -- the host keeps the image and hotspot
/// from the last `UPDATE_CURSOR`, which is why this is a distinct command
/// rather than an update with `resource_id = 0`.
pub fn cursor_move_cmd(scanout_id: u32, x: u32, y: u32) -> VirtioGpuUpdateCursor {
    VirtioGpuUpdateCursor {
        hdr: VirtioGpuCtrlHdr { hdr_type: VIRTIO_GPU_CMD_MOVE_CURSOR, ..Default::default() },
        pos: VirtioGpuPosition { scanout_id, x, y, _pad: 0 },
        resource_id: 0,
        hot_x: 0,
        hot_y: 0,
        _pad: 0,
    }
}

/// Command struct: Query a capset's size/version.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VirtioGpuGetCapsetInfo {
    pub hdr: VirtioGpuCtrlHdr,
    pub capset_index: u32,
    pub _pad: u32,
}

/// Response payload for GET_CAPSET_INFO.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VirtioGpuRespCapsetInfo {
    pub hdr: VirtioGpuCtrlHdr,
    pub capset_id: u32,
    pub capset_version: u32,
    pub capset_size: u32,
    pub padding: u32,
}

/// Command struct: Fetch a capset's raw data.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VirtioGpuGetCapset {
    pub hdr: VirtioGpuCtrlHdr,
    pub capset_id: u32,
    pub capset_version: u32,
}

/// Command struct: Fetch a connected display's EDID block.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VirtioGpuGetEdid {
    pub hdr: VirtioGpuCtrlHdr,
    pub scanout_id: u32,
    pub _pad: u32,
}

/// Response payload for GET_EDID.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct VirtioGpuRespEdid {
    pub hdr: VirtioGpuCtrlHdr,
    pub size: u32,
    pub _pad: u32,
    pub edid: [u8; 1024],
}

// ============================================================================
// VirtIO-GPU 3D Header Structures
// ============================================================================

/// 3D box describing a sub-volume in 3D resources.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VirtioGpuBox {
    pub x: u32,
    pub y: u32,
    pub z: u32,
    pub w: u32,
    pub h: u32,
    pub d: u32,
}

/// Command struct: Create a 3D rendering context (VirGL / Venus).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct VirtioGpuCtxCreate {
    pub hdr: VirtioGpuCtrlHdr,
    pub nlen: u32,
    pub context_init: u32,
    pub debug_name: [u8; 64],
}

impl Default for VirtioGpuCtxCreate {
    fn default() -> Self {
        Self {
            hdr: VirtioGpuCtrlHdr::default(),
            nlen: 0,
            context_init: 0,
            debug_name: [0; 64],
        }
    }
}

/// Command struct: Destroy a 3D rendering context.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VirtioGpuCtxDestroy {
    pub hdr: VirtioGpuCtrlHdr,
}

/// Command struct: Attach or detach a resource to/from a 3D context.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VirtioGpuCtxResource {
    pub hdr: VirtioGpuCtrlHdr,
    pub resource_id: u32,
    pub _pad: u32,
}

/// Command struct: Create a 3D host resource (textures, buffers, render targets).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VirtioGpuResourceCreate3d {
    pub hdr: VirtioGpuCtrlHdr,
    pub resource_id: u32,
    pub target: u32,
    pub format: u32,
    pub bind: u32,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub array_size: u32,
    pub last_level: u32,
    pub nr_samples: u32,
    pub flags: u32,
    pub _pad: u32,
}

/// Command struct: Transfer data to/from 3D host resource.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VirtioGpuTransferHost3d {
    pub hdr: VirtioGpuCtrlHdr,
    pub box_: VirtioGpuBox,
    pub offset: u64,
    pub resource_id: u32,
    pub level: u32,
    pub stride: u32,
    pub layer_stride: u32,
}

/// Command struct: Submit a 3D command stream to a rendering context.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VirtioGpuCmdSubmit3d {
    pub hdr: VirtioGpuCtrlHdr,
    pub size: u32,
    pub _pad: u32,
}

// ============================================================================
// VirtIO-GPU Driver Struct
// ============================================================================

/// VirtIO-GPU 2D Driver instance managing device state and queues.
/// One in-flight command's private DMA buffers.
pub struct SlotBuf {
    pub cmd: DmaBuf,
    pub resp: DmaBuf,
}

/// Exact count of 3D submits currently outstanding.
///
/// Module-level rather than a struct field so the 1ms timer tick can ask "is
/// there anything to reap?" WITHOUT taking `GLOBAL_VIRTIO_GPU`. That lock is
/// the one the compositor contends on for every flip; a per-tick poll that
/// grabbed it would be a self-inflicted stall. One relaxed word load is free.
///
/// While submits are synchronous this is non-zero only for the duration of one
/// `wait_for`, so the reaper usually finds nothing -- which is correct and
/// harmless. It becomes load-bearing the moment a submitter stops waiting.
static INFLIGHT: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Lock-free "is any 3D submit outstanding?" for the timer tick.
///
/// Deliberately a free function over the module static, not a method on the
/// driver: the caller must be able to ask without holding the device lock.
pub fn any_inflight() -> bool {
    INFLIGHT.load(core::sync::atomic::Ordering::Relaxed) != 0
}

// ── Parked completion wait for the synchronous submit path ─────────────────
//
// `submit_3d` waits for its head to retire while holding `GLOBAL_VIRTIO_GPU`
// (the caller's guard). The legacy wait is a `spin_loop` poll of the used ring
// with interrupts masked, so a slow host burns a core for the whole submit.
// This replaces that tail with a bounded `Sleep` park, mirroring the validated
// virtio-blk shape (`blk.rs::wait_head`): the waiter keeps the device lock,
// re-checks its own head after every wake, and the park is bounded by a timer
// deadline, so liveness never depends on the wake.
//
// Why the waiter can park while holding the lock: the park registers a timer
// deadline BEFORE the yield (`tasks::block_current_thread` ->
// `time::register_wait_deadline`), and the wheel is serviced in interrupt
// context, which never needs `GLOBAL_VIRTIO_GPU`. The counterpart paths that
// do touch the lock from a tick/idle context are `try_lock`-only
// (`virtgpu::reap_gpu_fences`). `virtgpu::drain_deferred_submits` does take the
// lock blocking, which is why parking is additionally gated on there being a
// second CPU (see `gpu_wait_parkable`).
//
// The IRQ half: the device's INTx line, once routed, runs `virtio_gpu_irq`,
// which only acks the ISR and deposits the parked tid in a deferred-wake slot
// (`tasks::request_deferred_wake`, lock-free, AGENTS §1 COM1 discipline).
// The idle service performs the real wake. That is a latency optimisation --
// the Sleep slice is the liveness guarantee, so a lost wake costs one slice.

/// Tid of the thread parked in the bounded submit wait (0 = none).
///
/// Published by `tasks::WaiterSlotGuard` for the duration of the park loop and
/// read lock-free by the INTx handler. Tids are monotonic and never reused, so
/// a stale value can only fail to match.
static GPU_WAITER_TID: AtomicU64 = AtomicU64::new(0);

/// `VirtQueue::last_used` snapshot published by the waiter before each park.
///
/// The INTx handler compares the device-written used index against this to
/// decide whether a completion is waiting. A stale value only causes a
/// spurious wake (the waiter re-checks the ring and re-parks).
static GPU_LAST_USED: AtomicU32 = AtomicU32::new(0);

/// Used-ring DMA virtual address, published once by `probe`.
static GPU_USED_BASE: AtomicU64 = AtomicU64::new(0);

/// Control-queue size, published once by `probe` (used-ring slot mask).
static GPU_QUEUE_SIZE: AtomicU32 = AtomicU32::new(0);

/// ISR config byte mapping, published once by `probe`; reading it acks the
/// device's interrupt.
static GPU_ISR_BASE: AtomicU64 = AtomicU64::new(0);

/// PCI INTx GSI from config space 0x3C (`u32::MAX` = none reported).
static GPU_IRQ_GSI: AtomicU32 = AtomicU32::new(u32::MAX);

/// INTx routing attempted (routing runs lazily at the first parkable wait,
/// because PCI probing precedes IOAPIC initialisation).
static GPU_IRQ_TRIED: AtomicBool = AtomicBool::new(false);

/// INTx handler registered on a shared-pool vector.
static GPU_IRQ_ROUTED: AtomicBool = AtomicBool::new(false);

/// Normal completions retire within the fast spin; the park is for the tail.
/// Same 100k budget as virtio-blk's `FAST_SPINS`.
const GPU_FAST_SPINS: u32 = 100_000;

/// One park slice (ticks, 1 ms each). Short enough that the waiter re-checks
/// the ring promptly even with no IRQ wake; the IRQ converts it to immediate.
const GPU_PARK_SLICE_TICKS: u64 = 2;

/// Total bound on the parked phase, in ticks (30 s). Matches the execbuffer
/// fence waiter (`virtgpu::wait_for_fence_outcome`) so the synchronous
/// fallback never times out earlier than the asynchronous path would. The
/// slice bound above is what keeps the CPU available; this only bounds a
/// wedged host.
const GPU_PARK_TIMEOUT_TICKS: u64 = 30_000;

/// Preferred shared-pool vector: net keeps 0x60 and blk 0x61 by legacy
/// reservation, so the GPU asks for the next entry. Only a hint --
/// `ioapic_request_shared_irq` joins the line's live vector when one exists.
const GPU_IRQ_VECTOR: u8 = crate::interrupts::SHARED_IRQ_VECTOR_FIRST + 2;

fn gpu_now_ticks() -> u64 {
    crate::time::TICKS.load(Ordering::Relaxed) as u64
}

fn publish_gpu_last_used(queue: &VirtQueue) {
    GPU_LAST_USED.store(u32::from(queue.last_used), Ordering::Relaxed);
}

/// Lock-free completion peek for the INTx handler.
///
/// Mirrors `blk::blk_completion_peek` minus the outstanding-head mask: any
/// unconsumed used entry is worth a wake (the waiter re-checks its own head
/// and re-parks on a mismatch, so a false positive is harmless).
fn gpu_completion_pending() -> bool {
    let base = GPU_USED_BASE.load(Ordering::Relaxed);
    let size = GPU_QUEUE_SIZE.load(Ordering::Relaxed);
    if base == 0 || size == 0 {
        return false;
    }
    let last = GPU_LAST_USED.load(Ordering::Relaxed) as u16;
    // SAFETY: `base` is the used-ring DMA virtual address published by
    // `probe` from the driver's own `VirtQueue` before any INTx route is
    // armed (and the queue outlives the boot), `+ 2` is the aligned
    // device-written `used_idx` u16, and the read is volatile -- a peek
    // only, nothing is consumed or written.
    let used_idx = unsafe { read_volatile((base + 2) as *const u16) };
    used_idx != last
}

/// Shared-line chain member for the virtio-gpu INTx line.
///
/// Runs in interrupt-gate context (IF=0, no locks held, the shared dispatcher
/// owns the EOI and the swapgs pair). It must stay lock-free: the parked
/// submitter holds `GLOBAL_VIRTIO_GPU`, so anything that takes that lock here
/// would deadlock against the very waiter this wake targets.
fn virtio_gpu_irq() -> bool {
    let isr_base = GPU_ISR_BASE.load(Ordering::Relaxed);
    if isr_base == 0 {
        return false;
    }
    // SAFETY: isr_base is this device's ISR config BAR mapping, published by
    // `probe` from the virtio PCI capability. Reading the byte acks the
    // device interrupt (virtio 1.0 §4.1.4.4).
    let isr = unsafe { read_volatile(isr_base as *const u8) };
    if isr & 1 == 0 {
        return false;
    }
    if gpu_completion_pending() {
        crate::tasks::request_deferred_wake(GPU_WAITER_TID.load(Ordering::Relaxed));
    }
    true
}

/// Route the GPU INTx line through the shared-IRQ registry, once.
///
/// Called from the park path while holding `GLOBAL_VIRTIO_GPU` with interrupts
/// masked, so the IOAPIC lock cannot be taken behind this lock by an
/// interrupt; nothing in the tree takes `GLOBAL_VIRTIO_GPU` under the IOAPIC
/// lock. Failure is non-fatal: the Sleep slice alone bounds the wait.
fn ensure_gpu_irq_routed() {
    if GPU_IRQ_ROUTED.load(Ordering::Relaxed) || GPU_IRQ_TRIED.swap(true, Ordering::Relaxed) {
        return;
    }
    let gsi = GPU_IRQ_GSI.load(Ordering::Relaxed);
    if gsi > u32::from(u8::MAX) || GPU_ISR_BASE.load(Ordering::Relaxed) == 0 {
        return;
    }
    let gsi = gsi as u8;
    let dest = crate::arch::x86_64::apic::lapic_id() as u8;
    let Some(vector) = crate::arch::x86_64::ioapic::ioapic_request_shared_irq(
        gsi,
        GPU_IRQ_VECTOR,
        dest,
        crate::arch::x86_64::ioapic::Polarity::ActiveLow,
        crate::arch::x86_64::ioapic::TriggerMode::Level,
    ) else {
        crate::dprintln!(
            "[virtio-gpu] intx gsi={} has no joinable shared vector; sleep-slice park only",
            gsi
        );
        return;
    };
    if !crate::interrupts::register_shared_irq_handler(vector, virtio_gpu_irq) {
        crate::dprintln!(
            "[virtio-gpu] intx vec={:#x} shared chain full; sleep-slice park only",
            vector
        );
        return;
    }
    let back = crate::arch::x86_64::ioapic::ioapic_get_redirection(gsi);
    if back.vector == vector && !back.masked {
        GPU_IRQ_ROUTED.store(true, Ordering::Relaxed);
        crate::dprintln!("[virtio-gpu] intx routed gsi={} vec={:#x}", gsi, vector);
    } else {
        crate::dprintln!(
            "[virtio-gpu] intx route verify failed gsi={} vec={:#x} (got {:?}); sleep-slice park only",
            gsi,
            vector,
            back
        );
    }
}

/// True only where parking is meaningful AND cannot wedge the timer wheel.
///
/// The first two terms are virtio-blk's selection
/// (`THREADS_ACTIVE` && a current thread): early boot and IRQ/tick contexts
/// keep the legacy spin. The third is GPU-specific: the parked submitter
/// holds `GLOBAL_VIRTIO_GPU`, and `virtgpu::drain_deferred_submits` acquires
/// that same lock blocking from the idle loop. On one CPU that can leave the
/// only core spinning with interrupts masked, and `TICKS` -- advanced only by
/// CPU0's tick -- would freeze, so the Sleep deadline could never expire.
/// With a second CPU online the parked waiter can be scheduled there.
fn gpu_wait_parkable() -> bool {
    crate::tasks::THREADS_ACTIVE.load(Ordering::Relaxed)
        && crate::tasks::current_thread().is_some()
        && crate::smp::CPU_COUNT.load(Ordering::Relaxed) >= 2
}

/// Exit-teardown force-release: a thread can die while parked in
/// `submit_3d` (the zombie exit inside `tasks::block_current_thread`),
/// abandoning the `GLOBAL_VIRTIO_GPU` guard held in its syscall frame --
/// guards never drop on a divergent exit. Without this the device and
/// every later DRM ioctl wedge forever (AGENTS §16.16).
///
/// Mirrors `blk::release_blkdev_if_holder` (`blk.rs:246-253`), but
/// `GLOBAL_VIRTIO_GPU` is a plain `SpinLock`, which has no
/// `release_if_holder` (that is a `SleepMutex` API): the guard's release is
/// reproduced with `force_unlock` after proving this thread is the holder.
/// The caller is `tasks::exit_thread_internal`.
pub fn release_gpudev_if_holder(tid: u64) {
    // Clear the waiter publication first so the INTx path stops queueing
    // wakes for a dead tid. CAS on the dying tid: tids are monotonic and
    // never reused, so this can never clobber a live waiter's slot.
    let _ = GPU_WAITER_TID.compare_exchange(tid, 0, Ordering::Relaxed, Ordering::Relaxed);
    if tid == 0 || GLOBAL_VIRTIO_GPU.holder_tid() != tid {
        return;
    }
    // SAFETY: `holder_tid == tid` proves the only guard owning this lock
    // belongs to `tid`, and `tid` is the exiting thread -- its frame is
    // abandoned, so that guard's Drop can never run and no other thread can
    // acquire the lock while `is_locked` stays set. Clearing `is_locked`
    // hands the lock to the next waiter exactly once, mirroring the
    // release half of `SpinLockGuard::drop`. Its holder metadata is left
    // stale (there is no public API to clear it); the next successful
    // acquire overwrites it. Interrupt restore is `SpinLockGuard::drop`'s
    // job and the dying frame's `saved_interrupt_state` is gone with it --
    // the next dispatched thread restores its own flags via iretq.
    unsafe { GLOBAL_VIRTIO_GPU.force_unlock() };
}

// ── Completion-classification instrumentation ───────────────────────────────
//
// Sizes the "unconfirmed completion" population before the resolution policy
// changes (artifacts/virtgpu-parity/FIX-PLAN2.md #1). Counters only: an
// unconfirmed completion still resolves as success today, and nothing here
// feeds a decision. TEMP-DIAG -- remove with the other submit traces once the
// policy lands.
//
// Population: fence-bearing completions drained by `reap_all_completions`
// (`requested != 0`). A submit that its own synchronous waiter consumed never
// reaches the reaper and is not counted; the question the policy asks is about
// the async path, which is exactly what the reaper sees.
pub static REAP_SEEN: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// The host echoed the exact fence id we requested (OK response).
pub static REAP_CONFIRMED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// OK response with no echo at all (no FLAG_FENCE, or fence id 0).
pub static REAP_UNCONFIRMED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// OK response carrying FLAG_FENCE and a *different* nonzero fence id.
pub static REAP_ECHO_MISMATCH: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);
/// The used-ring entry said the host wrote zero bytes (no response at all).
pub static REAP_USED_LEN_ZERO: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);
/// The host echoed a fence but a different ctx_id than the head requested.
pub static REAP_CTX_MISMATCH: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

/// Sum of all counters at the last printed line. Every counter is monotonic,
/// so the sum changes iff at least one of them did -- a change detector that
/// costs no extra atomic per event.
static REAP_DIAG_SUM: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Classify one drained completion into the counters above.
///
/// Mirrors the resolution branches in `reap_all_completions` (same
/// conditions) -- that is the point: the counters describe the population the
/// policy decision will act on. `ok` is `classify_response(hdr_type) ==
/// RespClass::OkNoData`; `req_ctx` is the head's recorded context, read before
/// the reaper clears it.
fn note_retired(
    ok: bool,
    requested: u64,
    echo_flags: u32,
    echo_id: u64,
    echo_ctx: u32,
    req_ctx: u32,
    used_len: u32,
) {
    use core::sync::atomic::Ordering::Relaxed;
    if requested == 0 {
        return;
    }
    REAP_SEEN.fetch_add(1, Relaxed);
    if used_len == 0 {
        REAP_USED_LEN_ZERO.fetch_add(1, Relaxed);
    }
    // QEMU copies ctx_id into the response only when the request carried
    // FLAG_FENCE (virtio-gpu.c:175-179), so a ctx comparison is meaningful
    // only when the response echoes the flag. Checked before the id
    // comparison: a matching id from a foreign context is exactly the
    // stale-response shape this corroboration is for.
    let echoed = echo_flags & VIRTIO_GPU_FLAG_FENCE != 0;
    if echoed && echo_ctx != req_ctx {
        REAP_CTX_MISMATCH.fetch_add(1, Relaxed);
    }
    if !ok {
        // Error-status class: it has no counter of its own; the diag derives
        // it as `seen - (confirmed + unconfirmed + mismatch)`.
        return;
    }
    if echoed && echo_id == requested {
        REAP_CONFIRMED.fetch_add(1, Relaxed);
    } else if echoed && echo_id != 0 {
        REAP_ECHO_MISMATCH.fetch_add(1, Relaxed);
    } else {
        REAP_UNCONFIRMED.fetch_add(1, Relaxed);
    }
}

/// Print the counters when they changed since the last print.
///
/// Called from `virtgpu::reap_gpu_fences` -- the existing periodic site (1 ms
/// timer tick; the parked waiter and the pre-submit path re-run it
/// opportunistically). Silent unless a completion was classified, so an idle
/// desktop produces nothing.
pub fn print_completion_diag() {
    use core::sync::atomic::Ordering::Relaxed;
    let seen = REAP_SEEN.load(Relaxed);
    let confirmed = REAP_CONFIRMED.load(Relaxed);
    let unconfirmed = REAP_UNCONFIRMED.load(Relaxed);
    let mismatch = REAP_ECHO_MISMATCH.load(Relaxed);
    let len0 = REAP_USED_LEN_ZERO.load(Relaxed);
    let ctx_mismatch = REAP_CTX_MISMATCH.load(Relaxed);
    let sum = seen + confirmed + unconfirmed + mismatch + len0 + ctx_mismatch;
    let last = REAP_DIAG_SUM.load(Relaxed);
    // Compare-exchange so exactly one CPU prints a given change; a loser
    // prints nothing (the winner's line already covers it).
    if sum == last || REAP_DIAG_SUM.compare_exchange(last, sum, Relaxed, Relaxed).is_err() {
        return;
    }
    // The four resolution classes are mutually exclusive and sum to `seen`.
    let failed = seen.saturating_sub(confirmed + unconfirmed + mismatch);
    crate::dprintln!(
        "[reap-stat] seen={} confirmed={} unconfirmed={} mismatch={} failed={} len0={} ctx_mismatch={}",
        seen,
        confirmed,
        unconfirmed,
        mismatch,
        failed,
        len0,
        ctx_mismatch
    );
}

// ── Vblank clock ─────────────────────────────────────────────────────────────
//
// The display has no vblank IRQ. The DRM core queues a vblank event at flip
// time (`drm/mod.rs:queue_flip_event`), and that is the only vblank edge the
// system has -- so it doubles as the clock: the event sequence is the vblank
// counter and the event timestamp is the vblank time. `record_vblank` is
// called from there; `current_vblank` is read by WAIT_VBLANK
// (`drm/virtgpu.rs`), which reports it without ever blocking.
static VBLANK_SEQUENCE: AtomicU32 = AtomicU32::new(0);
static VBLANK_TIMESTAMP_NS: core::sync::atomic::AtomicI64 =
    core::sync::atomic::AtomicI64::new(0);

/// Record one vblank edge: the DRM event sequence and its timestamp (ns).
///
/// Timestamp first, then the sequence with `Release`, so a reader that sees
/// sequence N with `Acquire` also sees that edge's timestamp -- never a newer
/// sequence paired with an older time.
pub fn record_vblank(sequence: u32, timestamp_ns: i64) {
    VBLANK_TIMESTAMP_NS.store(timestamp_ns, Ordering::Relaxed);
    VBLANK_SEQUENCE.store(sequence, Ordering::Release);
}

/// `(sequence, tv_sec, tv_usec)` of the last recorded vblank edge.
///
/// `(0, 0, 0)` before the first flip: there has been no vblank yet, and
/// inventing one from the wall clock would be a lie a client could not
/// distinguish from a missed frame.
pub fn current_vblank() -> (u32, i64, i64) {
    let sequence = VBLANK_SEQUENCE.load(Ordering::Acquire);
    let ns = VBLANK_TIMESTAMP_NS.load(Ordering::Relaxed);
    (
        sequence,
        ns.div_euclid(1_000_000_000),
        ns.rem_euclid(1_000_000_000) / 1000,
    )
}

pub struct VirtioGpuDriver {
    /// MMIO virtual address of GPU config space
    pub config_bar: usize,
    /// MMIO virtual address for control queue notify register
    pub ctrl_queue_notify: usize,
    /// Active display width detected from GET_DISPLAY_INFO
    pub width: u32,
    /// Active display height detected from GET_DISPLAY_INFO
    pub height: u32,
    /// Host negotiated VIRTIO_GPU_F_RESOURCE_BLOB
    pub has_resource_blob: bool,
    /// Host negotiated VIRTIO_GPU_F_BLOB_ALIGNMENT (bit 5) -- an *independent*
    /// feature from RESOURCE_BLOB (bit 3).
    ///
    /// Upstream gates `VIRTGPU_PARAM_BLOB_ALIGNMENT` on this, not on
    /// `has_resource_blob` (`virtgpu_kms.c:219` vs `:245-249`), and answers
    /// `-ENOENT` when it is absent. Conflating the two made a device with blob
    /// support but no alignment reporting claim the feature with value 0 --
    /// and a client computing `ALIGN(size, 0)` gets undefined behaviour.
    pub has_blob_alignment: bool,
    /// Alignment the host requires of blob sizes.
    ///
    /// Read from the 5th `__le32` of `struct virtio_gpu_config`
    /// (`<linux/virtio_gpu.h>`: events_read, events_clear, num_scanouts,
    /// num_capsets, blob_alignment -- offset 16) when
    /// `VIRTIO_GPU_F_BLOB_ALIGNMENT` was negotiated. A host that reports 0,
    /// a non-power-of-two, or a sub-page value gets the page fallback: guest
    /// blob backing is page-granular, so 4096 is the alignment we can always
    /// honour and any larger host value is rounded up to by the client.
    pub blob_alignment: u32,
    /// Host negotiated VIRTIO_GPU_F_EDID
    pub has_edid: bool,
    /// Host negotiated VIRTIO_GPU_F_VIRGL (3D hardware acceleration)
    pub has_virgl: bool,
    /// This driver implements VIRTGPU_CONTEXT_INIT; exposed via GETPARAM.
    pub has_context_init: bool,
    /// Host negotiated VIRTIO_GPU_F_RESOURCE_UUID (cross-device resource
    /// sharing); exposed via VIRTGPU_PARAM_CROSS_DEVICE.
    pub has_resource_assign_uuid: bool,
    /// Venus hostmem window for HOST3D blob mappings, located through the
    /// virtio shared-memory PCI capability (BAR + offset + length), with the
    /// legacy BAR-4 assumption only as a fallback when the capability is
    /// absent. Recorded, never ioremapped here — mmap_device maps on demand.
    pub hostmem_base: Option<shared::memory::address::PhysAddr>,
    pub hostmem_len: usize,
    /// Bump allocator cursor (guest-chosen offsets) into the hostmem window.
    pub hostmem_next: u64,
    /// Freed hostmem ranges `(offset, len)`, sorted by offset and coalesced.
    ///
    /// A HOST3D blob's window range is returned here when its resource is
    /// unref'd: QEMU unmaps the blob inside RESOURCE_UNREF
    /// (`virtio_gpu_virgl_resource_unref` -> `virtio_gpu_virgl_unmap_resource_blob`),
    /// so the guest-side range is free once that command is queued. Without
    /// this list `hostmem_next` only ever grew and blob churn exhausted BAR4
    /// (gfx-parity §5 B1).
    hostmem_free_list: Vec<(u64, u64)>,
    /// Window ranges currently owned by a resource id: `(rid, offset, len)`.
    /// An entry exists exactly once per successful allocation and is removed
    /// exactly once by `hostmem_free`, which is what makes the window
    /// accounting balance rather than double-free.
    hostmem_owners: Vec<(u32, u64, u64)>,
    /// Control virtqueue for submitting GPU commands
    ctrl_queue: Option<VirtQueue>,
    /// Cursor virtqueue (queue 1) for the hardware cursor plane
    cursor_queue: Option<VirtQueue>,
    /// DMA buffer for command submission
    /// Per-in-flight buffer slots, indexed by descriptor head.
    ///
    /// Linux allocates a `virtio_gpu_vbuffer` per command from a free list
    /// (`virtio_gpu_alloc_cmd`), each carrying its OWN command and response
    /// buffer. We had exactly one shared pair, which is safe only because the
    /// submit path blocked: a second command in flight would overwrite the
    /// first's command buffer and its response slot.
    ///
    /// Grown lazily -- slots are allocated on first use of that head, so the
    /// synchronous path (which always uses head 0) costs one pair, exactly as
    /// before. This is the prerequisite for a non-blocking submit; it is not
    /// itself the async change.
    slot_bufs: [Option<SlotBuf>; crate::drivers::virtio::MAX_INFLIGHT],
    cmd_buf: Option<DmaBuf>,
    /// DMA buffer for command responses
    resp_buf: Option<DmaBuf>,
    /// DMA buffer for memory entry descriptors
    mem_entry_buf: Option<DmaBuf>,
    /// Context that owns each in-flight submit, indexed by descriptor head.
    ///
    /// The reaper reports these so the DRM layer can clear that context's
    /// "busy" mark, which is what releases any submit deferred behind it.
    head_ctx: [u32; crate::drivers::virtio::MAX_INFLIGHT],
    /// Fence id requested by the submit occupying each head (0 = none).
    /// The reaper needs the *requested* id to resolve the parked waiter
    /// even when the host's error response carries no fence id.
    head_fence: [u64; crate::drivers::virtio::MAX_INFLIGHT],
    /// Whether this head contributed one to `INFLIGHT`.
    ///
    /// Only the 3D submit paths (`submit_3d`, `submit_3d_async`) increment the
    /// counter; the synchronous control-queue commands (`send_command` and
    /// friends, via `push_wait_alloc`) do not. The reaper pops used-ring
    /// entries for *both*, so an unconditional decrement lets a late
    /// completion of a timed-out `send_command` head drive the counter under
    /// zero (wrapping to `usize::MAX`) -- or, with a live 3D submit
    /// outstanding, down to zero early, which makes `any_inflight()` lie and
    /// the reaper skip the very completion the parked waiter needs.
    head_counted: [bool; crate::drivers::virtio::MAX_INFLIGHT],
    /// Device-written length of the most recent response (the used-ring `len`).
    pub last_used_len: u32,
    /// Scratch destination for `probe_rows`. Never used on the ordering path.
    probe_buf: Option<DmaBuf>,
}

/// Resources whose unref was deferred because they were still scanned out.
/// Reaped from `set_scanout` once the scanout moves elsewhere.
static PENDING_UNREF: SpinLock<alloc::vec::Vec<u32>> =
    SpinLock::named("PENDING_UNREF", alloc::vec::Vec::new());

/// `VIRTIO_PCI_CAP_SHARED_MEMORY_CFG` (virtio 1.0 §4.1.4.3): the vendor
/// capability describing the shared-memory region host-visible blobs live in.
const CAP_SHARED_MEMORY_CFG: u8 = 8;

/// Locate the virtio shared-memory capability: `(bar, offset, length)`.
///
/// The BAR is whatever the capability names -- not necessarily 4 -- and the
/// region starts at `offset` inside it with the capability's `length`. This is
/// the same capability Linux reads in `virtio_gpu_init` to find the hostmem
/// window (`virtgpu_kms.c:177-195`).
fn find_shared_memory_cap(addr: &PciAddress) -> Option<(u8, u32, u32)> {
    // SAFETY: PCI config-space reads on a device the caller has already
    // probed and enabled. `off` is a capability-list pointer from the device's
    // own config space; the loop is bounded so a malformed chain cannot spin.
    unsafe {
        if addr.read_config_u16(0x06) & (1 << 4) == 0 {
            return None; // no capability list
        }
        let mut off = u32::from(addr.read_config_u8(0x34));
        let mut steps = 0;
        while off != 0 && steps < 128 {
            steps += 1;
            if addr.read_config_u8(off) == super::CAP_ID_VNDR
                && addr.read_config_u8(off + 3) == CAP_SHARED_MEMORY_CFG
            {
                return Some((
                    addr.read_config_u8(off + 4),
                    addr.read_config_u32(off + 8),
                    addr.read_config_u32(off + 12),
                ));
            }
            off = u32::from(addr.read_config_u8(off + 1));
        }
    }
    None
}

/// Effective blob alignment: the host's reported value when it is usable,
/// the page size otherwise.
///
/// `VIRTIO_GPU_F_BLOB_ALIGNMENT` makes `virtio_gpu_config.blob_alignment`
/// meaningful, but a device may still report 0 (no opinion), a
/// non-power-of-two (unusable: alignment is applied with a modulo / mask),
/// or a sub-page value (dishonest: every guest blob backing is allocated in
/// whole pages). All three fall back to 4096 -- the alignment this driver
/// guaranteed before it read the config at all -- so a malformed config can
/// never be *stricter* than what the backing allocator can honour, nor
/// looser than a page.
fn blob_align(has_blob_alignment: bool, cfg: u32) -> u32 {
    if has_blob_alignment && cfg >= 4096 && cfg.is_power_of_two() {
        cfg
    } else {
        4096
    }
}

impl VirtioGpuDriver {
    /// Probes and initializes a VirtIO-GPU device at the given PCI address.
    ///
    /// # Safety
    /// Reads and writes PCI configuration registers and sets up virtqueues.
    pub fn probe(pci_addr: PciAddress) -> Option<Self> {
        let common_cap = find_cap(&pci_addr, CAP_COMMON_CFG)?;
        let notify_cap = find_cap(&pci_addr, CAP_NOTIFY_CFG)?;
        let device_cap = find_cap(&pci_addr, CAP_DEVICE_CFG)?;

        let mut bar_virts: [Option<VirtAddr>; 8] = [None; 8];
        let mut get_bar = |i: u8| -> Option<VirtAddr> {
            let idx = i as usize;
            if let Some(v) = bar_virts[idx] {
                return Some(v);
            }
            let (v, _) = pci_addr.map_bar(u32::from(i)).ok()?;
            bar_virts[idx] = Some(v);
            Some(v)
        };

        let common = CommonCfg::new(VirtAddr::new(
            get_bar(common_cap.bar)?.0 + u64::from(common_cap.offset),
        ));
        let notify = VirtAddr::new(get_bar(notify_cap.bar)?.0 + u64::from(notify_cap.offset));
        let device_cfg = VirtAddr::new(get_bar(device_cap.bar)?.0 + u64::from(device_cap.offset));

        unsafe { common.write_u8(REG_DEVICE_STATUS, STATUS_ACKNOWLEDGE) };

        let dev_hi = unsafe {
            common.write_u32(REG_DEVICE_FEATURE_SELECT, 1);
            common.read_u32(REG_DEVICE_FEATURE)
        };
        let dev_lo = unsafe {
            common.write_u32(REG_DEVICE_FEATURE_SELECT, 0);
            common.read_u32(REG_DEVICE_FEATURE)
        };
        if dev_hi & 1 == 0 {
            return None; // device lacks VIRTIO_F_VERSION_1
        }
        // Acknowledge VIRTIO_F_VERSION_1 plus the features we implement (including VirGL 3D).
        // Feature negotiation, per virtio_gpu_probe's `features[]`
        // (virtgpu_drv.c:171-185):
        //
        //   VIRTIO_GPU_F_VIRGL,          <-- only under #ifdef __LITTLE_ENDIAN
        //   VIRTIO_GPU_F_EDID,
        //   VIRTIO_GPU_F_RESOURCE_UUID,
        //   VIRTIO_GPU_F_RESOURCE_BLOB,
        //   VIRTIO_GPU_F_CONTEXT_INIT,
        //   VIRTIO_GPU_F_BLOB_ALIGNMENT,
        //
        // Two corrections to what this used to do:
        //
        // 1. `1 | ...` force-set bit 0 (VIRGL) unconditionally, i.e. we
        //    *requested* 3D acceleration whether or not the host offered it.
        //    virtio masks a requested bit the device did not offer out of the
        //    final set, but we then derived `has_virgl` from our own request,
        //    so a host without virgl would still be told we have it.
        // 2. Same error for `has_edid` and `has_resource_blob`: they were
        //    computed from `want`, not from what was actually negotiated. The
        //    negotiated set is `dev_features & driver_features`, so it can
        //    never contain a bit the device did not offer.
        //
        // VIRGL is still requested (we are little-endian, which is upstream's
        // condition), but now by *asking* rather than by asserting.
        // The masking rule is the translated `virtgpu_drv::negotiate`, stated
        // once and unit-tested, rather than an inline `dev_lo & (...)`. This is
        // the R3 fix: capability flags must come from the *negotiated* set, so
        // they can never claim a bit the device did not offer. `negotiate` is
        // what makes "requested" and "held" the same thing.
        //
        // BLOB_ALIGNMENT is now requested and honoured: it is an independent
        // bit from RESOURCE_BLOB, and we do enforce an alignment on blob sizes
        // (see `blob_alignment`). RESOURCE_UUID and CONTEXT_INIT are still not
        // requested -- we do not implement them.
        let driver_features = VIRTIO_GPU_F_VIRGL
            | VIRTIO_GPU_F_RESOURCE_BLOB
            | VIRTIO_GPU_F_EDID
            | VIRTIO_GPU_F_BLOB_ALIGNMENT;
        let want = crate::drivers::drm::virtgpu_drv::negotiate(dev_lo, driver_features);
        crate::dprintln!(
            "[virtio-gpu] dev_lo={:#x} dev_hi={:#x} driver={:#x} want={:#x} virgl={}",
            dev_lo, dev_hi, driver_features, want, want & VIRTIO_GPU_F_VIRGL != 0
        );
        unsafe {
            common.write_u32(REG_DRIVER_FEATURE_SELECT, 1);
            common.write_u32(REG_DRIVER_FEATURE, 1); // accept only VIRTIO_F_VERSION_1
            common.write_u32(REG_DRIVER_FEATURE_SELECT, 0);
            common.write_u32(REG_DRIVER_FEATURE, want);
        }

        unsafe {
            common.write_u8(
                REG_DEVICE_STATUS,
                STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
            );
        }
        let status = unsafe { common.read_u8(REG_DEVICE_STATUS) };
        if status & STATUS_FEATURES_OK == 0 {
            return None;
        }

        // Set up control virtqueue (queue 0)
        unsafe { common.write_u16(REG_QUEUE_SELECT, 0) };
        let queue = VirtQueue::new(&common, notify, notify_cap.notify_off_multiplier)?;
        unsafe { common.write_u16(REG_QUEUE_ENABLE, 1) };

        // Completion-wait plumbing (see the park section above): the used-ring
        // peek triple for the INTx handler, the ISR config mapping the handler
        // acks with, and the PCI INTx line. Routing happens lazily on the
        // first parkable submit -- IOAPIC initialisation runs after the PCI
        // scan that calls this probe.
        GPU_USED_BASE.store(queue.used.virt_addr().0, Ordering::Relaxed);
        GPU_QUEUE_SIZE.store(u32::from(queue.size), Ordering::Relaxed);
        publish_gpu_last_used(&queue);
        if let Some(isr_cap) = find_cap(&pci_addr, CAP_ISR_CFG) {
            if let Some(bar) = get_bar(isr_cap.bar) {
                GPU_ISR_BASE.store(bar.0 + u64::from(isr_cap.offset), Ordering::Relaxed);
            }
        }
        // SAFETY: PCI config-space read of the standard interrupt line/pin
        // dword (0x3C) on the device this probe was handed by the PCI scan.
        let pin_line = unsafe { pci_addr.read_config_u32(0x3C) };
        let (irq_line, irq_pin) = ((pin_line & 0xFF) as u8, ((pin_line >> 8) & 0xFF) as u8);
        if irq_pin != 0 && irq_line != 0 && irq_line != 0xFF {
            GPU_IRQ_GSI.store(u32::from(irq_line), Ordering::Relaxed);
        }
        crate::dprintln!("[virtio-gpu] intx pin={} line={}", irq_pin, irq_line);

        // Set up cursor virtqueue (queue 1) for the hardware cursor plane
        unsafe { common.write_u16(REG_QUEUE_SELECT, 1) };
        let cursor_queue = VirtQueue::new(&common, notify, notify_cap.notify_off_multiplier);
        if cursor_queue.is_some() {
            unsafe { common.write_u16(REG_QUEUE_ENABLE, 1) };
        } else {
            // Re-select queue 0 so REG_QUEUE_ENABLE state stays consistent.
            unsafe { common.write_u16(REG_QUEUE_SELECT, 0) };
        }

        unsafe {
            common.write_u8(
                REG_DEVICE_STATUS,
                STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
            );
        }

        let notify_addr = notify.0 as usize;
        let config_bar = pci_addr.map_bar(0).ok().map(|(v, _)| v.0 as usize).unwrap_or(0);
        // `virtio_gpu_config.blob_alignment` is the 5th le32 (offset 16) of the
        // device-config structure -- the same layout Linux reads in
        // virtio_gpu_init. Only read it when the device offered the feature:
        // a spec-gated field does not exist on a device without it.
        let cfg_blob_alignment = if want & VIRTIO_GPU_F_BLOB_ALIGNMENT != 0 {
            // SAFETY: `device_cfg` names this device's virtio_gpu_config
            // (CAP_DEVICE_CFG), mapped above; offset 16 is that struct's
            // blob_alignment word, and the read is a single aligned u32.
            unsafe { read_volatile((device_cfg.0 + 16) as *const u32) }
        } else {
            0
        };

        let mut driver = VirtioGpuDriver {
            config_bar,
            ctrl_queue_notify: notify_addr,
            width: 0,
            height: 0,
            has_resource_blob: want & VIRTIO_GPU_F_RESOURCE_BLOB != 0,
            has_blob_alignment: want & VIRTIO_GPU_F_BLOB_ALIGNMENT != 0,
            // Host-reported alignment when the feature is negotiated; the
            // page fallback when it is absent or the reported value is
            // unusable (0, non-power-of-two, sub-page).
            blob_alignment: blob_align(want & VIRTIO_GPU_F_BLOB_ALIGNMENT != 0, cfg_blob_alignment),
            has_edid: want & VIRTIO_GPU_F_EDID != 0,
            has_virgl: want & VIRTIO_GPU_F_VIRGL != 0,
            has_context_init: true,
            has_resource_assign_uuid: want & VIRTIO_GPU_F_RESOURCE_UUID != 0,
            hostmem_base: None,
            hostmem_len: 0,
            hostmem_next: 0,
            hostmem_free_list: Vec::new(),
            hostmem_owners: Vec::new(),
            ctrl_queue: Some(queue),
            cursor_queue,
            slot_bufs: [const { None }; crate::drivers::virtio::MAX_INFLIGHT],
            cmd_buf: None,
            resp_buf: None,
            mem_entry_buf: None,
            head_ctx: [0; crate::drivers::virtio::MAX_INFLIGHT],
            head_fence: [0; crate::drivers::virtio::MAX_INFLIGHT],
            head_counted: [false; crate::drivers::virtio::MAX_INFLIGHT],
            last_used_len: 0,
            probe_buf: None,
        };

        // Venus HOST3D blobs live in the hostmem window. Locate it through the
        // virtio shared-memory PCI capability (cfg_type 8) rather than assuming
        // BAR 4: the capability names the BAR, the offset inside it and the
        // region length. Assuming BAR 4 was only right for QEMU's default
        // layout -- if the region is placed elsewhere, MAP_BLOB hands out
        // offsets into memory that is not the hostmem region and every host
        // blob map fails (gfx-parity §5 B13). The capability walk falls back to
        // the old BAR-4 read when no shared-memory capability exists.
        let (shm_bar, shm_off, shm_len) = find_shared_memory_cap(&pci_addr).unwrap_or((4, 0, 0));
        if let Some((bar_base, bar_len)) = pci_addr.read_bar(u32::from(shm_bar)) {
            let off = shm_off as usize;
            if off < bar_len {
                // Prefer the capability's length; clamp to the BAR so a bad
                // capability can never describe memory past the mapping.
                let cap_len = if shm_len > 0 { (shm_len as usize).min(bar_len - off) } else { bar_len - off };
                if cap_len > 0 {
                    driver.hostmem_base = Some(shared::memory::address::PhysAddr::new(bar_base.0 + off as u64));
                    driver.hostmem_len = cap_len;
                }
            }
        }

        // Query display info from host to learn screen dimensions
        match driver.get_display_info() {
            Some(rect) => {
                crate::dprintln!(
                    "[VIRTGPU] display_info OK: {}x{}",
                    rect.width,
                    rect.height
                );
                driver.width = rect.width;
                driver.height = rect.height;
            }
            None => {
                // TEMP-DIAG. A None here is silent and fatal in effect: drm_init
                // falls back to the GOP framebuffer, so the guest adopts the boot
                // resolution rather than the one QEMU was told. That divergence
                // is worth seeing explicitly.
                crate::dprintln!(
                    "[VIRTGPU] display_info FAILED (None) -> drm_init will fall back to GOP"
                );
            }
        }

        Some(driver)
    }

    /// Lazily allocates/grows DMA scratch buffers to fit `cmd_len`/`resp_len`.
    fn ensure_bufs(&mut self, cmd_len: usize, resp_len: usize) {
        let grow_cmd = self.cmd_buf.as_ref().map(|b| b.len() < cmd_len).unwrap_or(true);
        let grow_resp = self.resp_buf.as_ref().map(|b| b.len() < resp_len).unwrap_or(true);
        if grow_cmd {
            self.cmd_buf = DmaBuf::new(cmd_len.max(64));
        }
        if grow_resp {
            self.resp_buf = DmaBuf::new(resp_len.max(64));
        }
        if self.mem_entry_buf.is_none() {
            self.mem_entry_buf = DmaBuf::new(64);
        }
    }

    /// Sends a command and waits for its response.
    /// Returns the response bytes (excluding the header).
    fn send_command(&mut self, cmd: &VirtioGpuCtrlHdr, extra: &[(&DmaBuf, u32)]) -> Option<VirtioGpuCtrlHdr> {
        let queue = self.ctrl_queue.as_mut()?;
        let cmd_buf = self.cmd_buf.as_mut()?;
        let resp_buf = self.resp_buf.as_mut()?;

        unsafe {
            core::ptr::write_bytes(cmd_buf.as_mut_ptr(), 0, cmd_buf.len());
            core::ptr::copy_nonoverlapping(
                cmd as *const _ as *const u8,
                cmd_buf.as_mut_ptr(),
                core::mem::size_of::<VirtioGpuCtrlHdr>(),
            );
        }

        let mut parts: Vec<(u64, u32, u16)> = Vec::new();
        parts.push((cmd_buf.phys().0, cmd_buf.len() as u32, 0));
        for (buf, len) in extra {
            parts.push((buf.phys().0, *len, 0));
        }
        parts.push((resp_buf.phys().0, resp_buf.len() as u32, 2)); // VIRTQ_DESC_F_WRITE = 2

        let used_len = queue.push_wait_alloc(&parts).ok()?;

        unsafe {
            let resp_ptr = resp_buf.as_mut_ptr() as *const VirtioGpuCtrlHdr;
            self.last_used_len = used_len;
            Some(read_volatile(resp_ptr))
        }
    }

    /// Queries the host for connected display resolutions and geometry.
    pub fn get_display_info(&mut self) -> Option<VirtioGpuRect> {
        self.ensure_bufs(64, core::mem::size_of::<VirtioGpuRespDisplayInfo>());

        let cmd = VirtioGpuCtrlHdr {
            hdr_type: VIRTIO_GPU_CMD_GET_DISPLAY_INFO,
            flags: 0,
            fence_id: 0,
            ctx_id: 0,
            ring_idx: 0,
            padding: [0; 3],
        };

        let resp = self.send_command(&cmd, &[])?;
        if resp.hdr_type != VIRTIO_GPU_RESP_OK_DISPLAY_INFO {
            crate::dprintln!(
                "[VGPU] get_display_info: hdr_type={:#x} (want {:#x} OK_DISPLAY_INFO, {:#x} = ERR_UNSPEC)",
                resp.hdr_type,
                VIRTIO_GPU_RESP_OK_DISPLAY_INFO,
                VIRTIO_GPU_RESP_ERR_UNSPEC
            );
            return None;
        }

        // Parse from the raw bytes rather than through a struct cast: the
        // response is variable-length, so the only safe bound is what the host
        // said it wrote. `last_used_len` is the used ring's `len` word, which for
        // virtio-gpu is exactly `28 + num_modes * 32`.
        let used_len = self.last_used_len as usize;
        const HDR: usize = 24;
        const PER_MODE: usize = 32;
        let body = used_len.saturating_sub(HDR);
        let cap_by_len = body / PER_MODE;

        let resp_buf = self.resp_buf.as_ref()?;
        let base = resp_buf.virt_addr().0 as *const u8;

        // The mode array starts IMMEDIATELY after the 24-byte header on this
        // host -- there is no `num_modes` word in front of it.
        //
        // Evidence, all from one run:
        //   * `used_len = 408`, and 408 = 24 + 12*32 exactly, while
        //     28 + k*32 has no integer solution. So the prefix is 24 bytes.
        //   * Read at offset 24 the first entry is x=0 y=0 **640x480 flag=1**
        //     -- a coherent, enabled mode.
        //   * Read at offset 28 (i.e. assuming the spec's `le32 num_modes` at
        //     24) the same bytes become 480x1 at y=640, which is garbage.
        //
        // The spec does define `le32 num_modes` there. Rather than guess which
        // is wrong upstream, the count is derived from the device-written length
        // alone, so the parse does not depend on that field existing.
        let num_modes_at = unsafe { core::ptr::read_volatile(base.add(HDR) as *const u32) };
        crate::dprintln!(
            "[VGPU] display_info: used_len={} -> {} modes; word@24 (spec num_modes)={}",
            used_len, cap_by_len, num_modes_at
        );
        let count = cap_by_len.min(VIRTIO_GPU_MAX_SCANOUTS);

        for i in 0..count {
            let off = HDR + i * PER_MODE;
            let m = unsafe { &*(base.add(off) as *const VirtioGpuDisplayOne) };
            crate::dprintln!(
                "[VGPU] display_info: mode[{}] flag={:#x} enabled={} {}x{}+{}+{}",
                i, m.flag, m.enabled(), m.rect.width, m.rect.height, m.rect.x, m.rect.y
            );
            if m.enabled() {
                return Some(m.rect);
            }
        }
        crate::dprintln!(
            "[VGPU] get_display_info: OK but no enabled mode among {} parsed (used_len={})",
            count, used_len
        );
        None
    }
    /// Creates a 2D host resource with the given dimensions and pixel format.
    /// Creates a 2D host resource. Returns false if the host rejected it, in
    /// which case the id must not be used or registered.
    pub fn create_resource_2d(&mut self, resource_id: u32, width: u32, height: u32, format: u32) -> bool {
        self.ensure_bufs(64, 64);

        let mut cmd = VirtioGpuResourceCreate2d::default();
        cmd.hdr.hdr_type = VIRTIO_GPU_CMD_RESOURCE_CREATE_2D;
        cmd.resource_id = resource_id;
        cmd.format = format;
        cmd.width = width;
        cmd.height = height;

        let cmd_buf = self.cmd_buf.as_ref().unwrap();
        unsafe {
            core::ptr::write_bytes(cmd_buf.as_mut_ptr(), 0, cmd_buf.len());
            core::ptr::copy_nonoverlapping(
                &cmd as *const _ as *const u8,
                cmd_buf.as_mut_ptr(),
                core::mem::size_of::<VirtioGpuResourceCreate2d>(),
            );
        }

        match self.send_command_raw() {
            Some(resp) if classify_response(resp.hdr_type) == RespClass::OkNoData => true,
            Some(resp) => {
                crate::dprintln!(
                    "[VGPU] create_resource_2d({}) {}x{} fmt={} host error {:#x}",
                    resource_id, width, height, format, resp.hdr_type
                );
                false
            }
            None => {
                crate::dprintln!("[VGPU] create_resource_2d: queue failed");
                false
            }
        }
    }

    fn send_command_raw(&mut self) -> Option<VirtioGpuCtrlHdr> {
        let cmd_buf = self.cmd_buf.as_ref()?;
        let resp_buf = self.resp_buf.as_ref()?;

        // Remember what we asked for, so the diagnostic below can report
        // "we requested a fence and the host did/did not return one".
        let cb = cmd_buf.as_mut_ptr();
        let (req_type, req_flags, req_fence) = unsafe {
            let h = cb as *const VirtioGpuCtrlHdr;
            (
                core::ptr::read_volatile(cb as *const u32),
                core::ptr::read_volatile(core::ptr::addr_of!((*h).flags)),
                core::ptr::read_volatile(core::ptr::addr_of!((*h).fence_id)),
            )
        };

        let parts: [(u64, u32, u16); 2] = [
            (cmd_buf.phys().0, cmd_buf.len() as u32, 0),
            (resp_buf.phys().0, resp_buf.len() as u32, 2),
        ];

        let queue = self.ctrl_queue.as_mut()?;
        queue.push_wait_alloc(&parts).ok()?;

        unsafe {
            let resp_ptr = resp_buf.as_mut_ptr() as *const VirtioGpuCtrlHdr;
            let resp = read_volatile(resp_ptr);
            // DIAGNOSTIC: report the response's fence fields.
            //
            // Linux (virtgpu_vq.c:303) reads the fence out of exactly this
            // header: `if (resp->flags & VIRTIO_GPU_FLAG_FENCE) { fence_id =
            // resp->fence_id; ... }`. We were reading `hdr_type` and discarding
            // the rest, on the belief -- recorded at the call site below -- that
            // the host signals fences by pushing an extra used-ring entry. That
            // is not how the protocol works, so whether a fence actually comes
            // back here was never observable. Logged now to establish the
            // mechanism before relying on it.
            //
            // Bounded: only the first few, plus any fence event, so a hot path
            // is not flooded.
            {
                static SEEN: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                let n = SEEN.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                let has_fence = resp.flags & VIRTIO_GPU_FLAG_FENCE != 0;
                // Log unconditionally when a fence was *requested* -- that is
                // the question being measured. Keying on position (as an earlier
                // revision did) stopped logging at the sixth command, which is
                // all capability queries, so no submit was ever observed.
                let asked_for_fence = req_flags & VIRTIO_GPU_FLAG_FENCE != 0;
                if n < 4 || (asked_for_fence && n < 80) || (has_fence && n < 80) {
                    crate::dprintln!(
                        "[fence] cmd={req_type:#x} req_flags={req_flags:#x} req_fence_id={req_fence} \
                         -> resp={:#x} resp_flags={:#x} resp_fence_id={} FENCE={}",
                        resp.hdr_type, resp.flags, resp.fence_id, has_fence
                    );
                }
            }
            Some(resp)
        }
    }

    /// Attaches guest physical memory frames as backing store to a resource.
    ///
    /// NOTE: the mem-entry array must be CONTIGUOUS with the command in the
    /// out descriptor chain — QEMU reads entries at combined out-offset
    /// `sizeof(VirtioGpuResourceAttachBacking)`, not per-descriptor.
    /// Returns false if the host rejected the attach, in which case the
    /// resource has no backing and every later access to it will fail.
    pub fn attach_backing(&mut self, resource_id: u32, pages: &[(u64, u32)]) -> bool {
        let out_len = core::mem::size_of::<VirtioGpuResourceAttachBacking>()
            + pages.len() * core::mem::size_of::<VirtioGpuMemEntry>();
        self.ensure_bufs(out_len, 64);

        let mut cmd = VirtioGpuResourceAttachBacking::default();
        cmd.hdr.hdr_type = VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING;
        cmd.resource_id = resource_id;
        cmd.nr_entries = pages.len() as u32;

        let cmd_buf = self.cmd_buf.as_ref().unwrap();
        unsafe {
            core::ptr::write_bytes(cmd_buf.as_mut_ptr(), 0, cmd_buf.len());
            core::ptr::copy_nonoverlapping(
                &cmd as *const _ as *const u8,
                cmd_buf.as_mut_ptr(),
                core::mem::size_of::<VirtioGpuResourceAttachBacking>(),
            );
            // Entries follow the command IN THE SAME BUFFER.
            let entries_ptr =
                cmd_buf.as_mut_ptr().add(core::mem::size_of::<VirtioGpuResourceAttachBacking>())
                    as *mut VirtioGpuMemEntry;
            for (i, (addr, len)) in pages.iter().enumerate() {
                core::ptr::write_volatile(
                    entries_ptr.add(i),
                    VirtioGpuMemEntry { addr: *addr, length: *len, _pad: 0 },
                );
            }
        }

        let out_len = core::mem::size_of::<VirtioGpuResourceAttachBacking>()
            + pages.len() * core::mem::size_of::<VirtioGpuMemEntry>();
        if out_len > cmd_buf.len() {
            crate::dprintln!("[VGPU] attach_backing({}): {} entries overflow cmd_buf", resource_id, pages.len());
            return false;
        }

        let resp_buf = self.resp_buf.as_ref().unwrap();
        let queue = self.ctrl_queue.as_mut().unwrap();

        let parts: [(u64, u32, u16); 2] = [
            (cmd_buf.phys().0, out_len as u32, 0),
            (resp_buf.phys().0, resp_buf.len() as u32, 2),
        ];
        let ok = queue.push_wait_alloc(&parts).is_ok();
        let resp = unsafe { read_volatile(resp_buf.as_mut_ptr() as *const VirtioGpuCtrlHdr) };
        if !ok || classify_response(resp.hdr_type) != RespClass::OkNoData {
            // Log the EXACT address/length the host is told to use. This is one
            // end of the display-buffer address chain; the other end is the
            // mmap the compositor writes through. If those two disagree, the
            // host is displaying a buffer nobody wrote to.
            crate::dprintln!(
                "[VGPU] attach_backing({}) entries: {:?}",
                resource_id, pages
            );
            crate::dprintln!(
                "[VGPU] attach_backing({}) nr={} q_ok={} resp={:#x}",
                resource_id, pages.len(), ok, resp.hdr_type
            );
            return false;
        }
        true
    }

    /// Creates a blob resource with backing attached in the same command.
    /// GUEST blobs carry guest pages inline (host reads backing directly).
    /// HOST3D blobs pass no entries (host allocates shm; mapping comes via
    /// RESOURCE_MAP_BLOB + the hostmem window). No TRANSFER needed after.
    pub fn create_resource_blob(
        &mut self,
        ctx_id: u32,
        resource_id: u32,
        blob_mem: u32,
        blob_flags: u32,
        blob_id: u64,
        size: u64,
        pages: &[(u64, u32)],
    ) -> bool {
        if !self.has_resource_blob {
            return false;
        }
        let out_len = core::mem::size_of::<VirtioGpuResourceCreateBlob>()
            + pages.len() * core::mem::size_of::<VirtioGpuMemEntry>();
        self.ensure_bufs(out_len.max(256), 64);

        let mut cmd = VirtioGpuResourceCreateBlob::default();
        cmd.hdr.hdr_type = VIRTIO_GPU_CMD_RESOURCE_CREATE_BLOB;
        cmd.hdr.ctx_id = ctx_id;
        cmd.resource_id = resource_id;
        cmd.blob_mem = blob_mem;
        cmd.blob_flags = blob_flags;
        cmd.blob_id = blob_id;
        cmd.size = size;
        cmd.nr_entries = pages.len() as u32;

        let cmd_buf = self.cmd_buf.as_ref().unwrap();
        unsafe {
            core::ptr::write_bytes(cmd_buf.as_mut_ptr(), 0, cmd_buf.len());
            core::ptr::copy_nonoverlapping(
                &cmd as *const _ as *const u8,
                cmd_buf.as_mut_ptr(),
                core::mem::size_of::<VirtioGpuResourceCreateBlob>(),
            );
            // Entries contiguous with the command (QEMU reads at combined
            // out-offset sizeof(VirtioGpuResourceCreateBlob)).
            let entries_ptr =
                cmd_buf.as_mut_ptr().add(core::mem::size_of::<VirtioGpuResourceCreateBlob>())
                    as *mut VirtioGpuMemEntry;
            for (i, (addr, len)) in pages.iter().enumerate() {
                core::ptr::write_volatile(
                    entries_ptr.add(i),
                    VirtioGpuMemEntry { addr: *addr, length: *len, _pad: 0 },
                );
            }
        }

        let out_len = core::mem::size_of::<VirtioGpuResourceCreateBlob>()
            + pages.len() * core::mem::size_of::<VirtioGpuMemEntry>();
        if out_len > cmd_buf.len() {
            crate::dprintln!("[VGPU] create_blob({}): overflow", resource_id);
            return false;
        }

        let cmd_phys = cmd_buf.phys().0;

        let resp_buf = self.resp_buf.as_ref().unwrap();
        let queue = self.ctrl_queue.as_mut().unwrap();
        let parts: [(u64, u32, u16); 2] = [
            (cmd_phys, out_len as u32, 0),
            (resp_buf.phys().0, resp_buf.len() as u32, 2),
        ];
        if queue.push_wait_alloc(&parts).is_err() {
            crate::dprintln!("[VGPU] create_blob({}): push/wait failed", resource_id);
            return false;
        }
        let resp = unsafe { read_volatile(resp_buf.as_mut_ptr() as *const VirtioGpuCtrlHdr) };
        if classify_response(resp.hdr_type) != RespClass::OkNoData {
            crate::dprintln!("[VGPU] create_blob({}) resp={:#x}", resource_id, resp.hdr_type);
            return false;
        }
        true
    }

    /// Suballocates `size` (page-aligned) from the hostmem window for HOST3D
    /// blobs. The guest chooses offsets; the host maps the blob there on
    /// RESOURCE_MAP_BLOB. Returns the window offset, or None when exhausted.
    ///
    /// Reuses a freed range (first fit) before advancing the bump cursor.
    /// Ranges are returned by `hostmem_free` when the owning resource is
    /// unref'd, so repeated blob create/map/destroy cycles do not exhaust the
    /// finite BAR4 window (gfx-parity §5 B1).
    pub fn hostmem_alloc(&mut self, resource_id: u32, size: u64) -> Option<u64> {
        if self.hostmem_base.is_none() || self.hostmem_len == 0 {
            return None;
        }
        let aligned = size.div_ceil(4096) * 4096;
        if aligned == 0 {
            return None;
        }
        // An owner entry at alloc time is what makes the later free
        // exactly-once: `hostmem_free` removes it, a second free finds
        // nothing. A resource maps at most once (`hostmem_map` is idempotent
        // on hostmem_offset), so one entry per rid is also sufficient.
        if self.hostmem_owners.iter().any(|(r, _, _)| *r == resource_id) {
            return None;
        }
        let off = match self
            .hostmem_free_list
            .iter()
            .position(|(_, len)| *len >= aligned)
        {
            Some(i) => {
                let (start, len) = self.hostmem_free_list[i];
                if len == aligned {
                    self.hostmem_free_list.remove(i);
                } else {
                    self.hostmem_free_list[i] = (start + aligned, len - aligned);
                }
                start
            }
            None => {
                let off = self.hostmem_next;
                let end = off.checked_add(aligned)?;
                if end > self.hostmem_len as u64 {
                    return None;
                }
                self.hostmem_next = end;
                off
            }
        };
        self.hostmem_owners.push((resource_id, off, aligned));
        Some(off)
    }

    /// Return `resource_id`'s hostmem range to the window free list.
    ///
    /// Called from `unref_now` (object destroy) and from the failed-MAP_BLOB
    /// rollback. Returns true iff the resource actually owned a range, so a
    /// second call for the same rid is a no-op -- the exactly-once half of the
    /// B1 accounting. The range is coalesced with adjacent free ranges so the
    /// window cannot fragment into unusable slivers.
    pub fn hostmem_free(&mut self, resource_id: u32) -> bool {
        let Some(pos) = self
            .hostmem_owners
            .iter()
            .position(|(r, _, _)| *r == resource_id)
        else {
            return false;
        };
        let (_, off, len) = self.hostmem_owners.remove(pos);
        // Insert keeping the list sorted by offset.
        let mut i = 0;
        while i < self.hostmem_free_list.len() && self.hostmem_free_list[i].0 < off {
            i += 1;
        }
        self.hostmem_free_list.insert(i, (off, len));
        // Merge with the following neighbour...
        if i + 1 < self.hostmem_free_list.len()
            && self.hostmem_free_list[i].0 + self.hostmem_free_list[i].1 == self.hostmem_free_list[i + 1].0
        {
            let (_, next_len) = self.hostmem_free_list[i + 1];
            self.hostmem_free_list[i].1 += next_len;
            self.hostmem_free_list.remove(i + 1);
        }
        // ...and with the preceding one.
        if i > 0 && self.hostmem_free_list[i - 1].0 + self.hostmem_free_list[i - 1].1 == self.hostmem_free_list[i].0 {
            let (_, cur_len) = self.hostmem_free_list[i];
            self.hostmem_free_list[i - 1].1 += cur_len;
            self.hostmem_free_list.remove(i);
        }
        true
    }

    /// Maps a host blob into the hostmem window at `offset` (RESOURCE_MAP_BLOB).
    pub fn map_blob(&mut self, ctx_id: u32, resource_id: u32, offset: u64) -> bool {
        self.ensure_bufs(core::mem::size_of::<VirtioGpuResourceMapBlob>(), 64);
        let mut cmd = VirtioGpuResourceMapBlob::default();
        cmd.hdr.hdr_type = VIRTIO_GPU_CMD_RESOURCE_MAP_BLOB;
        cmd.hdr.ctx_id = ctx_id;
        cmd.resource_id = resource_id;
        cmd.offset = offset;

        {
            let cmd_buf = match self.cmd_buf.as_ref() {
                Some(b) => b,
                None => return false,
            };
            unsafe {
                core::ptr::write_bytes(cmd_buf.as_mut_ptr(), 0, cmd_buf.len());
                core::ptr::copy_nonoverlapping(
                    &cmd as *const _ as *const u8,
                    cmd_buf.as_mut_ptr(),
                    core::mem::size_of::<VirtioGpuResourceMapBlob>(),
                );
            }
        }

        match self.send_command_raw() {
            Some(resp) => {
                // OK_MAP_INFO (0x1106) on success.
                if resp.hdr_type != 0x1106 {
                    crate::dprintln!("[VGPU] map_blob({}) resp={:#x}", resource_id, resp.hdr_type);
                    return false;
                }
                true
            }
            None => {
                crate::dprintln!("[VGPU] map_blob({}): queue failed", resource_id);
                false
            }
        }
    }

    /// Sets scanout from a blob resource with explicit framebuffer metadata.
    pub fn set_scanout_blob(&mut self, scanout_id: u32, resource_id: u32, rect: VirtioGpuRect, width: u32, height: u32, format: u32, pitch: u32) -> bool {
        self.ensure_bufs(256, 64);

        let mut cmd = VirtioGpuSetScanoutBlob::default();
        cmd.hdr.hdr_type = VIRTIO_GPU_CMD_SET_SCANOUT_BLOB;
        cmd.r = rect;
        cmd.scanout_id = scanout_id;
        cmd.resource_id = resource_id;
        cmd.width = width;
        cmd.height = height;
        cmd.format = format;
        cmd.strides[0] = pitch;

        let cmd_buf = self.cmd_buf.as_ref().unwrap();
        unsafe {
            core::ptr::write_bytes(cmd_buf.as_mut_ptr(), 0, cmd_buf.len());
            core::ptr::copy_nonoverlapping(
                &cmd as *const _ as *const u8,
                cmd_buf.as_mut_ptr(),
                core::mem::size_of::<VirtioGpuSetScanoutBlob>(),
            );
        }

        let ok = match self.send_command_raw() {
            Some(resp) if classify_response(resp.hdr_type) == RespClass::OkNoData => true,
            Some(resp) => {
                crate::dprintln!(
                    "[VGPU] set_scanout_blob({},{}) resp={:#x}",
                    scanout_id, resource_id, resp.hdr_type
                );
                false
            }
            None => {
                crate::dprintln!("[VGPU] set_scanout_blob: queue push/wait failed");
                false
            }
        };
        // Same rule as `set_scanout`: switch first, reap second. This path used
        // to never reap at all, so a resource deferred while it was the 2D
        // scanout stayed pending forever after a blob took the display. The
        // scanout table is single-entry (`HOST_SCANOUT`), which is what makes
        // "everything but the new rid is free" sound; a second simultaneous
        // output would need a per-scanout key before either reap is safe.
        if ok {
            self.reap_deferred_unrefs(resource_id);
        }
        ok
    }

    /// Associates a resource with a scanout output for display.
    ///
    /// Returns false if the host rejected the request (or the command never
    /// completed). Callers on the dumb-buffer path use this to avoid reporting
    /// a successful page flip for a scanout the host refused.
    pub fn set_scanout(&mut self, scanout_id: u32, resource_id: u32, rect: VirtioGpuRect) -> bool {
        self.ensure_bufs(64, 64);

        let mut cmd = VirtioGpuSetScanout::default();
        cmd.hdr.hdr_type = VIRTIO_GPU_CMD_SET_SCANOUT;
        cmd.r = rect;
        cmd.scanout_id = scanout_id;
        cmd.resource_id = resource_id;

        let cmd_buf = self.cmd_buf.as_ref().unwrap();
        unsafe {
            core::ptr::write_bytes(cmd_buf.as_mut_ptr(), 0, cmd_buf.len());
            core::ptr::copy_nonoverlapping(
                &cmd as *const _ as *const u8,
                cmd_buf.as_mut_ptr(),
                core::mem::size_of::<VirtioGpuSetScanout>(),
            );
        }

        let ok = match self.send_command_raw() {
            Some(resp) if classify_response(resp.hdr_type) == RespClass::OkNoData => true,
            Some(resp) => {
                crate::dprintln!(
                    "[VGPU] set_scanout(sc={},rid={}) host error {:#x} rect={}x{}",
                    scanout_id, resource_id, resp.hdr_type, rect.width, rect.height
                );
                false
            }
            None => {
                crate::dprintln!("[VGPU] set_scanout: queue push/wait failed");
                false
            }
        };
        // Reap only AFTER the host has actually switched the scanout. Reaping
        // first (the old order) sent RESOURCE_UNREF for the resource still
        // being displayed whenever this SET_SCANOUT failed -- a host
        // use-after-free of the scanout buffer. On failure the old scanout is
        // still live, so its deferred unrefs must stay deferred.
        if ok {
            self.reap_deferred_unrefs(resource_id);
        }
        ok
    }

    /// Flushes modified rectangular regions of a resource to the host display.
    ///
    /// Returns false if the host rejected the flush.
    /// Flush a resource, optionally asking the host to signal `fence_id` when the
    /// flush has actually completed.
    ///
    /// Linux's `virtio_gpu_resource_flush` (virtgpu_plane.c:199-232) passes
    /// `vgplane_st->fence` and then waits on it with
    /// `dma_fence_wait_timeout(..., msecs_to_jiffies(50))`. The wait is what
    /// makes the flip meaningful: without it the guest learns only that the
    /// host *took* the command, not that the blit to the display has finished.
    ///
    /// Returns `(accepted, signalled_fence_id)`. `signalled` is `Some` only when
    /// the host set VIRTIO_GPU_FLAG_FENCE, so the caller can tell "the host said
    /// it finished" from "the host consumed the command".
    pub fn flush_resource_fenced(
        &mut self,
        resource_id: u32,
        rect: VirtioGpuRect,
        fence_id: Option<u64>,
    ) -> (bool, Option<u64>) {
        self.ensure_bufs(64, 64);

        let mut cmd = VirtioGpuResourceFlush::default();
        cmd.hdr.hdr_type = VIRTIO_GPU_CMD_RESOURCE_FLUSH;
        cmd.r = rect;
        cmd.resource_id = resource_id;
        if let Some(fid) = fence_id {
            cmd.hdr.flags = VIRTIO_GPU_FLAG_FENCE;
            cmd.hdr.fence_id = fid;
        }

        let cmd_buf = self.cmd_buf.as_ref().unwrap();
        unsafe {
            core::ptr::write_bytes(cmd_buf.as_mut_ptr(), 0, cmd_buf.len());
            core::ptr::copy_nonoverlapping(
                &cmd as *const _ as *const u8,
                cmd_buf.as_mut_ptr(),
                core::mem::size_of::<VirtioGpuResourceFlush>(),
            );
        }

        // Route through send_command_raw so the response is read once; report
        // the signalled fence id back to the caller.
        match self.send_command_raw() {
            Some(r) => (
                classify_response(r.hdr_type) == RespClass::OkNoData,
                if r.flags & VIRTIO_GPU_FLAG_FENCE != 0 { Some(r.fence_id) } else { None },
            ),
            None => (false, None),
        }
    }

    /// Reap one completed control-queue command without blocking.
    ///
    /// The completion half of the async path. Linux reaps in
    /// `virtio_gpu_dequeue_ctrl_func`, walking a `reclaim_list` and invoking
    /// each entry's `resp_cb`; our `wait_for` spins in the caller's context
    /// instead, which is why `virtgpu_vq::D3` (busy-wait with interrupts
    /// masked) is still open.
    ///
    /// This does the part that does not need a worker thread: if a command has
    /// already completed, consume its used-ring entry, raise its fence, and
    /// report the id. Returns `None` when nothing is ready, so a caller can
    /// poll from a timer tick without ever blocking.
    ///
    /// Must be called with `GLOBAL_VIRTIO_GPU` **not** held: it takes the
    /// queue lock and then calls out to the fence layer.
    /// Drain **every** retired head and return the fence ids the host sent.
    ///
    /// The completion wakeup mechanism. Linux reaps in
    /// `virtio_gpu_dequeue_ctrl_func` on a workqueue; we have none, so this is
    /// driven opportunistically -- from `submit_3d`/`submit_3d_async` before a
    /// head is allocated, with the timer tick as a backstop.
    ///
    /// Reap-on-submit is sufficient because a client submits back to back: each
    /// submit first collects whatever the host has already finished, so slots
    /// are recycled at the rate commands complete rather than at some polling
    /// interval. That matters because the timer tick is ~10s, and polling at
    /// that interval cannot support async submission at all (§54): the 16 slots
    /// were exhausted in about a second of rendering.
    ///
    /// Draining *all* retired heads (not just the first) is what keeps the pool
    /// from accumulating; returning after the first would free one slot per
    /// submit and no better.
    ///
    /// Must be called with `GLOBAL_VIRTIO_GPU` not held by the caller beyond
    /// this borrow, because raising fences reaches userspace eventfds.
    /// Drain every retired head, collecting the fence ids the host returned and
    /// the contexts those heads belonged to.
    ///
    /// The context list is what unblocks deferred submits: a context is only
    /// safe to submit to again once its previous submit has actually retired.
    ///
    /// The ids reported here are consumed by `virtgpu::release_fence`, whose
    /// cascade is GLOBAL, not per context/ring: fence ids come from one
    /// process-wide counter (`virtgpu.rs` `NEXT_FENCE_ID`, allocated in
    /// `handle_virtgpu_execbuffer`) and the cascade releases every pending id
    /// `<= signalled_id` from one `PENDING_FENCES` list. A completion on one
    /// ring therefore also raises earlier fences queued on another ring. That
    /// is a pre-existing architectural limit, documented with file:line in
    /// artifacts/virtgpu-scan2/REPORT.md -- this reporting is not per-ring
    /// completion and must not be read as such.
    pub fn reap_all_completions(
        &mut self,
        confirmed: &mut alloc::vec::Vec<u64>,
        unconfirmed_ok: &mut alloc::vec::Vec<u64>,
        failed: &mut alloc::vec::Vec<u64>,
        out_ctx: &mut alloc::vec::Vec<u32>,
    ) {
        // FIFO drain (Linux's reclaim_list walk): completions are reported
        // in the order the host retired them, not descriptor-number order.
        loop {
            // `used_len` is the device-written response size for this head.
            // Kept (it used to be dropped) because it is evidence the
            // classification needs: 0 means the host wrote no response at
            // all, so any header read from the slot is stale.
            let (head, used_len) = match self.ctrl_queue.as_mut() {
                Some(q) => match q.pop_retired() {
                    Some((h, len)) => (h, len),
                    None => break,
                },
                None => break,
            };
            if head == 0 {
                continue;
            }
            let i = head as usize;
            if i >= crate::drivers::virtio::MAX_INFLIGHT {
                continue;
            }
            let requested = self.head_fence[i];
            // The context this command was submitted on, read before the
            // bookkeeping below clears it: the instrumentation corroborates
            // the host's ctx echo against it.
            let req_ctx = self.head_ctx[i];
            // Read the response from THIS head's private slot. Reading the
            // shared one would report whichever command last used it.
            // Safety: `head` was allocated to exactly this command and pop
            // _retired released its descriptors only now, while the caller
            // holds GLOBAL_VIRTIO_GPU, so the slot cannot be reused under us.
            let resp = match self.slot_bufs[i].as_ref() {
                Some(s) => unsafe {
                    read_volatile(s.resp.virt_addr().0 as *const VirtioGpuCtrlHdr)
                },
                None => VirtioGpuCtrlHdr::default(),
            };
            // A used-ring entry shorter than one control header means the host
            // wrote no response at all: whatever `resp` holds is a previous
            // command's bytes in this slot, so it must never be classified as
            // success (a stale OK would resolve the waiter and hand the client
            // a fence fd nothing will ever raise). Linux reads the response
            // only after the callback that knows a response exists; here the
            // length is the only witness, so it is checked first.
            // FIX-PLAN2 / COMPLETION-INSTRUMENT decision rule item 6.
            let ok = used_len as usize >= core::mem::size_of::<VirtioGpuCtrlHdr>()
                && classify_response(resp.hdr_type) == RespClass::OkNoData;
            if ok {
                // Only the id WE asked for may enter the cascade. The host
                // echoes the command header's fence id; a mismatch (or an echo
                // for a command that requested none) would let a foreign or
                // late id raise another submit's fence early -- the
                // resurrection shape the fence invariants are about. A
                // mismatch is "accepted but unconfirmed", never confirmed.
                if requested != 0
                    && resp.flags & VIRTIO_GPU_FLAG_FENCE != 0
                    && resp.fence_id == requested
                {
                    confirmed.push(resp.fence_id);
                } else if requested != 0 {
                    if resp.fence_id != 0 && resp.fence_id != requested {
                        crate::dprintln!(
                            "[reap] head={} fence echo mismatch requested={} got={} req_ctx={} echo_ctx={} used_len={} flags={:#x}",
                            i, requested, resp.fence_id, req_ctx, resp.ctx_id, used_len, resp.flags
                        );
                    }
                    unconfirmed_ok.push(requested);
                }
            } else if requested != 0 {
                failed.push(requested);
            }
            // Counters only -- behaviour above is unchanged.
            note_retired(
                ok,
                requested,
                resp.flags,
                resp.fence_id,
                resp.ctx_id,
                req_ctx,
                used_len,
            );
            // Retired either way: a host error still consumed the descriptor, so
            // leaving it counted would strand the counter above zero forever and
            // make every later tick take the slow path for nothing.
            //
            // Decrement only heads that actually incremented it: a late
            // completion of a timed-out synchronous command
            // (`send_command`/`push_wait_alloc`) retires through this same
            // drain but never contributed to `INFLIGHT`. Decrementing it
            // anyway underflows the counter (wraps to `usize::MAX`) or -- with
            // a real 3D submit still outstanding -- reaches zero early, after
            // which `any_inflight()` is false and the reaper skips the
            // completion the parked waiter is waiting for.
            out_ctx.push(self.head_ctx[i]);
            self.head_ctx[i] = 0;
            self.head_fence[i] = 0;
            if self.head_counted[i] {
                self.head_counted[i] = false;
                INFLIGHT.fetch_sub(1, core::sync::atomic::Ordering::Relaxed);
            }
        }
    }

    /// Flush without a fence. Kept for the 2D path, where the transfer is
    /// synchronous and there is nothing to wait for.
    pub fn flush_resource(&mut self, resource_id: u32, rect: VirtioGpuRect) -> bool {
        self.flush_resource_fenced(resource_id, rect, None).0
    }

    /// Transfers guest backing store updates to the host 2D resource.
    ///
    /// Returns false if the host rejected the transfer.
    pub fn transfer_to_host_2d(&mut self, resource_id: u32, rect: VirtioGpuRect, offset: u64) -> bool {
        self.ensure_bufs(64, 64);

        let mut cmd = VirtioGpuTransferToHost2d::default();
        cmd.hdr.hdr_type = VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D;
        cmd.r = rect;
        cmd.offset = offset;
        cmd.resource_id = resource_id;

        let cmd_buf = self.cmd_buf.as_ref().unwrap();
        unsafe {
            core::ptr::write_bytes(cmd_buf.as_mut_ptr(), 0, cmd_buf.len());
            core::ptr::copy_nonoverlapping(
                &cmd as *const _ as *const u8,
                cmd_buf.as_mut_ptr(),
                core::mem::size_of::<VirtioGpuTransferToHost2d>(),
            );
        }

        self.send_command_raw()
            .map(|r| classify_response(r.hdr_type) == RespClass::OkNoData)
            .unwrap_or(false)
    }

    /// Allocates a new resource ID (monotonic).
    /// Return the private buffer pair for descriptor `head`, provisioning it on
    /// first use. Returns `None` only if the DMA allocator refuses, in which
    /// case the caller must not queue.
    pub fn slot_bufs(&mut self, head: u16, cmd_len: usize, resp_len: usize) -> Option<(u64, u64)> {
        let i = head as usize;
        if i >= crate::drivers::virtio::MAX_INFLIGHT {
            return None;
        }
        // Grow-on-demand: a slot keeps the size of the FIRST submit that
        // landed on it, but later submits on the same head can be far
        // larger (a first-frame shader-compile submit is ~148 KiB after
        // ~100-byte pings). Copying cmd_len into the stale small buffer
        // overflowed the DMA allocation into adjacent kernel heap --
        // the niri first-render heap corruption. The head was just
        // alloc_head()'d by the caller, so no in-flight command holds
        // this slot yet and replacing its buffers is safe.
        let need_grow = match &self.slot_bufs[i] {
            None => true,
            Some(b) => b.cmd.len() < cmd_len.max(64) || b.resp.len() < resp_len.max(64),
        };
        if need_grow {
            match (DmaBuf::new(cmd_len.max(64)), DmaBuf::new(resp_len.max(64))) {
                (Some(cmd), Some(resp)) => {
                    self.slot_bufs[i] = Some(SlotBuf { cmd, resp });
                }
                _ => {
                    crate::dprintln!(
                        "[slot] grow alloc failed head={} cmd_len={} resp_len={}",
                        head, cmd_len, resp_len
                    );
                    return None;
                }
            }
        }
        let s = self.slot_bufs[i].as_ref()?;
        Some((s.cmd.phys().0, s.resp.phys().0))
    }

    pub fn alloc_resource_id(&mut self) -> u32 {
        // Draw from the single shared counter so 2D dumb-buffer rids and
        // 3D/blob rids (allocated by VirtgpuManager) can never collide.
        RESOURCE_ID_COUNTER.fetch_add(1, Ordering::Relaxed)
    }

    /// Drop the guest's reference to a host resource.
    ///
    /// Deferred while the resource is still the one being scanned out: freeing
    /// a resource the host is currently sampling leaves QEMU holding a texture
    /// id that no longer exists. The actual release (`unref_now`) first
    /// detaches the resource from every context recorded as holding it -- a
    /// context's host reference would otherwise keep it alive past the unref.
    /// Linux does the same in
    /// `virtio_gpu_free_object` via `virtio_gpu_cmd_unref_resource`, which
    /// queues a RESOURCE_UNREF and frees the GEM object only from the
    /// response callback (`virtio_gpu_cmd_unref_cb`).
    pub fn unref_resource(&mut self, resource_id: u32) {
        let current = crate::drivers::drm::HOST_SCANOUT.load(Ordering::Relaxed) >> 32;
        if current == resource_id as u64 {
            let mut q = PENDING_UNREF.lock();
            if !q.contains(&resource_id) {
                q.push(resource_id);
            }
            crate::dprintln!(
                "[unref] rid={} DEFERRED (still current scanout; {} pending)",
                resource_id,
                q.len()
            );
            return;
        }
        self.unref_now(resource_id);
    }

    /// Reap resources whose unref was deferred while they were scanned out.
    ///
    /// Callers invoke this only after a scanout switch has succeeded, passing
    /// the rid now on screen: every other pending rid is no longer displayed,
    /// so its unref (which first detaches it from every context) can run.
    fn reap_deferred_unrefs(&mut self, new_scanout_rid: u32) {
        let ready: alloc::vec::Vec<u32> = {
            let mut q = PENDING_UNREF.lock();
            let ready: alloc::vec::Vec<u32> = q
                .iter()
                .copied()
                .filter(|r| *r != new_scanout_rid)
                .collect();
            q.retain(|r| *r == new_scanout_rid);
            ready
        };
        for r in ready {
            crate::dprintln!("[unref] rid={} reaped (scanout moved to {})", r, new_scanout_rid);
            self.unref_now(r);
        }
    }

    /// Release the host resource: detach it from every context that still
    /// holds it, then send RESOURCE_UNREF.
    ///
    /// We used to send an explicit RESOURCE_DETACH_BACKING first. That is not
    /// what Linux does: `virtio_gpu_free_object` -> `virtio_gpu_cmd_unref_resource`
    /// queues only RESOURCE_UNREF, and QEMU's `virgl_cmd_resource_unref` calls
    /// `virgl_renderer_resource_detach_iov` itself, after the preceding submits
    /// on the control queue have been retired.
    ///
    /// Sending DETACH_BACKING here is not merely redundant — it is destructive.
    /// QEMU processes it synchronously and drops the resource's iovec while a
    /// draw that samples the texture may still be in flight. A compositor that
    /// closes each glyph texture right after its draw then sees ever-changing
    /// noise instead of glyphs; the cursor and wallpaper, which stay alive, are
    /// unaffected. Removing the extra command fixes that without changing the
    /// wire protocol: the host still detaches the iovec as part of UNREF.
    fn unref_now(&mut self, resource_id: u32) {
        // Detach from every context that still holds this resource BEFORE the
        // host unref. A virgl context keeps its own host reference to an
        // attached resource, so RESOURCE_UNREF alone does not destroy it: the
        // resource stays alive (and drawable) for as long as any context has
        // it attached. The attach set is recorded by the DRM manager
        // (`record_attach`), and this is the single place every host unref
        // funnels through (direct, reaped, cleanup, dma-buf exit).
        //
        // Lock order: GLOBAL_VIRTIO_GPU is already held by our caller (we are
        // `&mut self`), and VIRTGPU_MANAGER is taken under it -- the same
        // GPU -> MANAGER order the attach bookkeeping and `destroy_context`
        // use. The manager lock is dropped before the detach commands so a
        // host round-trip does not hold it.
        let holders = crate::drivers::drm::virtgpu::VIRTGPU_MANAGER
            .lock()
            .contexts_holding(resource_id);
        for ctx_id in holders {
            if self.ctx_detach_resource(ctx_id, resource_id) {
                crate::drivers::drm::virtgpu::VIRTGPU_MANAGER
                    .lock()
                    .forget_attach(ctx_id, resource_id);
            } else {
                // Keep the record on failure: the context still holds the
                // resource, so `destroy_context` must retry the detach. The
                // unref below still runs -- skipping it would leak the guest's
                // reference with no owner left to release it.
                crate::dprintln!(
                    "[unref] rid={} ctx={} detach FAILED (attach record kept for ctx destroy)",
                    resource_id,
                    ctx_id
                );
            }
        }
        let mut cmd = VirtioGpuResourceUnref {
            hdr: VirtioGpuCtrlHdr {
                hdr_type: VIRTIO_GPU_CMD_RESOURCE_UNREF,
                ..Default::default()
            },
            resource_id,
            _pad: 0,
        };
        self.ensure_bufs(64, 64);
        let cmd_buf = self.cmd_buf.as_ref().unwrap();
        unsafe {
            core::ptr::write_bytes(cmd_buf.as_mut_ptr(), 0, cmd_buf.len());
            core::ptr::copy_nonoverlapping(
                &cmd as *const _ as *const u8,
                cmd_buf.as_mut_ptr(),
                core::mem::size_of::<VirtioGpuResourceUnref>(),
            );
        }
        let _ = self.send_command_raw();
        // Return the hostmem range this resource owned, exactly once. QEMU
        // unmaps the blob as part of the unref
        // (`virtio_gpu_virgl_resource_unref` -> `virtio_gpu_virgl_unmap_resource_blob`),
        // so no separate RESOURCE_UNMAP_BLOB is needed -- and none is sent,
        // because the host's unmap is already idempotent and doing it twice
        // would only add a failure mode. `hostmem_free` is keyed on the owner
        // entry, so a second unref of the same rid cannot free the range again.
        if self.hostmem_free(resource_id) {
            crate::dprintln!("[VGPU] hostmem freed rid={}", resource_id);
        }
    }
}

// ============================================================================
// DRM/KMS Backend Trait Implementation
// ============================================================================

impl KmsBackend for VirtioGpuDriver {
    fn set_scanout(&self, _fb_phys: u64, _width: u32, _height: u32, _pitch: u32) -> bool {
        // Stub: this backend never programs a scanout, so report failure
        // rather than a flip that never happened. VirtioGpuBackend is the
        // implementation actually installed as KMS_BACKEND.
        false
    }

    fn page_flip(&self, _fb_phys: u64) -> bool {
        false
    }

    fn get_modes(&self) -> Vec<DrmModeResolution> {
        let mut modes = Vec::new();
        let w = if self.width > 0 { self.width } else { 1024 };
        let h = if self.height > 0 { self.height } else { 768 };
        modes.push(DrmModeResolution {
            width: w,
            height: h,
            refresh_hz: 60,
            clock_khz: 148500,
            preferred: true,
        });
        modes
    }
}

// ============================================================================
// Global Driver Instance
// ============================================================================

/// Global singleton instance of the VirtIO-GPU driver.
pub static GLOBAL_VIRTIO_GPU: SpinLock<Option<VirtioGpuDriver>> = SpinLock::new(None);

/// Initializes the global VirtIO-GPU driver by probing PCI for the device.
/// Returns true if a GPU was found and initialized.
pub fn init() -> bool {
    if let Some(addr) = find_device(VIRTIO_GPU_VENDOR_ID, VIRTIO_GPU_DEVICE_ID) {
        if let Some(driver) = VirtioGpuDriver::probe(addr) {
            *GLOBAL_VIRTIO_GPU.lock() = Some(driver);
            return true;
        }
    }
    false
}

impl VirtioGpuDriver {
    /// Type field of the last command response (diagnostics).
    pub fn last_resp_type(&self) -> u32 {
        match self.resp_buf.as_ref() {
            Some(rb) => unsafe { core::ptr::read_volatile(rb.as_mut_ptr() as *const u32) },
            None => 0xFFFF_FFFF,
        }
    }

    /// Sends a command on the cursor virtqueue and waits for its response.
    fn send_cursor_command(&mut self, cmd: &VirtioGpuUpdateCursor) -> Option<VirtioGpuCtrlHdr> {
        self.ensure_bufs(core::mem::size_of::<VirtioGpuUpdateCursor>(), 64);
        let queue = self.cursor_queue.as_mut()?;
        let cmd_buf = self.cmd_buf.as_mut()?;
        let resp_buf = self.resp_buf.as_mut()?;

        unsafe {
            core::ptr::write_bytes(cmd_buf.as_mut_ptr(), 0, cmd_buf.len());
            core::ptr::copy_nonoverlapping(
                cmd as *const _ as *const u8,
                cmd_buf.as_mut_ptr(),
                core::mem::size_of::<VirtioGpuUpdateCursor>(),
            );
        }

        let parts: [(u64, u32, u16); 2] = [
            (cmd_buf.phys().0, core::mem::size_of::<VirtioGpuUpdateCursor>() as u32, 0),
            (resp_buf.phys().0, resp_buf.len() as u32, 2),
        ];
        queue.push_wait_alloc(&parts).ok()?;
        Some(unsafe { read_volatile(resp_buf.as_mut_ptr() as *const VirtioGpuCtrlHdr) })
    }

    /// Shows/updates the hardware cursor: binds `resource_id` to `scanout_id`
    /// and positions it at (x, y). resource_id=0 hides the cursor.
    ///
    /// Legacy entry point: `MODE_CURSOR` carries no hotspot, so this sends
    /// (0,0) -- exactly what Linux's legacy path does when the plane state has
    /// no hotspot. `MODE_CURSOR2` callers use
    /// [`update_cursor_with_hotspot`](Self::update_cursor_with_hotspot).
    pub fn update_cursor(&mut self, resource_id: u32, scanout_id: u32, x: u32, y: u32) -> bool {
        self.update_cursor_with_hotspot(resource_id, scanout_id, x, y, 0, 0)
    }

    /// Shows/updates the hardware cursor with an explicit hotspot.
    ///
    /// `hot_x`/`hot_y` are the active pixel inside the cursor image, as
    /// `drm_mode_cursor2` carries them (and as Linux's plane state does). They
    /// are clamped to the image: VirtIO-GPU caps the cursor at 64x64, so 63 is
    /// the last valid coordinate, and a hotspot outside the image would point
    /// the pointer at nothing.
    pub fn update_cursor_with_hotspot(
        &mut self,
        resource_id: u32,
        scanout_id: u32,
        x: u32,
        y: u32,
        hot_x: u32,
        hot_y: u32,
    ) -> bool {
        if self.cursor_queue.is_none() {
            return false;
        }
        let cmd = cursor_update_cmd(resource_id, scanout_id, x, y, hot_x, hot_y);
        match self.send_cursor_command(&cmd) {
            Some(r) if classify_response(r.hdr_type) == RespClass::OkNoData => true,
            Some(r) => {
                crate::dprintln!("[VGPU] update_cursor(rid={}) resp={:#x}", resource_id, r.hdr_type);
                false
            }
            None => {
                crate::dprintln!("[VGPU] update_cursor: cursor queue failed");
                false
            }
        }
    }

    /// Moves an already-bound hardware cursor to (x, y).
    pub fn move_cursor(&mut self, scanout_id: u32, x: u32, y: u32) -> bool {
        if self.cursor_queue.is_none() {
            return false;
        }
        let cmd = cursor_move_cmd(scanout_id, x, y);
        matches!(self.send_cursor_command(&cmd),
            Some(r) if classify_response(r.hdr_type) == RespClass::OkNoData)
    }

    /// Fetches a connected display's EDID block into `out`.
    /// Returns the number of valid EDID bytes written.
    pub fn get_edid(&mut self, scanout_id: u32, out: &mut [u8; 1024]) -> Option<usize> {
        if !self.has_edid {
            return None;
        }
        self.ensure_bufs(core::mem::size_of::<VirtioGpuGetEdid>(), 64);
        let mut resp_dma = DmaBuf::new(core::mem::size_of::<VirtioGpuRespEdid>())?;

        let mut cmd = VirtioGpuGetEdid::default();
        cmd.hdr.hdr_type = VIRTIO_GPU_CMD_GET_EDID;
        cmd.scanout_id = scanout_id;

        {
            let cmd_buf = self.cmd_buf.as_ref()?;
            unsafe {
                core::ptr::write_bytes(cmd_buf.as_mut_ptr(), 0, cmd_buf.len());
                core::ptr::copy_nonoverlapping(
                    &cmd as *const _ as *const u8,
                    cmd_buf.as_mut_ptr(),
                    core::mem::size_of::<VirtioGpuGetEdid>(),
                );
            }
        }
        let cmd_buf = self.cmd_buf.as_ref()?;
        let queue = self.ctrl_queue.as_mut()?;
        let parts: [(u64, u32, u16); 2] = [
            (cmd_buf.phys().0, core::mem::size_of::<VirtioGpuGetEdid>() as u32, 0),
            (resp_dma.phys().0, core::mem::size_of::<VirtioGpuRespEdid>() as u32, 2),
        ];
        queue.push_wait_alloc(&parts).ok()?;

        // SAFETY: device wrote the response chain before wait() returned.
        let resp = unsafe { &*(resp_dma.as_mut_ptr() as *const VirtioGpuRespEdid) };
        if resp.hdr.hdr_type != VIRTIO_GPU_RESP_OK_EDID {
            crate::dprintln!("[VGPU] get_edid({}) resp={:#x}", scanout_id, resp.hdr.hdr_type);
            return None;
        }
        let n = (resp.size as usize).min(out.len()).min(resp.edid.len());
        out[..n].copy_from_slice(&resp.edid[..n]);
        Some(n)
    }

    /// Queries capset metadata (virgl/venus capability reports).
    /// Returns `(capset_id, capset_version, capset_size)` for capset `index`.
    pub fn get_capset_info(&mut self, index: u32) -> Option<(u32, u32, u32)> {
        // Bound the guest-supplied index before it is used for anything. Our
        // caller happens to pass a bounded `0..8` loop today, but the API takes
        // a raw `u32` and `virtgpu_vq.rs` documents exactly this shape as "an
        // out-of-bounds write waiting for a guest that asks for capset 99".
        // Enforcing it here means the guarantee does not depend on every caller
        // getting it right.
        if index >= CAPSET_PROBE_LIMIT {
            crate::dprintln!(
                "[VGPU] get_capset_info: index {} out of range (limit {})",
                index, CAPSET_PROBE_LIMIT
            );
            return None;
        }
        self.ensure_bufs(
            core::mem::size_of::<VirtioGpuGetCapsetInfo>(),
            core::mem::size_of::<VirtioGpuRespCapsetInfo>(),
        );

        let mut cmd = VirtioGpuGetCapsetInfo::default();
        cmd.hdr.hdr_type = VIRTIO_GPU_CMD_GET_CAPSET_INFO;
        cmd.capset_index = index;

        {
            let cmd_buf = self.cmd_buf.as_ref()?;
            unsafe {
                core::ptr::write_bytes(cmd_buf.as_mut_ptr(), 0, cmd_buf.len());
                core::ptr::copy_nonoverlapping(
                    &cmd as *const _ as *const u8,
                    cmd_buf.as_mut_ptr(),
                    core::mem::size_of::<VirtioGpuGetCapsetInfo>(),
                );
            }
        }

        let resp = self.send_command_raw()?;
        if resp.hdr_type != VIRTIO_GPU_RESP_OK_CAPSET_INFO {
            crate::dprintln!(
                "[VGPU] get_capset_info({}) resp={:#x} flags={:#x} fence={} ctx={}",
                index, resp.hdr_type, resp.flags, resp.fence_id, resp.ctx_id
            );
            return None;
        }
        let resp_buf = self.resp_buf.as_ref()?;
        // SAFETY: response written before send_command_raw returned.
        let info = unsafe { &*(resp_buf.as_mut_ptr() as *const VirtioGpuRespCapsetInfo) };
        Some((info.capset_id, info.capset_version, info.capset_size))
    }

    /// Fetches a capset's raw data block into `out`.
    /// Returns the number of valid bytes written.
    pub fn get_capset(&mut self, capset_id: u32, version: u32, host_max_size: u32, out: &mut [u8]) -> Option<usize> {
        let cmd_len = core::mem::size_of::<VirtioGpuGetCapset>();
        let resp_len = core::mem::size_of::<VirtioGpuCtrlHdr>() + out.len();
        self.ensure_bufs(cmd_len, resp_len);

        let mut cmd = VirtioGpuGetCapset::default();
        cmd.hdr.hdr_type = VIRTIO_GPU_CMD_GET_CAPSET;
        cmd.capset_id = capset_id;
        cmd.capset_version = version;

        let cmd_buf = self.cmd_buf.as_ref()?;
        unsafe {
            core::ptr::write_bytes(cmd_buf.as_mut_ptr(), 0, cmd_buf.len());
            core::ptr::copy_nonoverlapping(
                &cmd as *const _ as *const u8,
                cmd_buf.as_mut_ptr(),
                cmd_len,
            );
        }

        let resp = self.send_command_raw()?;
        if resp.hdr_type != VIRTIO_GPU_RESP_OK_CAPSET {
            crate::dprintln!("[VGPU] get_capset(id={}, ver={}) resp={:#x}", capset_id, version, resp.hdr_type);
            return None;
        }
        let resp_buf = self.resp_buf.as_ref()?;
        let hdr_size = core::mem::size_of::<VirtioGpuCtrlHdr>();
        // Clamp to the host's advertised `max_size`, obtained from
        // GET_CAPSET_INFO by the caller.
        //
        // The capset reply carries no length field, so this is the only correct
        // bound. The previous code used
        // `resp_buf.len().saturating_sub(hdr_size).min(out.len())`, which is an
        // identity rather than a clamp -- `ensure_bufs` only grows, so the
        // response buffer is always at least `hdr + out.len()` and the second
        // term always wins. Everything the host did not write this time was
        // stale bytes from a previous reply, presented to the client as current
        // capability data.
        //
        // Linux does the same clamp against max_size (virtgpu_ioctl.c:450-452).
        let available = resp_buf.len().saturating_sub(hdr_size);
        let mut data_size = (host_max_size as usize).min(out.len()).min(available);
        if host_max_size as usize > available {
            crate::dprintln!(
                "[VGPU] get_capset(id={}, ver={}) host max_size {} exceeds buffer {}, clamping to {}",
                capset_id, version, host_max_size, available, data_size
            );
        }
        unsafe {
            core::ptr::copy_nonoverlapping(
                resp_buf.as_mut_ptr().add(hdr_size),
                out.as_mut_ptr(),
                data_size,
            );
        }
        Some(data_size)
    }

    // ========================================================================
    // VirtIO-GPU 3D Acceleration Interface (VirGL / Venus)
    // ========================================================================

    /// Creates a 3D rendering context on the host GPU.
    pub fn ctx_create(&mut self, ctx_id: u32, context_init: u32, debug_name: &str) -> bool {
        self.ensure_bufs(core::mem::size_of::<VirtioGpuCtxCreate>(), 64);
        let mut cmd = VirtioGpuCtxCreate::default();
        cmd.hdr.hdr_type = VIRTIO_GPU_CMD_CTX_CREATE;
        cmd.hdr.ctx_id = ctx_id;
        let bytes = debug_name.as_bytes();
        let len = bytes.len().min(63);
        cmd.nlen = len as u32;
        cmd.context_init = context_init;
        cmd.debug_name[..len].copy_from_slice(&bytes[..len]);

        let cmd_buf = match self.cmd_buf.as_ref() {
            Some(b) => b,
            None => return false,
        };
        unsafe {
            core::ptr::write_bytes(cmd_buf.as_mut_ptr(), 0, cmd_buf.len());
            core::ptr::copy_nonoverlapping(
                &cmd as *const _ as *const u8,
                cmd_buf.as_mut_ptr(),
                core::mem::size_of::<VirtioGpuCtxCreate>(),
            );
        }

        match self.send_command_raw() {
            Some(resp) => classify_response(resp.hdr_type) == RespClass::OkNoData,
            None => false,
        }
    }

    /// Destroys a 3D rendering context.
    pub fn ctx_destroy(&mut self, ctx_id: u32) -> bool {
        self.ensure_bufs(core::mem::size_of::<VirtioGpuCtxDestroy>(), 64);
        let mut cmd = VirtioGpuCtxDestroy::default();
        cmd.hdr.hdr_type = VIRTIO_GPU_CMD_CTX_DESTROY;
        cmd.hdr.ctx_id = ctx_id;

        let cmd_buf = match self.cmd_buf.as_ref() {
            Some(b) => b,
            None => return false,
        };
        unsafe {
            core::ptr::write_bytes(cmd_buf.as_mut_ptr(), 0, cmd_buf.len());
            core::ptr::copy_nonoverlapping(
                &cmd as *const _ as *const u8,
                cmd_buf.as_mut_ptr(),
                core::mem::size_of::<VirtioGpuCtxDestroy>(),
            );
        }

        match self.send_command_raw() {
            Some(resp) => classify_response(resp.hdr_type) == RespClass::OkNoData,
            None => false,
        }
    }

    /// Attaches a resource to a 3D rendering context.
    pub fn ctx_attach_resource(&mut self, ctx_id: u32, resource_id: u32) -> bool {
        self.ensure_bufs(core::mem::size_of::<VirtioGpuCtxResource>(), 64);
        let mut cmd = VirtioGpuCtxResource::default();
        cmd.hdr.hdr_type = VIRTIO_GPU_CMD_CTX_ATTACH_RESOURCE;
        cmd.hdr.ctx_id = ctx_id;
        cmd.resource_id = resource_id;

        let cmd_buf = match self.cmd_buf.as_ref() {
            Some(b) => b,
            None => return false,
        };
        unsafe {
            core::ptr::write_bytes(cmd_buf.as_mut_ptr(), 0, cmd_buf.len());
            core::ptr::copy_nonoverlapping(
                &cmd as *const _ as *const u8,
                cmd_buf.as_mut_ptr(),
                core::mem::size_of::<VirtioGpuCtxResource>(),
            );
        }

        match self.send_command_raw() {
            Some(resp) => classify_response(resp.hdr_type) == RespClass::OkNoData,
            None => false,
        }
    }

    /// Detaches a resource from a 3D rendering context.
    pub fn ctx_detach_resource(&mut self, ctx_id: u32, resource_id: u32) -> bool {
        self.ensure_bufs(core::mem::size_of::<VirtioGpuCtxResource>(), 64);
        let mut cmd = VirtioGpuCtxResource::default();
        cmd.hdr.hdr_type = VIRTIO_GPU_CMD_CTX_DETACH_RESOURCE;
        cmd.hdr.ctx_id = ctx_id;
        cmd.resource_id = resource_id;

        let cmd_buf = match self.cmd_buf.as_ref() {
            Some(b) => b,
            None => return false,
        };
        unsafe {
            core::ptr::write_bytes(cmd_buf.as_mut_ptr(), 0, cmd_buf.len());
            core::ptr::copy_nonoverlapping(
                &cmd as *const _ as *const u8,
                cmd_buf.as_mut_ptr(),
                core::mem::size_of::<VirtioGpuCtxResource>(),
            );
        }

        match self.send_command_raw() {
            Some(resp) => classify_response(resp.hdr_type) == RespClass::OkNoData,
            None => false,
        }
    }

    /// Allocates a 3D resource (texture, buffer, surface) on the host GPU.
    pub fn resource_create_3d(&mut self, res: &VirtioGpuResourceCreate3d) -> bool {
        self.ensure_bufs(core::mem::size_of::<VirtioGpuResourceCreate3d>(), 64);
        let mut cmd = *res;
        cmd.hdr.hdr_type = VIRTIO_GPU_CMD_RESOURCE_CREATE_3D;

        let cmd_buf = match self.cmd_buf.as_ref() {
            Some(b) => b,
            None => return false,
        };
        unsafe {
            core::ptr::write_bytes(cmd_buf.as_mut_ptr(), 0, cmd_buf.len());
            core::ptr::copy_nonoverlapping(
                &cmd as *const _ as *const u8,
                cmd_buf.as_mut_ptr(),
                core::mem::size_of::<VirtioGpuResourceCreate3d>(),
            );
        }

        match self.send_command_raw() {
            Some(resp) => classify_response(resp.hdr_type) == RespClass::OkNoData,
            None => false,
        }
    }

    /// Transfers data from guest backing memory to a 3D host resource.
    pub fn transfer_to_host_3d(
        &mut self,
        ctx_id: u32,
        resource_id: u32,
        box_: VirtioGpuBox,
        offset: u64,
        level: u32,
        stride: u32,
        layer_stride: u32,
    ) -> bool {
        self.ensure_bufs(core::mem::size_of::<VirtioGpuTransferHost3d>(), 64);
        let mut cmd = VirtioGpuTransferHost3d::default();
        cmd.hdr.hdr_type = VIRTIO_GPU_CMD_TRANSFER_TO_HOST_3D;
        cmd.hdr.ctx_id = ctx_id;
        cmd.resource_id = resource_id;
        cmd.box_ = box_;
        cmd.offset = offset;
        cmd.level = level;
        cmd.stride = stride;
        cmd.layer_stride = layer_stride;

        let cmd_buf = match self.cmd_buf.as_ref() {
            Some(b) => b,
            None => return false,
        };
        unsafe {
            core::ptr::write_bytes(cmd_buf.as_mut_ptr(), 0, cmd_buf.len());
            core::ptr::copy_nonoverlapping(
                &cmd as *const _ as *const u8,
                cmd_buf.as_mut_ptr(),
                core::mem::size_of::<VirtioGpuTransferHost3d>(),
            );
        }

        match self.send_command_raw() {
            Some(resp) => classify_response(resp.hdr_type) == RespClass::OkNoData,
            None => false,
        }
    }

    /// Transfers data from a 3D host resource to guest memory.
    /// Read back `h` full rows of `w` pixels starting at `(x, y)` into
    /// `probe_buf`, returning the buffer for inspection.
    ///
    /// TEMP-DIAG. Deliberately reads a whole ROW per command rather than
    /// scattered 1x1 pixels: one command yields 1280 pixels, which is enough to
    /// see a 64-byte (16px) horizontal repeat directly, whereas 1x1 sampling
    /// would need dozens of commands to say the same thing. Fewer commands also
    /// means less perturbation -- the previous full-frame probe was removed
    /// precisely because it changed the host's tex_id and blacked the screen.
    ///
    /// Only ever called on a couple of frames, after the flip has been
    /// programmed, and never on the ordering path.
    /// Read host texture rows back into guest memory. **Always returns `None`.**
///
/// This used to allocate a `probe_buf`, issue `TRANSFER_FROM_HOST_3D`, and
/// return the buffer's address for the caller to read. That never worked:
///
/// `TRANSFER_FROM_HOST_3D` has **no destination descriptor**. The command
/// carries a resource id, box, offset, stride and layer_stride, and the host
/// writes into *that resource's own attached iov* -- QEMU's virgl path calls
///
/// ```c
/// virgl_renderer_transfer_read_iov(tf3d.resource_id, tf3d.hdr.ctx_id,
///                                  tf3d.level, tf3d.stride,
///                                  tf3d.layer_stride, &tf3d.box,
///                                  tf3d.offset, NULL, 0);
/// ```
///
/// with a NULL destination iov (`hw/display/virtio-gpu-virgl.c`). `probe_buf`
/// was never placed in any descriptor chain, so every `[probe] f#… rep16=…`
/// line this emitted was a statistic over **uninitialised DMA**.
///
/// That matters beyond the wasted work: the docs cited `rep16` -- "the host row
/// repeats with a 16-px stride" -- as measured evidence for the shear. It was
/// never evidence of anything.
///
/// A working version would have to re-attach the resource's backing to the
/// probe buffer, read, then restore -- i.e. DETACH_BACKING + ATTACH_BACKING on
/// the resource that is currently the active scanout. That is exactly the
/// destructive operation previously recorded as changing the host's `tex_id`
/// and blackening the screen, so it cannot serve as the non-perturbing oracle
/// this was introduced to be.
///
/// The host texture layout is not observable from the guest. It needs the
/// §9.5 patched-QEMU measurement (log stride/tiling in
/// `virgl_cmd_resource_flush`) or `VIRGL_CAP_V2_SCANOUT_USES_GBM` plus a
/// host-side capture. Returning `None` is the honest answer; fabricating a
/// buffer address is not.
#[allow(unused_variables)]
pub fn probe_rows(
        &mut self,
        resource_id: u32,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Option<(u64, usize)> {
        let _ = (resource_id, x, y, w, h);
        None
    }

    /// Transfers data from a 3D host resource to guest memory, naming the
    /// context the resource is attached to.
    ///
    /// `ctx_id` is what the host uses to resolve the resource; 0 never names a
    /// context (ids start at 1) and is only the legacy wrapper's value.
    pub fn transfer_from_host_3d_ctx(
        &mut self,
        ctx_id: u32,
        resource_id: u32,
        box_: VirtioGpuBox,
        offset: u64,
        level: u32,
        stride: u32,
        layer_stride: u32,
    ) -> bool {
        self.ensure_bufs(core::mem::size_of::<VirtioGpuTransferHost3d>(), 64);
        let mut cmd = VirtioGpuTransferHost3d::default();
        cmd.hdr.hdr_type = VIRTIO_GPU_CMD_TRANSFER_FROM_HOST_3D;
        // The context the resource is attached to, exactly as the to-host
        // direction already names it. QEMU forwards this to virglrenderer as
        // the transfer's context.
        cmd.hdr.ctx_id = ctx_id;
        cmd.resource_id = resource_id;
        cmd.box_ = box_;
        cmd.offset = offset;
        cmd.level = level;
        cmd.stride = stride;
        cmd.layer_stride = layer_stride;

        let cmd_buf = match self.cmd_buf.as_ref() {
            Some(b) => b,
            None => return false,
        };
        unsafe {
            core::ptr::write_bytes(cmd_buf.as_mut_ptr(), 0, cmd_buf.len());
            core::ptr::copy_nonoverlapping(
                &cmd as *const _ as *const u8,
                cmd_buf.as_mut_ptr(),
                core::mem::size_of::<VirtioGpuTransferHost3d>(),
            );
        }

        match self.send_command_raw() {
            Some(resp) => classify_response(resp.hdr_type) == RespClass::OkNoData,
            None => false,
        }
    }

    /// Legacy `TRANSFER_FROM_HOST_3D` without a context id (ctx 0).
    ///
    /// Kept for the scanout readback path (`drm/mod.rs`) and the shadow
    /// experiment (`virtgpu_plane.rs`), which have no rendering context at
    /// hand. The virtgpu transfer ioctl uses
    /// [`transfer_from_host_3d_ctx`](Self::transfer_from_host_3d_ctx).
    pub fn transfer_from_host_3d(
        &mut self,
        resource_id: u32,
        box_: VirtioGpuBox,
        offset: u64,
        level: u32,
        stride: u32,
        layer_stride: u32,
    ) -> bool {
        self.transfer_from_host_3d_ctx(0, resource_id, box_, offset, level, stride, layer_stride)
    }

    /// Submits a raw 3D command stream (VirGL Gallium / Venus Vulkan) to a rendering context.
    /// Submit a 3D command stream (VirGL Gallium / Venus bytecode) to the host GPU.
    /// Copies directly from the caller buffer into the DMA command buffer —
    /// one copy total (no intermediate heap Vec).
    /// SAFETY: caller must have validated [cmd_ptr, cmd_ptr+cmd_len) readable.
    /// Queue a 3D submit **without waiting**, as `virtio_gpu_submit` does
    /// (virtgpu_submit.c:353-359).
    ///
    /// `cmd_ptr` must be a KERNEL-readable buffer, not a user pointer. A
    /// deferred submit outlives the ioctl, so the command has to be copied
    /// before the client can unmap or rewrite it -- see the caller in
    /// `handle_virtgpu_execbuffer`.
    ///
    /// Returns the descriptor head so the caller can correlate completions.
    pub fn submit_3d_async(
        &mut self,
        ctx_id: u32,
        ring_idx: u8,
        cmd_ptr: u64,
        cmd_len: usize,
        fence_id: Option<u64>,
    ) -> Option<u16> {
        // The wire command is `virtio_gpu_cmd_submit`: ctrl_hdr + size + pad +
        // payload. `VirtioGpuCmdSubmit3d` is exactly that head (size_of == 32),
        // so it -- not the bare 24-byte ctrl_hdr -- is the header size used for
        // both `total_out` and the payload offset. Using the bare ctrl_hdr
        // dropped the 8-byte size/pad fields, so the host read the first
        // payload word as `size` and parsed an 8-byte-shifted command stream.
        let hdr_size = core::mem::size_of::<VirtioGpuCmdSubmit3d>();
        let total_out = hdr_size + cmd_len;

        let head = self.ctrl_queue.as_mut().and_then(|q| q.alloc_head())?;
        if self.slot_bufs(head, total_out, 64).is_none() {
            if let Some(q) = self.ctrl_queue.as_mut() {
                q.release_head(head);
            }
            return None;
        }

        let mut cmd = VirtioGpuCmdSubmit3d::default();
        cmd.hdr.hdr_type = VIRTIO_GPU_CMD_SUBMIT_3D;
        cmd.hdr.ctx_id = ctx_id;
        cmd.hdr.ring_idx = ring_idx;
        if let Some(fid) = fence_id {
            cmd.hdr.flags = VIRTIO_GPU_FLAG_FENCE;
            cmd.hdr.fence_id = fid;
        }
        cmd.size = cmd_len as u32;

        let (cmd_phys, resp_phys, resp_len) = {
            let slot = match self.slot_bufs[head as usize].as_ref() {
                Some(s) => s,
                None => {
                    // Unreachable after the slot_bufs() check above, but a
                    // `?` here would leak the reserved head forever.
                    if let Some(q) = self.ctrl_queue.as_mut() {
                        q.release_head(head);
                    }
                    return None;
                }
            };
            (slot.cmd.phys().0, slot.resp.phys().0, slot.resp.len())
        };

        unsafe {
            let slot = match self.slot_bufs[head as usize].as_ref() {
                Some(s) => s,
                None => {
                    if let Some(q) = self.ctrl_queue.as_mut() {
                        q.release_head(head);
                    }
                    return None;
                }
            };
            let cmd_buf = &slot.cmd;
            if cmd_buf.len() < total_out {
                if let Some(q) = self.ctrl_queue.as_mut() {
                    q.release_head(head);
                }
                return None;
            }
            core::ptr::write_bytes(cmd_buf.as_mut_ptr(), 0, cmd_buf.len());
            core::ptr::copy_nonoverlapping(
                &cmd as *const _ as *const u8,
                cmd_buf.as_mut_ptr(),
                hdr_size,
            );
            if cmd_len > 0 {
                core::ptr::copy_nonoverlapping(
                    cmd_ptr as *const u8,
                    cmd_buf.as_mut_ptr().add(hdr_size),
                    cmd_len,
                );
            }
        }

        let parts: [(u64, u32, u16); 2] = [
            (cmd_phys, total_out as u32, 0),
            (resp_phys, resp_len as u32, 2),
        ];
        let queue = self.ctrl_queue.as_mut()?;
        // Publish head bookkeeping BEFORE the notify inside push_at: the
        // reaper reads it the moment the completion lands, and the
        // GLOBAL_VIRTIO_GPU serialisation that makes the old order safe is an
        // implicit invariant this code should not depend on. Rolled back if
        // the push fails.
        self.head_ctx[head as usize] = ctx_id;
        self.head_fence[head as usize] = fence_id.unwrap_or(0);
        self.head_counted[head as usize] = true;
        INFLIGHT.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        if queue.push_at(head, &parts).is_err() {
            queue.release_head(head);
            INFLIGHT.fetch_sub(1, core::sync::atomic::Ordering::Relaxed);
            self.head_ctx[head as usize] = 0;
            self.head_fence[head as usize] = 0;
            self.head_counted[head as usize] = false;
            return None;
        }
        Some(head)
    }

    pub fn submit_3d(
        &mut self,
        ctx_id: u32,
        ring_idx: u8,
        cmd_ptr: u64,
        cmd_len: usize,
        fence_id: Option<u64>,
    ) -> (bool, Option<u64>) {
        let hdr_size = core::mem::size_of::<VirtioGpuCmdSubmit3d>();
        let total_out = hdr_size + cmd_len;
        self.ensure_bufs(total_out, 64);

        let mut cmd = VirtioGpuCmdSubmit3d::default();
        cmd.hdr.hdr_type = VIRTIO_GPU_CMD_SUBMIT_3D;
        cmd.hdr.ctx_id = ctx_id;
        cmd.hdr.ring_idx = ring_idx;
        if let Some(fid) = fence_id {
            cmd.hdr.flags = VIRTIO_GPU_FLAG_FENCE;
            cmd.hdr.fence_id = fid;
        }
        // SUPERSEDED: the old note here said a per-submission fence "made
        // presentation worse" and that the host "signals a fence by pushing an
        // extra entry onto the named queue's used ring", so the accounting
        // desynchronised.
        //
        // That mechanism does not exist in the protocol. Linux reaps the fence
        // out of the response header of the same command
        // (virtgpu_vq.c:303):
        //
        //   if (resp->flags & VIRTIO_GPU_FLAG_FENCE) {
        //           fence_id = le64_to_cpu(resp->fence_id);
        //           virtio_gpu_fence_event_process(vgdev, fence_id);
        //   }
        //
        // so there is no extra used-ring entry and nothing to desynchronise. Our
        // send_command_raw already reads that header. The likelier cause of the
        // old regression is that a fence was requested and never signalled on our
        // side -- exactly the failure this change is meant to avoid.
        //
        // Whether the host honours it is being measured first; see the fence
        // probe above. Do not wire the bounded wait until that measurement says
        // the mechanism works.
        cmd.size = cmd_len as u32;

        // Reserve the descriptor head FIRST, so the private buffer pair can be
        // chosen for it. Previously the buffers were fetched before the head was
        // known, which is why they had to be the single shared pair.
        // Reserve the head first so the private buffer pair can be chosen for
        // it, then take the buffer borrows and the queue borrow separately --
        // two overlapping `&mut self` borrows will not compile.
        let head = match self.ctrl_queue.as_mut().and_then(|q| q.alloc_head()) {
            Some(h) => h,
            None => {
                crate::dprintln!("[submit3d] alloc_head failed len={}", cmd_len);
                return (false, None);
            }
        };
        if self
            .slot_bufs(head, hdr_size + cmd_len, 64)
            .is_none()
        {
            crate::dprintln!("[submit3d] slot_bufs failed head={} len={}", head, cmd_len);
            if let Some(q) = self.ctrl_queue.as_mut() {
                q.release_head(head);
            }
            return (false, None);
        }
        // Safe: the slot is owned by `head`, and no other in-flight command can
        // hold the same head.
        let slot = self.slot_bufs[head as usize].as_ref().unwrap();
        let cmd_buf = &slot.cmd;
        let resp_buf = &slot.resp;

        if cmd_buf.len() < total_out {
            if let Some(q) = self.ctrl_queue.as_mut() {
                q.release_head(head);
            }
            return (false, None);
        }
        unsafe {
            core::ptr::write_bytes(cmd_buf.as_mut_ptr(), 0, cmd_buf.len());
            core::ptr::copy_nonoverlapping(
                &cmd as *const _ as *const u8,
                cmd_buf.as_mut_ptr(),
                hdr_size,
            );
            if cmd_len > 0 {
                core::ptr::copy_nonoverlapping(
                    cmd_ptr as *const u8,
                    cmd_buf.as_mut_ptr().add(hdr_size),
                    cmd_len,
                );
            }
        }

        let parts: [(u64, u32, u16); 2] = [
            (cmd_buf.phys().0, total_out as u32, 0),
            (resp_buf.phys().0, resp_buf.len() as u32, 2),
        ];
        let queue = match self.ctrl_queue.as_mut() {
            Some(q) => q,
            None => return (false, None),
        };
        // Publish head bookkeeping BEFORE the notify inside push_at (the
        // reaper reads it the moment a completion lands); roll back on a
        // failed push.
        self.head_ctx[head as usize] = ctx_id;
        self.head_fence[head as usize] = fence_id.unwrap_or(0);
        self.head_counted[head as usize] = true;
        INFLIGHT.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        if queue.push_at(head, &parts).is_err() {
            crate::dprintln!("[submit3d] push_at failed head={} len={}", head, cmd_len);
            queue.release_head(head);
            INFLIGHT.fetch_sub(1, core::sync::atomic::Ordering::Relaxed);
            self.head_ctx[head as usize] = 0;
            self.head_fence[head as usize] = 0;
            self.head_counted[head as usize] = false;
            return (false, None);
        }
        // Completion wait on the reserved head.
        //
        // Fast spin first: a normal QEMU/host completion retires within this
        // budget, so the common case never pays a park.
        //
        // Then, in process context, a bounded Sleep park (see the park section
        // near `any_inflight`): the waiter keeps the device lock but hands the
        // CPU back, re-checking its own head after every wake. The reaper is
        // NOT the completer here -- it cannot run while we hold the lock -- the
        // used-ring entry is, and we consume it ourselves. The GPU INTx
        // handler (`virtio_gpu_irq`) shortens the slice via a deferred wake;
        // the slice deadline alone is the liveness guarantee, so a lost wake
        // costs one slice.
        //
        // Outside process context (early boot, IRQ/tick context, single CPU)
        // the legacy bounded spin remains, with its original generous budget:
        // host-side processing of a large virgl submit (full-frame render +
        // transfers, shader compiles) under emulation far exceeds the
        // block/network default. The budget only bounds how long this fallback
        // spins; on expiry the reaper owns the head.
        let mut completed = false;
        let mut parks = 0u32;
        for _ in 0..GPU_FAST_SPINS {
            if queue.try_retire(head) {
                completed = true;
                break;
            }
            core::hint::spin_loop();
        }
        if !completed && gpu_wait_parkable() {
            ensure_gpu_irq_routed();
            // Publishes this thread's tid so the INTx handler can wake the
            // park immediately instead of waiting out the slice; cleared on
            // every exit path, timeout included.
            let _waiter = crate::tasks::WaiterSlotGuard::publish(&GPU_WAITER_TID);
            let deadline = gpu_now_ticks().saturating_add(GPU_PARK_TIMEOUT_TICKS);
            loop {
                if queue.try_retire(head) {
                    completed = true;
                    break;
                }
                publish_gpu_last_used(queue);
                let now = gpu_now_ticks();
                if now >= deadline {
                    // Last-chance harvest: a completion that landed in this
                    // slice is still consumed, not quarantined.
                    completed = queue.try_retire(head);
                    break;
                }
                // A completion already visible to the lock-free peek needs no
                // park: re-check the ring instead of paying a slice.
                if gpu_completion_pending() {
                    continue;
                }
                let wake = now.saturating_add(GPU_PARK_SLICE_TICKS).min(deadline);
                crate::tasks::block_current_thread(crate::tasks::PendingBlock::Sleep {
                    deadline: wake,
                });
                parks += 1;
            }
            if parks > 0 {
                // TEMP-DIAG (rate-limited): proves the parked path was taken
                // and how many slices it cost. Remove with the other submit
                // traces once the async submit is the only path.
                use core::sync::atomic::{AtomicU64, Ordering as AtomOrd};
                static EPISODES: AtomicU64 = AtomicU64::new(0);
                static ROUNDS: AtomicU64 = AtomicU64::new(0);
                let n = EPISODES.fetch_add(1, AtomOrd::Relaxed);
                let rounds = ROUNDS.fetch_add(u64::from(parks), AtomOrd::Relaxed) + u64::from(parks);
                if n < 20 || n % 100 == 0 {
                    crate::dprintln!(
                        "[submit3d] parked head={} parks={} rounds_total={} done={}",
                        head,
                        parks,
                        rounds,
                        completed
                    );
                }
            }
        } else if !completed {
            const SUBMIT_SPIN_BUDGET: u32 = 300_000_000;
            for _ in 0..SUBMIT_SPIN_BUDGET {
                if queue.try_retire(head) {
                    completed = true;
                    break;
                }
                core::hint::spin_loop();
            }
        }
        if !completed {
            // Do NOT release the head and do NOT clear the fence bookkeeping:
            // a late completion would then be popped on a recycled head and
            // attributed to the next command's fence (the reaper trusts
            // head_fence[head]), raising a fence for work that has not run.
            // Leaving it allocated lets the tick reaper retire it when it
            // arrives; a wedged host costs one of MAX_INFLIGHT slots, not a
            // wrong fence. INFLIGHT stays incremented for the reaper's
            // decrement.
            crate::dprintln!(
                "[submit3d] wait_for timed out head={} len={}; left for the reaper",
                head,
                cmd_len
            );
            return (false, None);
        }
        // The head retired: `try_retire` released it, so the counter follows
        // the queue's own bookkeeping, not ours. Bookkeeping is cleared while
        // we still hold the device lock, so no reaper can observe the gap.
        self.head_ctx[head as usize] = 0;
        self.head_fence[head as usize] = 0;
        if self.head_counted[head as usize] {
            self.head_counted[head as usize] = false;
            INFLIGHT.fetch_sub(1, core::sync::atomic::Ordering::Relaxed);
        }
        let resp = unsafe { read_volatile(resp_buf.as_mut_ptr() as *const VirtioGpuCtrlHdr) };

        // Linux contract (virtgpu_vq.c:303), now measured to hold on this host
        // (docs/virgl-vs-linux.md §17): a fence requested in the command header
        // comes back in the *response* header, with FLAG_FENCE set and fence_id
        // populated. Report whichever id the host actually signalled so the
        // caller can tie it to the eventfd it handed out -- signalling an id the
        // host did not return would be a lie, and signalling nothing would hang
        // anyone polling the fence.
        // Compare the SYNC path's rejection rate against the async path's.
        // Same instrument in both places, or the two numbers mean nothing.
        if classify_response(resp.hdr_type) != RespClass::OkNoData {
            use core::sync::atomic::AtomicU64;
            static E: AtomicU64 = AtomicU64::new(0);
            static T: AtomicU64 = AtomicU64::new(0);
            let e = E.fetch_add(1, core::sync::atomic::Ordering::Relaxed) + 1;
            let t = T.fetch_add(1, core::sync::atomic::Ordering::Relaxed) + 1;
            if e == 1 || e % 100 == 0 {
                crate::dprintln!(
                    "[SYNC] virgl submit rejected: resp={:#x} cmd={:#x} | {}/{} rejected",
                    resp.hdr_type, VIRTIO_GPU_CMD_SUBMIT_3D, e, t
                );
            }
        }
        // Linux checks the response type and reports it. For SUBMIT_3D it does
        // NOT fail the submit -- `virtio_gpu_cmd_submit_3d` (virtgpu_vq.c:1355)
        // calls `virtio_gpu_queue_fenced_ctrl_buffer`, which has no error
        // return, and the only type check lives in the reaper
        // (virtgpu_vq.c:291) as a rate-limited DRM_ERROR. So this mirrors that:
        // log, do not fail.
        //
        // The gap this closes: we previously looked ONLY at FLAG_FENCE, and
        // QEMU sets FLAG_FENCE on error responses too. So a host rejection was
        // indistinguishable from success. `0x1205`
        // (VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER) on a SUBMIT_3D is specifically
        // QEMU reporting a failed `virgl_renderer_submit_cmd()` -- exactly the
        // signal that was being swallowed.
        if classify_response(resp.hdr_type) != RespClass::OkNoData {
            use core::sync::atomic::{AtomicU64, Ordering::Relaxed};
            static ERR: AtomicU64 = AtomicU64::new(0);
            static TOT: AtomicU64 = AtomicU64::new(0);
            let e = ERR.fetch_add(1, Relaxed) + 1;
            let t = TOT.fetch_add(1, Relaxed) + 1;
            // First one in full, then a running ratio: a single line cannot tell
            // a systematic failure from a startup artefact.
            if e == 1 || e % 100 == 0 {
                crate::dprintln!(
                    "[submit3d] host rejected submit: resp={:#x} cmd={:#x} | {}/{} rejected",
                    resp.hdr_type, VIRTIO_GPU_CMD_SUBMIT_3D, e, t
                );
            }
        }

        // Only an echo of the id we requested may enter the cascade: a host
        // returning a different id would otherwise raise another fence early
        // (the same rule the reaper applies in reap_all_completions).
        let signalled = if resp.flags & VIRTIO_GPU_FLAG_FENCE != 0 {
            match fence_id {
                Some(req_id) if resp.fence_id == req_id => Some(resp.fence_id),
                Some(req_id) => {
                    crate::dprintln!(
                        "[fence3d] WARN: fence echo mismatch requested={} got={}; not cascading",
                        req_id,
                        resp.fence_id
                    );
                    None
                }
                // Nothing was requested from this command: an echo is not
                // ours to cascade.
                None => None,
            }
        } else {
            None
        };
        if fence_id.is_some() && resp.flags & VIRTIO_GPU_FLAG_FENCE == 0 {
            // Requested but not returned. That is a host that ignored the
            // request; report it rather than pretending a fence exists.
            crate::dprintln!(
                "[fence3d] WARN: fence {} requested but host did not signal it (resp_flags={:#x})",
                fence_id.unwrap_or(0), resp.flags
            );
        }

        (classify_response(resp.hdr_type) == RespClass::OkNoData, signalled)
    }

    /// Copies a region from src_res to dst_res via virgl CCMD 17 (RESOURCE_COPY_REGION) on host GPU.
    pub fn resource_copy_region_3d(
        &mut self,
        ctx_id: u32,
        dst_res: u32,
        src_res: u32,
        width: u32,
        height: u32,
    ) -> bool {
        self.ctx_attach_resource(ctx_id, dst_res);
        self.ctx_attach_resource(ctx_id, src_res);
        let cmd: [u32; 14] = [
            (13 << 16) | 17, // VIRGL_CMD0(VIRGL_CCMD_RESOURCE_COPY_REGION, 0, 13)
            dst_res,
            0, // dst_level
            0, // dst_x
            0, // dst_y
            0, // dst_z
            src_res,
            0, // src_level
            0, // src_x
            0, // src_y
            0, // src_z
            width,
            height,
            1, // depth
        ];
        let (ok, _) = self.submit_3d(ctx_id, 0, cmd.as_ptr() as u64, core::mem::size_of_val(&cmd), None);
        ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blob_align_falls_back_on_unusable_config() {
        // No feature: the field is not meaningful, whatever it says.
        assert_eq!(blob_align(false, 65536), 4096);
        assert_eq!(blob_align(false, 0), 4096);
        // Feature negotiated but the host has no usable opinion.
        assert_eq!(blob_align(true, 0), 4096, "0 means 'no opinion'");
        assert_eq!(blob_align(true, 3), 4096, "not a power of two");
        assert_eq!(blob_align(true, 1), 4096, "smaller than the page we allocate in");
        assert_eq!(blob_align(true, 2048), 4096, "smaller than the page we allocate in");
        // A real host value is used verbatim; 4096 stays 4096.
        assert_eq!(blob_align(true, 4096), 4096);
        assert_eq!(blob_align(true, 65536), 65536);
    }

    #[test]
    fn cursor_update_carries_hotspot() {
        let c = cursor_update_cmd(7, 0, 10, 20, 3, 4);
        assert_eq!(c.hdr.hdr_type, VIRTIO_GPU_CMD_UPDATE_CURSOR);
        assert_eq!((c.pos.x, c.pos.y), (10, 20));
        assert_eq!(c.resource_id, 7);
        assert_eq!((c.hot_x, c.hot_y), (3, 4), "the hotspot must reach the wire command");
    }

    #[test]
    fn cursor_update_clamps_hotspot_to_image() {
        // VirtIO-GPU caps the cursor at 64x64: 63 is the last valid pixel.
        let c = cursor_update_cmd(1, 0, 0, 0, 64, u32::MAX);
        assert_eq!((c.hot_x, c.hot_y), (63, 63));
    }

    #[test]
    fn cursor_move_carries_no_resource_or_hotspot() {
        let c = cursor_move_cmd(2, 5, 6);
        assert_eq!(c.hdr.hdr_type, VIRTIO_GPU_CMD_MOVE_CURSOR);
        assert_eq!((c.pos.scanout_id, c.pos.x, c.pos.y), (2, 5, 6));
        assert_eq!(c.resource_id, 0);
        assert_eq!((c.hot_x, c.hot_y), (0, 0));
    }

    #[test]
    fn vblank_clock_reports_last_recorded_edge() {
        // 1.234567890 s -> seq 7, 1 s, 234567 us.
        record_vblank(7, 1_234_567_890);
        assert_eq!(current_vblank(), (7, 1, 234_567));
        // Later edge: the counter and the timestamp move together.
        record_vblank(8, 2_000_000_001);
        assert_eq!(current_vblank(), (8, 2, 0));
    }
}
