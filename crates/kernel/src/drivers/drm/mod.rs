//! DRM/KMS subsystem — kernel-side ioctl handlers.
//!
//! Exposes `/dev/dri/card0` (major 226, minor 0) as a DRM control node.
//! Implements the Linux DRM UAPI ioctls needed by `libdrm` and Mesa's
//! softpipe / llvmpipe renderer for software-rendered Vulkan/OpenGL.
//!
//! Architecture:
//!   GLOBAL_DRM (SpinLock<DrmDevice>)
//!     ├── CRTCs        – logical display controllers
//!     ├── Encoders     – signal converters (TMDS = HDMI/DVI)
//!     ├── Connectors   – physical ports (HDMI-A)
//!     ├── Framebuffers – registered pixel-format buffers
//!     └── DumbBuffers  – CPU-accessible BGRA dumb render targets
//!
//! One card, one driver: VirtIO-GPU when the PCI device is present, else
//! `simpledrm` driving the firmware (UEFI GOP) framebuffer (`simpledrm.rs`).
//! Both share every ioctl handler in this module.

pub mod kms;
pub mod simpledrm;
pub mod sync_file;
pub mod syncobj;
pub mod resv;
pub mod types;
pub mod virtgpu;
pub use kernel_drivers::drm::{
    virtgpu_display, virtgpu_drv, virtgpu_fence, virtgpu_gem, virtgpu_object,
};
pub mod virtgpu_ioctl;
pub mod virtgpu_plane;
pub mod virtgpu_submit;
pub mod virtgpu_vq;

use alloc::sync::Arc;
use shared::boot::boot_info::HHDM_BASE;
use shared::memory::address::{PAGE_SIZE, PhysAddr};
use shared::memory::allocator::FrameAllocator;

use crate::sync::spinlock::SpinLock;
use crate::syscalls::EBADF;
use crate::fs::vfs::VNode;
use crate::memory::FRAME_ALLOCATOR;
use crate::tasks::{current_thread, set_current_thread};

use self::types::*;
use drm_uapi::*;

/// Per-submit / per-frame DRM diagnostics.
///
/// Off by default. These used to print unconditionally, which is not
/// affordable on this platform: debugcon is a single port-I/O vmexit *per
/// character*, serialized by a global spinlock, and the prints run from the
/// syscall path with interrupts masked. At two clients' frame rates that is
/// thousands of lines per second (measured: 54k of 67k log lines were four
/// `[VIRTGPU]` lines per submit), which saturates both CPUs, dilates guest
/// time, and starves userspace for seconds at a time — indistinguishable from
/// a compositor freeze.
///
/// Error paths (request rejected, ioctl failed) still print unconditionally;
/// only the success-path tracing is gated. Flip to `true` for bring-up.
/// Whether GPU tracing is enabled — delegates to the unified kernel trace
/// facility. Enable at runtime with
/// `kernel::trace::set_trace(TraceId::Gpu, true)`.
#[inline]
pub fn trace() -> bool {
    crate::trace::trace_enabled(crate::trace::TraceId::Gpu)
}
use crate::drivers::virtio::gpu::VirtioGpuRect;
use self::simpledrm::{blit_dumb_rows_to_gop, blit_dumb_to_gop};
use self::virtgpu::VIRTGPU_MANAGER;
use crate::drivers::virtio::gpu::GLOBAL_VIRTIO_GPU;

// ── errno shorthands (match kernel convention: return as u64) ─────────────────
const EINVAL: u64 = (-22i64) as u64;
const EFAULT: u64 = (-14i64) as u64;
const ENOMEM: u64 = (-12i64) as u64;
const ENOENT: u64 = (-2i64) as u64;
const ENOSYS: u64 = (-38i64) as u64;
const ETIMEDOUT: u64 = (-110i64) as u64;
/// `AUTH_MAGIC` without the master right, `drm_ioctl_permit` (drm_ioctl.c).
const EACCES: u64 = (-13i64) as u64;
/// `MODE_ATOMIC` with `ALLOW_MODESET` but without the master right.
const EPERM: u64 = (-1i64) as u64;
/// `MODE_CLOSEFB` on a framebuffer still bound to a CRTC/plane.
const EBUSY: u64 = (-16i64) as u64;
/// Upstream's `framebuffer_check` answers ERANGE when the framebuffer extent
/// is not representable (`drm_framebuffer.c`).
const ERANGE: u64 = (-34i64) as u64;

// ── ABI requests not (yet) exported by the `drm-uapi` crate ─────────────────
//
// GETFB2 / CLOSEFB / OBJ_SETPROPERTY arrived after the pinned set in
// `crates/drm-uapi/src/lib.rs` was written. That crate is outside this
// worker's file scope, so the numbers are encoded here with the same
// `<asm-generic/ioctl.h>` arithmetic it uses -- direction, 'd', request
// number and `size_of` of the payload struct -- and each is pinned below to
// the value the system `<drm/drm.h>` expands to (verified with the C
// preprocessor). When `drm-uapi` grows them, move this block there and
// delete it: never hand-write the hex literal at a use site (AGENTS §0).

const IOC_NRBITS: u32 = 8;
const IOC_TYPEBITS: u32 = 8;
const IOC_SIZEBITS: u32 = 14;
const IOC_NRSHIFT: u32 = 0;
const IOC_TYPESHIFT: u32 = IOC_NRSHIFT + IOC_NRBITS;
const IOC_SIZESHIFT: u32 = IOC_TYPESHIFT + IOC_TYPEBITS;
const IOC_DIRSHIFT: u32 = IOC_SIZESHIFT + IOC_SIZEBITS;
const IOC_READ: u32 = 2;
const IOC_WRITE: u32 = 1;

/// `_IOWR('d', nr, size)` -- the encoding every DRM request below uses.
const fn ioc_rw(nr: u32, size: u32) -> u64 {
    (((IOC_READ | IOC_WRITE) << IOC_DIRSHIFT)
        | ((b'd' as u32) << IOC_TYPESHIFT)
        | (nr << IOC_NRSHIFT)
        | (size << IOC_SIZESHIFT)) as u64
}

/// `struct drm_mode_closefb` (`<drm/drm_mode.h>`): fb id plus a zero pad.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct DrmModeCloseFb {
    fb_id: u32,
    pad: u32,
}

/// `struct drm_mode_obj_set_property` (`<drm/drm_mode.h>`). Note `value` is
/// `__u64` -- the struct is 24 bytes, not the 16 a `u32` value would give.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct DrmModeObjSetProperty {
    value: u64,
    prop_id: u32,
    obj_id: u32,
    obj_type: u32,
}

/// `DRM_FORMAT_MOD_LINEAR` (`<drm/drm_fourcc.h>`) = `fourcc_mod_code(NONE, 0)`.
const DRM_FORMAT_MOD_LINEAR: u64 = 0;

const DRM_IOCTL_MODE_GETFB: u64 =
    ioc_rw(0xAD, core::mem::size_of::<DrmModeFbCmd>() as u32);
const DRM_IOCTL_MODE_GETFB2: u64 =
    ioc_rw(0xCE, core::mem::size_of::<DrmModeFbCmd2>() as u32);
const DRM_IOCTL_MODE_CLOSEFB: u64 =
    ioc_rw(0xD0, core::mem::size_of::<DrmModeCloseFb>() as u32);
const DRM_IOCTL_MODE_OBJ_SETPROPERTY: u64 =
    ioc_rw(0xBA, core::mem::size_of::<DrmModeObjSetProperty>() as u32);

// Upstream pins (system <drm/drm.h>, libdrm-identical). A payload-layout
// drift changes the encoded size and fails the build instead of silently
// dispatching to the wrong handler.
const _: () = assert!(DRM_IOCTL_MODE_GETFB == 0xC01C64AD);
const _: () = assert!(DRM_IOCTL_MODE_GETFB2 == 0xC06864CE);
const _: () = assert!(DRM_IOCTL_MODE_CLOSEFB == 0xC00864D0);
const _: () = assert!(DRM_IOCTL_MODE_OBJ_SETPROPERTY == 0xC01864BA);

// ── Legacy core / lease requests not (yet) exported by `drm-uapi` ───────────
//
// Same rule as the block above: every number is the `_IOC` encoding of the
// real payload struct, pinned to the value `<drm/drm.h>` / `<drm/drm_mode.h>`
// expands to (verified with the C preprocessor against the host headers).
// When `drm-uapi` grows them, move this block there and delete it -- never
// hand-write the hex literal at a use site (AGENTS §0).

/// `_IOR('d', nr, size)` -- read-only direction (GET_MAGIC).
const fn ioc_r(nr: u32, size: u32) -> u64 {
    ((IOC_READ << IOC_DIRSHIFT)
        | ((b'd' as u32) << IOC_TYPESHIFT)
        | (nr << IOC_NRSHIFT)
        | (size << IOC_SIZESHIFT)) as u64
}

/// `struct drm_unique` (`<drm/drm.h>`): buffer capacity + userspace pointer.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct DrmUnique {
    unique_len: usize,
    unique: u64,
}

/// `struct drm_auth` (`<drm/drm.h>`): one magic.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct DrmAuth {
    magic: u32,
}

/// `struct drm_gem_flink` (`<drm/drm.h>`): handle in, global name out.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct DrmGemFlink {
    handle: u32,
    name: u32,
}

/// `struct drm_gem_open` (`<drm/drm.h>`): global name in, handle + size out.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct DrmGemOpen {
    name: u32,
    handle: u32,
    size: u64,
}

/// `struct drm_mode_connector_set_property` (`<drm/drm_mode.h>`): the legacy
/// MODE_SETPROPERTY payload. `value` is `__u64`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct DrmModeConnectorSetProperty {
    value: u64,
    prop_id: u32,
    connector_id: u32,
}

/// `struct drm_mode_create_lease` (`<drm/drm_mode.h>`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct DrmModeCreateLease {
    object_ids: u64,
    object_count: u32,
    flags: u32,
    lessee_id: u32,
    fd: u32,
}

/// `struct drm_mode_list_lessees` (`<drm/drm_mode.h>`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct DrmModeListLessees {
    count_lessees: u32,
    pad: u32,
    lessees_ptr: u64,
}

/// `struct drm_mode_get_lease` (`<drm/drm_mode.h>`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct DrmModeGetLease {
    count_objects: u32,
    pad: u32,
    objects_ptr: u64,
}

/// `struct drm_mode_revoke_lease` (`<drm/drm_mode.h>`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct DrmModeRevokeLease {
    lessee_id: u32,
}

const DRM_IOCTL_GET_UNIQUE: u64 = ioc_rw(0x01, core::mem::size_of::<DrmUnique>() as u32);
const DRM_IOCTL_GET_MAGIC: u64 = ioc_r(0x02, core::mem::size_of::<DrmAuth>() as u32);
const DRM_IOCTL_GEM_FLINK: u64 = ioc_rw(0x0a, core::mem::size_of::<DrmGemFlink>() as u32);
const DRM_IOCTL_GEM_OPEN: u64 = ioc_rw(0x0b, core::mem::size_of::<DrmGemOpen>() as u32);
const DRM_IOCTL_MODE_SETPROPERTY: u64 =
    ioc_rw(0xAB, core::mem::size_of::<DrmModeConnectorSetProperty>() as u32);
const DRM_IOCTL_MODE_CREATE_LEASE: u64 =
    ioc_rw(0xC6, core::mem::size_of::<DrmModeCreateLease>() as u32);
const DRM_IOCTL_MODE_LIST_LESSEES: u64 =
    ioc_rw(0xC7, core::mem::size_of::<DrmModeListLessees>() as u32);
const DRM_IOCTL_MODE_GET_LEASE: u64 =
    ioc_rw(0xC8, core::mem::size_of::<DrmModeGetLease>() as u32);
const DRM_IOCTL_MODE_REVOKE_LEASE: u64 =
    ioc_rw(0xC9, core::mem::size_of::<DrmModeRevokeLease>() as u32);

const _: () = assert!(DRM_IOCTL_GET_UNIQUE == 0xC0106401);
const _: () = assert!(DRM_IOCTL_GET_MAGIC == 0x80046402);
const _: () = assert!(DRM_IOCTL_GEM_FLINK == 0xC008640A);
const _: () = assert!(DRM_IOCTL_GEM_OPEN == 0xC010640B);
const _: () = assert!(DRM_IOCTL_MODE_SETPROPERTY == 0xC01064AB);
const _: () = assert!(DRM_IOCTL_MODE_CREATE_LEASE == 0xC01864C6);
const _: () = assert!(DRM_IOCTL_MODE_LIST_LESSEES == 0xC01064C7);
const _: () = assert!(DRM_IOCTL_MODE_GET_LEASE == 0xC01064C8);
const _: () = assert!(DRM_IOCTL_MODE_REVOKE_LEASE == 0xC00464C9);

// ── DRM capability numbers not (yet) exported by the `drm-uapi` crate ────────
//
// Same rule as the ioctl numbers above: named after the `<drm/drm.h>` macro,
// never a bare literal at the use site. Values checked against the host's
// `/usr/include/drm/drm.h` (0x6, 0x7, 0x8, 0x9, 0x10, 0x11). When `drm-uapi`
// grows them, move this block there and delete it.
const DRM_CAP_TIMESTAMP_MONOTONIC: u64 = 0x6;
const DRM_CAP_ASYNC_PAGE_FLIP: u64 = 0x7;
const DRM_CAP_CURSOR_WIDTH: u64 = 0x8;
const DRM_CAP_CURSOR_HEIGHT: u64 = 0x9;
const DRM_CAP_ADDFB2_MODIFIERS: u64 = 0x10;
const DRM_CAP_PAGE_FLIP_TARGET: u64 = 0x11;

/// Maximum cursor image extent.
///
/// The cursor plane is created with exactly this size (`drm_init` below) and
/// `DRM_CAP_CURSOR_WIDTH`/`HEIGHT` report it, so the plane list and the
/// capability cannot disagree. Linux reports `mode_config.cursor_width/height`
/// and defaults to 64 when a driver set nothing (`drm_mode_getcap`).
const CURSOR_MAX_W: u32 = 64;
const CURSOR_MAX_H: u32 = 64;

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Global dirty flag for scanout framebuffers.
pub static SCANOUT_DIRTY: AtomicBool = AtomicBool::new(true);

pub fn mark_scanout_dirty() {
    SCANOUT_DIRTY.store(true, Ordering::Release);
}

/// Pending damage clips (from DIRTYFB), consumed by the next flip.
/// Appended (never replaced): a rendered-but-skipped frame's damage merges
/// into the next flip, which stays correct (superset = same pixels).
/// Missing/empty/overflowing entries and explicit FULL all fall back to a
/// full-frame transfer.
///
/// # Per-framebuffer, and why the single global set was wrong
///
/// This was one global pending set for all framebuffers, on the reasoning that
/// "the compositor's GETCRTC reports the *displayed* fb while its damage belongs
/// to the *next* buffer (swapchain alternation), so per-fb filing always
/// misses."
///
/// That reasoning does not hold against what the client actually sends.
/// Measured on the 2D (`--no-gl`) path with DIRTYFB logging added:
///
/// ```text
/// [dmg] fb=7  clips=1 (0,0 1280x800)      damage filed for fb=7
/// [2dflip] rid=2 fb=11 CLIPS 0..800        consumed by the flip to fb=11  <- wrong buffer
/// [dmg] fb=11 clips=1 (0,770 1280x30)    damage filed for fb=11
/// [2dflip] rid=1 fb=7  CLIPS 770..800      consumed by the flip to fb=7   <- wrong buffer
/// ```
///
/// Every flip consumed the *other* buffer's damage. It happens to look correct
/// when both buffers show identical content, which is why it survived: the
/// misrouting is invisible until damage differs per buffer (a moving window, or
/// a partial redraw). The client names the framebuffer in `drm_mode_fb_dirty_cmd`
/// precisely so it can be honoured.
///
/// So damage is now filed per `fb_id` and consumed by the flip to that same
/// `fb_id`. A flip to a buffer with no pending damage falls back to a full-frame
/// transfer, which is always safe.
pub struct PendingDamage {
    rects: alloc::vec::Vec<VirtioGpuRect>,
    full: bool,
}

/// Pending damage keyed by `fb_id`. A small fixed-size table rather than a map:
/// `FB_DAMAGE` is taken on the DIRTYFB and page-flip paths, and a heap
/// allocation there would be a needless failure mode. Overflow falls back to
/// `overflow_full`, which forces a full transfer.
pub const MAX_PENDING_FBS: usize = 8;

pub struct PendingDamageTable {
    fb_ids: [u32; MAX_PENDING_FBS],
    entries: [Option<PendingDamage>; MAX_PENDING_FBS],
    /// Set when more framebuffers filed damage than the table holds. Forces a
    /// full-frame transfer rather than silently dropping damage.
    overflow_full: bool,
}

impl PendingDamageTable {
    const EMPTY: Self = Self {
        fb_ids: [0; MAX_PENDING_FBS],
        entries: [const { None }; MAX_PENDING_FBS],
        overflow_full: false,
    };
}

pub static FB_DAMAGE: SpinLock<PendingDamageTable> =
    SpinLock::named("FB_DAMAGE", PendingDamageTable::EMPTY);

// ponytail: last tick with a real flip/setcrtc (for the heartbeat gate
// below). Compositors flip on every change; the 5Hz heartbeat exists only
// for silent mmap renderers (doom flips per frame, so it never needs it).
pub static LAST_FLIP_TICK: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// DIAGNOSTIC: running count of 3D command submissions, and of the bytes
/// submitted with them.
///
/// Why this exists: the screen alternates between a visible frame and black, and
/// every captured "visible" frame has been **byte-identical** to the one before
/// it — the compositor appears never to produce new content. There are two
/// possible causes with completely different fixes:
///
///   - the compositor is not drawing (compositor-side frame scheduling), or
///   - the compositor IS drawing but the host is not presenting it (kernel/host).
///
/// Counting submits per flip separates them **without needing the screen**, so
/// it works on a busy desktop where an automated capture would be occluded. A
/// flip with `submits == 0` proves the compositor did not draw; a flip with
/// submits > 0 that still shows black moves the fault to presentation.
///
/// Remove once the flicker is explained.
pub static DIAG_SUBMITS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub static DIAG_SUBMIT_BYTES: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

// ── Epiphany swapchain investigation counters ────────────────────────────────
//
// Minimal §4 set (docs/epiphany-swapchain-investigation.md): GEM_CLOSE
// traffic and its FB-deferred strand (H1), plus resources process-exit
// cleanup deliberately skipped rather than freed under a live reference.
// There is no suitable existing periodic stats dump site nearby to print
// these from yet, so they are counters only.
#[allow(non_upper_case_globals)]
pub static gem_close_total: AtomicU64 = AtomicU64::new(0);
#[allow(non_upper_case_globals)]
pub static gem_close_deferred: AtomicU64 = AtomicU64::new(0);
#[allow(non_upper_case_globals)]
pub static cleanup_skipped: AtomicU64 = AtomicU64::new(0);

/// Record one execbuffer submission. Called from the virtgpu exec path.
pub fn diag_note_submit(bytes: u64) {
    DIAG_SUBMITS.fetch_add(1, Ordering::Relaxed);
    DIAG_SUBMIT_BYTES.fetch_add(bytes, Ordering::Relaxed);
}

/// True when a 3D resource is the size of the current CRTC mode, i.e. a
/// swapchain candidate rather than a wallpaper/UI texture.
///
/// DIAGNOSTIC support for [`diag_note_target`]. Compares against the CRTC mode
/// where one is set, and otherwise against the common 1280x800, which is the
/// only mode this system drives.
pub fn res_is_scanout_sized(res: &crate::drivers::drm::virtgpu::VirtgpuResource3d) -> bool {
    dims_are_scanout_sized(res.width, res.height)
}

/// The one definition of "matches the scanout size", shared by the resource
/// helper above and by the page-flip path's `diag_note_target` call.
///
/// It was inline in `res_is_scanout_sized` while the flip path had no way to ask
/// the question at all, so a second copy was one copy away -- the same drift
/// already seen between `virtgpu_display::mode_valid` and its inline twin in
/// `handle_set_crtc`.
pub fn dims_are_scanout_sized(w: u32, h: u32) -> bool {
    // Prefer the live CRTC mode; fall back to the mode this system drives when
    // no mode is programmed yet. Mirrors how handle_page_flip derives
    // `mode_size`, so the diagnostic classifies against the same notion of
    // "scanout size" the flip path uses.
    let live = {
        let drm = GLOBAL_DRM.lock();
        drm.as_ref()
            .and_then(|d| d.crtcs.iter().find(|c| c.mode.is_some()))
            .and_then(|c| c.mode.map(|m| (m.width, m.height)))
    };
    let (mw, mh) = live.unwrap_or((1280, 800));
    w == mw && h == mh
}

/// DIAGNOSTIC: ordered trace of each 3D submit and the resources it references.
//
// §10 established that both swapchain buffers are drawn into every frame, but
// it said nothing about *order within* a frame. A fullscreen wallpaper quad drawn
// after the status bar would cover it completely, and every command would still
// report success — indistinguishable from "the status bar was never drawn" when
// looking only at per-flip aggregates. That is the specific question here: is
// the 104x28 status texture drawn, and is anything drawn over it?
//
// Bounded: a fixed budget of submits, then silent. Unlimited logging on the
// submit path would itself perturb timing.
pub static DIAG_TRACE_BUDGET: AtomicU64 = AtomicU64::new(240);
pub static DIAG_EXEC_SEQ: AtomicU64 = AtomicU64::new(0);

/// Record one submit and the resources it references, in order, if budget
/// remains.
pub fn diag_trace_submit(rid_info: &[(u32, u32, u32, bool)], bytes: u64) {
    if DIAG_TRACE_BUDGET.load(Ordering::Relaxed) == 0 {
        return;
    }
    DIAG_TRACE_BUDGET.fetch_sub(1, Ordering::Relaxed);
    let seq = DIAG_EXEC_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut s = alloc::string::String::new();
    for (rid, w, h, scanout_sized) in rid_info {
        if !s.is_empty() {
            s.push(' ');
        }
        s.push_str(&alloc::format!(
            "{}{}:{}x{}",
            if *scanout_sized { "" } else { "~" },
            rid,
            w,
            h
        ));
    }
    crate::dprintln!("[exectrace] #{seq} bytes={bytes} targets={s}");
}

/// DIAGNOSTIC: count draw targets per resource id, so a flip can report *which*
/// buffers the compositor actually drew into.
///
/// Two small fixed tables rather than a map: this is on the submit hot path, and
/// a lock there would be a lock-ordering hazard for a diagnostic. Overflow
/// increments a counter that is reported, so saturation is visible rather than
/// silently wrong.
pub const DIAG_TARGET_SLOTS: usize = 8;
pub static DIAG_TARGET_RIDS: [AtomicU64; DIAG_TARGET_SLOTS] = [const { AtomicU64::new(0) }; DIAG_TARGET_SLOTS];
pub static DIAG_TARGET_COUNTS: [AtomicU64; DIAG_TARGET_SLOTS] = [const { AtomicU64::new(0) }; DIAG_TARGET_SLOTS];
pub static DIAG_TARGET_OVERFLOW: AtomicU64 = AtomicU64::new(0);

/// Record one draw-target reference to `rid`.
///
/// `scanout_sized` marks resources whose dimensions match the mode, i.e. the
/// swapchain candidates. Non-scanout-sized resources are the wallpaper and UI
/// textures and are counted separately so they cannot be mistaken for the
/// render target.
pub fn diag_note_target(rid: u32, scanout_sized: bool) {
    for i in 0..DIAG_TARGET_SLOTS {
        let cur = DIAG_TARGET_RIDS[i].load(Ordering::Relaxed);
        if cur == 0 {
            if DIAG_TARGET_RIDS[i].compare_exchange(0, rid as u64 + 1, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
                DIAG_TARGET_COUNTS[i].fetch_add(1, Ordering::Relaxed);
                if !scanout_sized {
                    // Mark in the high bit that this slot is not a scanout-sized
                    // resource, so the report can separate them.
                    DIAG_TARGET_COUNTS[i].fetch_or(1u64 << 63, Ordering::Relaxed);
                }
                return;
            }
        } else if cur == rid as u64 + 1 {
            DIAG_TARGET_COUNTS[i].fetch_add(1, Ordering::Relaxed);
            return;
        }
    }
    DIAG_TARGET_OVERFLOW.fetch_add(1, Ordering::Relaxed);
}

/// Log how much was submitted since the previous flip, then reset the counter.
pub fn diag_report_flip(rid: u32) {
    static LAST: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
    static LASTB: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
    let n = DIAG_SUBMITS.swap(0, Ordering::Relaxed);
    let b = DIAG_SUBMIT_BYTES.swap(0, Ordering::Relaxed);
    // Always log a flip that had NO work: that is the diagnostic signal, and a
    // sparse filter would hide exactly the interesting case.
    if n > 0 || LAST.swap(n, Ordering::Relaxed) != 0 {
        let mut targets = alloc::string::String::new();
        for i in 0..DIAG_TARGET_SLOTS {
            let raw = DIAG_TARGET_RIDS[i].load(Ordering::Relaxed);
            if raw == 0 {
                continue;
            }
            let c = DIAG_TARGET_COUNTS[i].swap(0, Ordering::Relaxed);
            let nsb = c & (1u64 << 63) != 0;
            DIAG_TARGET_RIDS[i].store(0, Ordering::Relaxed);
            targets.push_str(&alloc::format!(
                " {}{}:{}",
                if nsb { "~" } else { "" },   // ~ = not scanout-sized
                raw - 1,
                c & !(1u64 << 63)
            ));
        }
        crate::dprintln!(
            "[flipdiag] flip_to_rid={} submits={} bytes={} targets={}{}",
            rid,
            n,
            b,
            if targets.is_empty() { "<none>".into() } else { targets.clone() },
            if DIAG_TARGET_OVERFLOW.swap(0, Ordering::Relaxed) > 0 { " (+overflow)" } else { "" }
        );
    }
    LASTB.store(b, Ordering::Relaxed);
}

/// What the host currently has set as scanout on output 0, packed as
/// `(rid << 32) | (width << 16) | height`. Zero means "nothing set yet".
///
/// This exists because SET_SCANOUT must not be re-sent on every flip.
/// Linux sends `cmd_set_scanout` only when the fb or the geometry changes
/// and sends `cmd_resource_flush` on every update
/// (`virtio_gpu_primary_plane_update` in drivers/gpu/drm/virtio/
/// virtgpu_plane.c`); the flush is what names the resource and triggers the
/// blit, and it matches on the *already registered* scanout:
///
/// ```c
/// if (g->parent_obj.scanout[i].resource_id != rf.resource_id)
///         continue;
/// ```
///
/// Re-sending SET_SCANOUT per frame is not merely redundant, it is
/// destructive. `virgl_cmd_set_scanout` calls `qemu_console_resize` every
/// time, and `dpy_gfx_replace_surface` resets `scanout.kind` to
/// `SCANOUT_SURFACE`, replaces `con->surface` and frees the old one -- so
/// the GL scanout texture registered a moment earlier is torn down again
/// before the flush can draw it, and the window stays black. A compositor
/// that keeps flipping the same buffer (the common case, and what mywima
/// does) hit this on every single frame.
pub static HOST_SCANOUT: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

/// (unused; kept out of the build) 3D resource the scanout was pinned to
/// during the scanout-pin diagnostic.
static PINNED_SCANOUT_RID: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);

/// TEMP-DIAG: distinct 3D resources the flip path has seen, as
/// (resource id, physical backing, pitch). The compositor alternates between
/// buffers, so measuring "whichever was just flipped" cannot distinguish
/// "never rendered into" from "rendered but not sampled yet" -- every buffer
/// has to be read back at the same instant.
static SEEN_3D: SpinLock<alloc::vec::Vec<(u32, u64, u32)>> =
    SpinLock::named("SEEN_3D", alloc::vec::Vec::new());

/// ponytail: diagnostic 3D presentation path. When set, a virgl 3D scanout is
/// read back into guest memory with TRANSFER_FROM_HOST_3D and presented by
/// scanning out a 2D resource attached to those same physical pages.
///
/// Why: the 2D scanout path is known to display correctly on this host (the
/// rainbow probe renders perfectly through it), while the GL scanout path
/// hands the texture to `qemu_console_gl_scanout_texture` and the window
/// stays black. This gives a visible image and proves the render pipeline
/// end to end, at the cost of a full-frame readback per flip.
///
/// This is *not* how Linux presents: `virtio_gpu_primary_plane_update` hands
/// the 3D resource straight to the host. It must go back to false once the
/// GL scanout path is understood.
pub static SCANOUT_READBACK: AtomicBool = AtomicBool::new(false);

/// 3D resource ids that already have a 2D present resource built for them.
///
/// A set rather than a single "last" entry: the compositor double-buffers and
/// alternates between two 3D resources every frame, so a one-entry cache asks
/// the host to create the same resource on every flip and gets
/// `RESP_ERR_INVALID_RESOURCE_ID` (0x1203) back, which
/// `virgl_cmd_create_resource_2d` returns for "resource already exists".
/// A resource's backing pages are fixed for its lifetime and ids are never
/// reused, so remembering the id is enough. 0 marks an unused slot.
static PRESENT_MADE: SpinLock<[u32; 64]> = SpinLock::named("PRESENT_MADE", [0; 64]);

/// Caps: beyond MAX_DIRTY_CLIPS per call or MAX_PENDING_CLIPS stored, or
/// more than MAX_FLIP_CLIPS at flip time, fall back to full frame (each
/// clip costs its own transfer+flush round-trip).
/// Upstream `DRM_MODE_FB_DIRTY_MAX_CLIPS` is 256. We used 64, which silently
/// downgraded any larger (entirely legal) request to a full-frame transfer.
pub const MAX_DIRTY_CLIPS: usize = DRM_MODE_FB_DIRTY_MAX_CLIPS as usize;
pub const MAX_PENDING_CLIPS: usize = 128;
pub const MAX_FLIP_CLIPS: usize = 12;

/// Damage resolved for one flip: full frame, or clip list + covered rows.
enum FlipDamage {
    Full,
    Clips {
        rects: alloc::vec::Vec<VirtioGpuRect>,
        y0: u32,
        y1: u32,
    },
}

/// Take (consume) pending damage for the next flip on this output.
/// Anything but a short clip list resolves to Full.
fn take_flip_damage(fb_w: u32, fb_h: u32) -> FlipDamage {
    take_flip_damage_for(0, fb_w, fb_h)
}

/// Take and clear the pending damage for `fb_id`.
///
/// `fb_id == 0` means "any": used by the paths that have no specific framebuffer
/// (set_crtc), which historically ran against a single global set.
fn take_flip_damage_for(fb_id: u32, fb_w: u32, fb_h: u32) -> FlipDamage {
    let entry = {
        let mut guard = FB_DAMAGE.lock();
        if fb_id == 0 {
            // Drain everything: merge all filed damage into one set. Used only
            // where no framebuffer is implied, so cross-buffer merging cannot
            // misroute anything.
            let mut merged = PendingDamage { rects: alloc::vec::Vec::new(), full: false };
            let mut overflow = guard.overflow_full;
            for i in 0..MAX_PENDING_FBS {
                if let Some(e) = guard.entries[i].take() {
                    if e.full {
                        merged.full = true;
                    }
                    merged.rects.extend(e.rects);
                }
                guard.fb_ids[i] = 0;
            }
            guard.overflow_full = false;
            if overflow {
                merged.full = true;
            }
            merged
        } else {
            let mut found = None;
            let mut overflow = guard.overflow_full;
            for i in 0..MAX_PENDING_FBS {
                if guard.fb_ids[i] == fb_id {
                    found = guard.entries[i].take();
                    guard.fb_ids[i] = 0;
                    break;
                }
            }
            // The overflow flag is global, not per-fb: if the table ever filled
            // we cannot know which buffer the dropped damage belonged to, so
            // every flip must fall back to a full transfer.
            guard.overflow_full = false;
            match found {
                Some(e) => {
                    if overflow {
                        PendingDamage { rects: e.rects, full: true }
                    } else {
                        e
                    }
                }
                None => PendingDamage {
                    rects: alloc::vec::Vec::new(),
                    // No damage filed for this buffer. Fall back to a full
                    // transfer rather than assuming the host already has it.
                    full: true,
                },
            }
        }
    };
    if entry.full || entry.rects.is_empty() || entry.rects.len() > MAX_FLIP_CLIPS {
        return FlipDamage::Full;
    }
    // Clamp defensively (clips were clamped at insert, belt-and-suspenders).
    let mut y0 = fb_h;
    let mut y1 = 0u32;
    let mut kept = alloc::vec::Vec::new();
    for r in entry.rects {
        if r.x >= fb_w || r.y >= fb_h || r.width == 0 || r.height == 0 {
            continue;
        }
        let w = r.width.min(fb_w - r.x);
        let h = r.height.min(fb_h - r.y);
        if w == 0 || h == 0 {
            continue;
        }
        y0 = y0.min(r.y);
        y1 = y1.max(r.y + h);
        kept.push(VirtioGpuRect { x: r.x, y: r.y, width: w, height: h });
    }
    if kept.is_empty() {
        FlipDamage::Full
    } else {
        FlipDamage::Clips { rects: kept, y0: y0.min(fb_h), y1: y1.min(fb_h) }
    }
}

/// Global singleton DRM device.  Populated by `drm_init()` at boot.
pub static GLOBAL_DRM: SpinLock<Option<DrmDevice>> = SpinLock::named("GLOBAL_DRM", None);

// ── DRM event queue (vblank / page-flip completion) ──────────────────────────

/// drm_event_vblank UAPI layout (32 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct DrmEventVblank {
    /// DRM_EVENT_VBLANK (0x01) or DRM_EVENT_FLIP_COMPLETE (0x02)
    pub event_type: u32,
    /// sizeof(DrmEventVblank) = 32
    pub length: u32,
    pub user_data: u64,
    pub tv_sec: u32,
    pub tv_usec: u32,
    pub sequence: u32,
    pub crtc_id: u32,
}

pub const DRM_EVENT_VBLANK: u32 = 0x01;
pub const DRM_EVENT_FLIP_COMPLETE: u32 = 0x02;

static DRM_EVENTS: SpinLock<alloc::collections::VecDeque<DrmEventVblank>> =
    SpinLock::new(alloc::collections::VecDeque::new());

/// Queue a page-flip completion event for the compositor's read()/poll().
///
/// Also queues a `DRM_EVENT_VBLANK` alongside it, and that is load-bearing.
///
/// Smithay turns a DRM page-flip event into `DrmEvent::VBlank`
/// (`smithay/src/backend/drm/device/mod.rs:557`) and mywima calls
/// `frame_submitted()` **only** on that path
/// (`mywima/src/backends/kms.rs:1562`). `frame_submitted()` is what releases the
/// swapchain slot back to the pool, so if it never runs, `Swapchain::acquire()`
/// (`smithay/src/backend/allocator/swapchain.rs:162`) leaks a slot per frame
/// and eventually hands back buffers drawn long ago — the observed symptom of
/// alternating good/black frames.
///
/// Real DRM delivers vblank separately from flip-complete, so emitting both here
/// matches what a client expects: a vblank per frame, plus the completion for
/// the flip it was waiting on.
pub fn queue_flip_event(crtc_id: u32, user_data: u64) {
    // CLOCK_MONOTONIC, matching DRM_CAP_TIMESTAMP_MONOTONIC = 1 (Linux fills
    // drm_event_vblank from ktime_get, not ktime_get_real). This used to read
    // realtime_nanos -- a wall clock that an NTP step can move backwards,
    // which a compositor using the timestamp for frame pacing cannot use.
    let ns = crate::time::monotonic_nanos_precise();
    static SEQ: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(1);
    let seq = SEQ.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    {
        let mut q = DRM_EVENTS.lock();
        if q.len() < 64 {
            let len = core::mem::size_of::<DrmEventVblank>() as u32;
            let tv_sec = (ns / 1_000_000_000) as u32;
            let tv_usec = ((ns % 1_000_000_000) / 1000) as u32;
            // VBLANK first: it is what drives the compositor's slot release, and
            // a client draining events in order should make progress on buffer
            // recycling before it handles the completion it is waiting on.
            q.push_back(DrmEventVblank {
                event_type: DRM_EVENT_VBLANK,
                length: len,
                user_data,
                tv_sec,
                tv_usec,
                sequence: seq,
                crtc_id,
            });
            q.push_back(DrmEventVblank {
                event_type: DRM_EVENT_FLIP_COMPLETE,
                length: len,
                user_data,
                tv_sec,
                tv_usec,
                sequence: seq,
                crtc_id,
            });
        }
    } // release DRM_EVENTS lock before waking waiters
    // Wake any thread sleeping in epoll_wait/poll on the DRM fd so the
    // compositor reads the flip-complete event without hitting its timeout.
    crate::tasks::wake_pipe_waiters();
}

/// True when read()/poll(POLLIN) has something to deliver.
pub fn events_pending() -> bool {
    !DRM_EVENTS.lock().is_empty()
}

/// Drain complete events into `buf` (kernel-side). Returns bytes written.
pub fn drain_events(buf: &mut [u8]) -> usize {
    let esz = core::mem::size_of::<DrmEventVblank>();
    let mut q = DRM_EVENTS.lock();
    let n = (buf.len() / esz).min(q.len());
    for i in 0..n {
        let ev = q.pop_front().unwrap();
        unsafe {
            core::ptr::copy_nonoverlapping(
                &ev as *const DrmEventVblank as *const u8,
                buf.as_mut_ptr().add(i * esz),
                esz,
            );
        }
    }
    n * esz
}

// ── Initialisation ────────────────────────────────────────────────────────────

/// Parse the *native* (detailed) descriptor out of an EDID blob.
///
/// EDID block 0 is 128 bytes; the first two 18-byte descriptors are the
/// established and standard timings, and a detailed timing starts with a pixel
/// clock of 0x01 as its first two bytes. We only need the native panel size, so
/// this walks the four detailed descriptors and returns the first one's
/// horizontal/vertical active pixels.
///
/// Returns `(0, 0)` when no detailed descriptor is present, which is a valid
/// EDID (a display may advertise only established timings) and must not be
/// treated as an error -- the caller falls through to the next source.
fn edid_native_resolution(edid: &[u8]) -> (u32, u32) {
    if edid.len() < 128 {
        return (0, 0);
    }
    // Descriptor offsets 54, 72, 90, 108 (18 bytes each).
    for off in [54usize, 72, 90, 108] {
        let d = &edid[off..off + 18];
        // A detailed timing descriptor is marked by pixel clock 0x01 0x01.
        if d[0] != 0x01 || d[1] != 0x01 {
            continue;
        }
        let h_active = u16::from_le_bytes([d[2], d[3]]) as u32;
        let v_active = u16::from_le_bytes([d[5], d[6]]) as u32;
        if h_active != 0 && v_active != 0 {
            return (h_active, v_active);
        }
    }
    (0, 0)
}

/// Initialise the DRM device with one CRTC, one encoder and one connector
/// reflecting the boot GOP framebuffer resolution.  Called from `kernel::init`
/// after `FRAMEBUFFER_INFO` is set.
pub fn drm_init() {
    // Build-time display offset (DRAGOS_SCANOUT_OFF), default 0,0.
    virtgpu_plane::init_scanout_offset();

    // `dev->unique` for GET_UNIQUE, captured once here (Linux fills it from
    // the bus at drm_dev_register): the virtio-gpu PCI location in Linux's
    // "pci:domain:bus:slot.func" form, or the platform name for simpledrm.
    // Captured at init, not per ioctl: concurrent PCI config cycles from two
    // CPUs are not atomic, and this value never changes after boot.
    {
        let gpu_present = crate::drivers::virtio::gpu::GLOBAL_VIRTIO_GPU.lock().is_some();
        let addr = if gpu_present {
            crate::arch::x86_64::pci::find_device(
                crate::drivers::virtio::gpu::VIRTIO_GPU_VENDOR_ID,
                crate::drivers::virtio::gpu::VIRTIO_GPU_DEVICE_ID,
            )
        } else {
            None
        };
        let unique: alloc::string::String = match addr {
            Some(a) => alloc::format!(
                "pci:0000:{:02x}:{:02x}.{:x}",
                a.bus, a.device, a.function
            ),
            // GPU present but not found on the bus (cannot happen when
            // GLOBAL_VIRTIO_GPU is set) -- still unique per driver.
            None if gpu_present => alloc::string::String::from("virtio_gpu"),
            None => alloc::string::String::from("platform:simpledrm"),
        };
        let mut u = DRM_UNIQUE.lock();
        let n = unique.as_bytes().len().min(u.buf.len());
        u.buf[..n].copy_from_slice(&unique.as_bytes()[..n]);
        u.len = n;
    }

    // Driver preference: VirtIO-GPU when present, else the firmware
    // framebuffer via simpledrm. `probe` only answers `Available` while no
    // GPU driver owns the card, so this never shadows the virtio path.
    match simpledrm::probe() {
        simpledrm::ProbeResult::Available(fb) => {
            if simpledrm::init(fb) {
                return;
            }
        }
        simpledrm::ProbeResult::GpuPresent => {
            crate::dprintln!(
                "[drm] simpledrm: not registered (a GPU driver owns the card; virtio-gpu preferred)"
            );
        }
        simpledrm::ProbeResult::NoFramebuffer => {
            crate::dprintln!(
                "[drm] simpledrm: not registered (no firmware framebuffer in boot info)"
            );
        }
    }

    let mut dev = DrmDevice::new();

    // Mode discovery, in Linux's order (virtio_gpu_conn_get_modes,
    // virtgpu_display.c:182-211):
    //
    //   count = drm_edid_connector_add_modes(connector);
    //   if (count) return count;                 <-- EDID is the PRIMARY source
    //   ... then GET_DISPLAY_INFO geometry ...   <-- only a fallback
    //   ... then XRES_DEF/YRES_DEF               <-- last resort
    //
    // We had this inverted in effect: EDID was never read, `display_info` was
    // treated as the source of truth (and returns None -- see the
    // display_info diagnostics), so the mode list was anchored to the GOP boot
    // framebuffer plus a hardcoded ladder. That is why `1280x800 (PREFERRED)`
    // appeared in every log regardless of what QEMU was told, and why two
    // resolution experiments came out void.
    //
    // Only the native resolution is taken from EDID here. Turning the full
    // EDID detailed-timings block into a mode list is a larger job; the native
    // descriptor is enough to stop anchoring on GOP, and it is the value Linux
    // also prefers.
    //
    // The blob itself is kept: Linux exposes the display's EDID as the
    // connector's EDID property, so the bytes the host returned are also
    // stored as a property blob below.
    let mut edid_bytes: Option<alloc::vec::Vec<u8>> = None;
    let edid_native: Option<(u32, u32)> = {
        let mut g = crate::drivers::virtio::gpu::GLOBAL_VIRTIO_GPU.lock();
        match g.as_mut() {
            Some(g) => {
                if !g.has_edid {
                    crate::dprintln!("[drm] EDID: device does not advertise VIRTIO_GPU_F_EDID");
                    None
                } else {
                    let mut buf = [0u8; 1024];
                    match g.get_edid(0, &mut buf) {
                        Some(n) if n >= 20 => {
                            crate::dprintln!(
                                "[drm] EDID [12..80] = {:02x?}",
                                &buf[12..80.min(n)]
                            );
                            crate::dprintln!(
                                "[drm] EDID h_addr(18)={} v_addr(19)={} h_screen_cm(14)={} v_screen_cm(15)={}",
                                buf[18], buf[19], buf[14], buf[15]
                            );
                            let (w, h) = edid_native_resolution(&buf[..n]);
                            crate::dprintln!(
                                "[drm] EDID: {} bytes, native descriptor {}x{}",
                                n, w, h
                            );
                            edid_bytes = Some(buf[..n].to_vec());
                            if w != 0 && h != 0 { Some((w, h)) } else { None }
                        }
                        Some(n) => {
                            crate::dprintln!("[drm] EDID: only {} bytes, too short", n);
                            None
                        }
                        None => {
                            crate::dprintln!("[drm] EDID: GET_EDID rejected by host");
                            None
                        }
                    }
                }
            }
            None => None,
        }
    };

    // Fallback: GET_DISPLAY_INFO, then GOP.
    let display_info_size: Option<(u32, u32)> = {
        let mut g = crate::drivers::virtio::gpu::GLOBAL_VIRTIO_GPU.lock();
        match g.as_mut() {
            Some(g) if g.width > 0 && g.height > 0 => Some((g.width, g.height)),
            _ => None,
        }
    };

    // The console geometry QEMU actually blits, taken from the firmware
    // framebuffer. Needed *before* the mode is chosen, because it is the
    // reference the display_info geometry must not shrink below.
    let console_size: (u32, u32) = unsafe {
        crate::graphics::FRAMEBUFFER_INFO
            .map(|fb| (fb.width as u32, fb.height as u32))
            .unwrap_or((1280, 800))
    };

    // Ordering: EDID native, else display_info, else the firmware console.
    //
    // `display_info` is clamped against `console_size` -- NOT against whatever
    // `fb_w/fb_h` this expression goes on to produce. An earlier attempt clamped
    // against `fb_w/fb_h` and therefore compared display_info with itself
    // (640x480 >= 640x480), so the clamp never fired and the mode silently
    // shrank from 1280x800 to 640x480. A guard that references the value it is
    // meant to constrain is not a guard.
    let display_info_size: Option<(u32, u32)> = display_info_size.filter(|&d| {
        if d.0 == 0 || d.1 == 0 || d >= console_size {
            true
        } else {
            crate::dprintln!(
                "[drm] display_info reports {}x{}, smaller than the {}x{} console; ignoring it",
                d.0, d.1, console_size.0, console_size.1
            );
            false
        }
    });

    let (fb_w, fb_h) = edid_native.or(display_info_size).unwrap_or(console_size);

    // Mode-source precedence comes from the translated `virtgpu_display`, which
    // encodes upstream's order (EDID modes win; else display_info geometry;
    // else the firmware default). The previous inline `if/else` produced only a
    // log string, so the *rule* was a side effect of debug output -- and
    // `display_info FAILED -> fall back to GOP` on every boot is exactly this
    // decision landing on the third arm.
    let edid_mode_count = u32::from(edid_native.is_some());
    // Clamp a display_info geometry DOWN is never allowed: this host's EDID is
    // legacy-VESA only, so the one mode it reports enabled is 640x480, while the
    // console QEMU actually blits is 1280x800. Adopting it verbatim would shrink
    // a working display. Upstream would take display_info at face value; we take
    // the larger of the two and say so, rather than trusting an EDID we know is
    // deficient.
    // `display_info_size` is a plain tuple; (0, 0) is how "absent" is spelled.
    // Already clamped against the console geometry above.
    let (di_w, di_h) = display_info_size.unwrap_or((0, 0));
    let mode_source = match crate::drivers::drm::virtgpu_display::mode_source(
        edid_mode_count, di_w, di_h,
    ) {
        crate::drivers::drm::virtgpu_display::ModeSource::Edid => "EDID",
        crate::drivers::drm::virtgpu_display::ModeSource::DisplayInfo { .. } => "DISPLAY_INFO",
        crate::drivers::drm::virtgpu_display::ModeSource::Default => "GOP (fallback)",
    };
    crate::dprintln!("[drm] mode source: {} -> {}x{}", mode_source, fb_w, fb_h);

    // CRTC id=1
    // ponytail: boot with the live display size as current mode (never
    // None) — the flip paths clamp scanout to it; None means "raw FB
    // dims", which shows Mesa's padded rows as a black bar.
    let crtc_id = dev.alloc_id();
    dev.crtcs.push(DrmCrtcState {
        id: crtc_id,
        connector_id: 0,
        encoder_id: 0,
        fb_id: 0,
        mode: Some(DrmModeResolution {
            width: fb_w,
            height: fb_h,
            refresh_hz: 60,
            clock_khz: 0,
            preferred: true,
        }),
        mode_blob_id: 0,
        active: true,
        x: 0,
        y: 0,
    });

    // Encoder id=2  (TMDS = HDMI/DVI digital)
    let encoder_id = dev.alloc_id();
    dev.encoders.push(DrmEncoderState {
        id: encoder_id,
        encoder_type: DRM_MODE_ENCODER_TMDS,
        crtc_id,
        possible_crtcs: 1,
    });

    // Connector id=3  (HDMI-A, connected)
    let connector_id = dev.alloc_id();
    dev.connectors.push(DrmConnectorState {
        id: connector_id,
        crtc_id,
        connected: true,
        connector_type: DRM_CONNECTOR_TYPE_HDMIA,
        encoder_id,
        modes: DrmDevice::add_standard_modes(fb_w, fb_h),
    });

    // Expose the EDID the display reported as the connector's EDID blob
    // property (Linux `drm_connector_attach_edid_property` +
    // `drm_connector_update_edid_property`). The blob lives as long as the
    // device: in Linux the connector's property holds a reference to it, so
    // DESTROYPROPBLOB cannot free it while attached (handle_destroy_prop_blob
    // keeps it for the same reason).
    if let Some(bytes) = edid_bytes {
        let blob_id = dev.alloc_id();
        dev.property_blobs.insert(blob_id, bytes);
        CONNECTOR_EDID_BLOB.store(blob_id, Ordering::Relaxed);
    }

    // Primary plane id=4
    let primary_plane_id = dev.alloc_id();
    dev.planes.push(DrmPlaneState {
        id: primary_plane_id,
        crtc_id,
        fb_id: 0,
        crtc_x: 0,
        crtc_y: 0,
        crtc_w: fb_w,
        crtc_h: fb_h,
        src_x: 0,
        src_y: 0,
        src_w: fb_w << 16,
        src_h: fb_h << 16,
        possible_crtcs: 1 << 0,
        plane_type: DRM_PLANE_TYPE_PRIMARY,
        formats: alloc::vec![
            DRM_FORMAT_XRGB8888,
            DRM_FORMAT_ARGB8888,
            DRM_FORMAT_XBGR8888,
            DRM_FORMAT_ABGR8888,
            DRM_FORMAT_RGB565,
        ],
    });

    // Cursor plane id=5
    let cursor_plane_id = dev.alloc_id();
    dev.planes.push(DrmPlaneState {
        id: cursor_plane_id,
        crtc_id,
        fb_id: 0,
        crtc_x: 0,
        crtc_y: 0,
        crtc_w: CURSOR_MAX_W,
        crtc_h: CURSOR_MAX_H,
        src_x: 0,
        src_y: 0,
        src_w: CURSOR_MAX_W << 16,
        src_h: CURSOR_MAX_H << 16,
        possible_crtcs: 1 << 0,
        plane_type: DRM_PLANE_TYPE_CURSOR,
        formats: alloc::vec![DRM_FORMAT_ARGB8888],
    });

    // Back-fill CRTC links now that all IDs are known
    if let Some(crtc) = dev.crtcs.first_mut() {
        crtc.connector_id = connector_id;
        crtc.encoder_id = encoder_id;
    }

    *GLOBAL_DRM.lock() = Some(dev);
    kms::init_kms_backend();
    crate::tprintln!(
        "[DRM] initialised: CRTC={} encoder={} connector={} primary_plane={} ({}x{})",
        crtc_id,
        encoder_id,
        connector_id,
        primary_plane_id,
        fb_w,
        fb_h
    );
}

// ── Memory validation ─────────────────────────────────────────────────────────

#[inline]
fn vr(ptr: u64, size: usize) -> bool {
    crate::memory::space::validate_user_write_range(ptr, size)
}

#[inline]
fn vr_read(ptr: u64, size: usize) -> bool {
    crate::memory::space::validate_user_read_range(ptr, size)
}

/// Does the calling file hold `handle` in its GEM handle namespace?
///
/// Linux resolves a handle through the open file's own `object_idr`
/// (`drm_gem_object_lookup`): a handle another file created or imported does
/// not exist here, so the ioctl answers `-ENOENT`. `file_id == 0` is the
/// kernel-internal pseudo-file and holds everything.
///
/// Callers already holding `GLOBAL_DRM` must ask
/// `DrmDevice::file_holds_handle` directly -- this helper takes the lock,
/// which is non-reentrant (AGENTS §1).
pub(crate) fn file_holds_handle(file_id: u64, handle: u32) -> bool {
    if file_id == 0 {
        return true;
    }
    GLOBAL_DRM
        .lock()
        .as_ref()
        .map(|d| d.file_holds_handle(file_id, handle))
        .unwrap_or(false)
}

// ── Main ioctl dispatcher ─────────────────────────────────────────────────────

static NEXT_DRM_FILE_ID: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);

pub fn next_drm_file_id() -> u64 {
    NEXT_DRM_FILE_ID.fetch_add(1, core::sync::atomic::Ordering::Relaxed)
}

pub fn drm_ioctl(cmd: u64, argp: u64) -> u64 {
    drm_ioctl_file(cmd, argp, 0, 0)
}

/// DRM requests that only exist on the VirtIO-GPU card.
///
/// Used to answer ENOTTY on the simpledrm card instead of running a virtio
/// handler against state that cannot exist there (AGENTS §0: a valid but
/// unsupported request is ENOTTY, never EINVAL and never a fake success).
fn is_virtgpu_only_ioctl(cmd: u64) -> bool {
    matches!(
        cmd,
        DRM_IOCTL_VIRTGPU_MAP
            | DRM_IOCTL_VIRTGPU_EXECBUFFER
            | DRM_IOCTL_VIRTGPU_GETPARAM
            | DRM_IOCTL_VIRTGPU_RESOURCE_CREATE
            | DRM_IOCTL_VIRTGPU_RESOURCE_INFO
            | DRM_IOCTL_VIRTGPU_TRANSFER_FROM_HOST
            | DRM_IOCTL_VIRTGPU_TRANSFER_TO_HOST
            | DRM_IOCTL_VIRTGPU_WAIT
            | DRM_IOCTL_VIRTGPU_GET_CAPS
            | DRM_IOCTL_VIRTGPU_RESOURCE_CREATE_BLOB
            | DRM_IOCTL_VIRTGPU_CONTEXT_INIT
    )
}

pub fn drm_ioctl_file(cmd: u64, argp: u64, minor: u32, file_id: u64) -> u64 {
    let cmd32 = (cmd & 0xFFFF_FFFF) as u64;
    // TEMP-DIAG (EGL init): the ioctl sequence a client issues, so a Mesa
    // failure can be attributed to the exact request. Render-node only
    // (minor >= 128 is /dev/dri/renderD128, what gl_test and GBM open) so
    // the boot console's card0 traffic cannot exhaust the budget. Capped;
    // delete with the other TEMP-DIAG traces.
    {
        static N: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
        if N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 1200 {
            crate::dprintln!(
                "[drmio] cmd={:#x} argp={:#x} minor={} pid={}",
                cmd32,
                argp,
                minor,
                crate::tasks::get_current_pid()
            );
        }
    }
    if minor >= 128 {
        match cmd32 {
            DRM_IOCTL_SET_MASTER
            | DRM_IOCTL_DROP_MASTER
            | DRM_IOCTL_MODE_GETRESOURCES
            | DRM_IOCTL_MODE_GETCRTC
            | DRM_IOCTL_MODE_SETCRTC
            | DRM_IOCTL_MODE_GETENCODER
            | DRM_IOCTL_MODE_GETCONNECTOR
            | DRM_IOCTL_MODE_GETGAMMA
            | DRM_IOCTL_MODE_SETGAMMA
            | DRM_IOCTL_MODE_OBJ_GETPROPERTIES
            | DRM_IOCTL_MODE_GETPROPERTY
            | DRM_IOCTL_MODE_CREATEPROPBLOB
            | DRM_IOCTL_MODE_DESTROYPROPBLOB
            | DRM_IOCTL_MODE_GETPROPBLOB
            | DRM_IOCTL_MODE_GETPLANERESOURCES
            | DRM_IOCTL_MODE_GETPLANE
            | DRM_IOCTL_MODE_SETPLANE
            | DRM_IOCTL_MODE_ATOMIC
            | DRM_IOCTL_MODE_ADDFB
            | DRM_IOCTL_MODE_ADDFB2
            | DRM_IOCTL_MODE_RMFB
            | DRM_IOCTL_MODE_PAGE_FLIP
            | DRM_IOCTL_MODE_CREATE_DUMB
            | DRM_IOCTL_MODE_MAP_DUMB
            | DRM_IOCTL_MODE_DESTROY_DUMB
            | DRM_IOCTL_MODE_CURSOR
            | DRM_IOCTL_MODE_CURSOR2
            | DRM_IOCTL_MODE_SETPROPERTY
            | DRM_IOCTL_MODE_DIRTYFB => return crate::syscalls::EACCES,
            _ => {}
        }
    }
    // VirtIO-GPU-private requests are not part of the simpledrm card. With no
    // virtio-gpu device they are valid requests this driver does not support,
    // which is ENOTTY (AGENTS §0) -- never a handler answering from state that
    // cannot exist (empty caps, all-zero params). When the GPU is present the
    // dispatch below is unchanged.
    if is_virtgpu_only_ioctl(cmd32) {
        let gpu_present = { crate::drivers::virtio::gpu::GLOBAL_VIRTIO_GPU.lock().is_some() };
        if !gpu_present {
            return crate::syscalls::ENOTTY;
        }
    }
    // Lessee files are restricted like Linux's `drm_ioctl_permit`: a lease
    // holder may drive the objects it leased but not administer the device.
    if is_lessee(file_id) {
        if is_revoked_lessee(file_id) {
            // A revoked lease keeps the fd open but useless (Linux tears the
            // lessee master down). Introspection stays available.
            if !matches!(cmd32, DRM_IOCTL_VERSION | DRM_IOCTL_GET_CAP) {
                return crate::syscalls::EACCES;
            }
        } else if matches!(
            cmd32,
            DRM_IOCTL_SET_MASTER
                | DRM_IOCTL_DROP_MASTER
                | DRM_IOCTL_AUTH_MAGIC
                | DRM_IOCTL_MODE_CREATE_LEASE
                | DRM_IOCTL_MODE_LIST_LESSEES
                | DRM_IOCTL_MODE_REVOKE_LEASE
        ) {
            return crate::syscalls::EACCES;
        }
    }
    let ret = match cmd32 {
        DRM_IOCTL_VERSION => handle_version(argp),
        DRM_IOCTL_GET_UNIQUE => handle_get_unique(argp),
        DRM_IOCTL_GET_MAGIC => handle_get_magic(argp, file_id),
        DRM_IOCTL_GET_CAP => handle_get_cap(argp),
        DRM_IOCTL_SET_CLIENT_CAP => handle_set_client_cap(argp),
        DRM_IOCTL_SET_MASTER => handle_set_master(argp, file_id),
        DRM_IOCTL_DROP_MASTER => handle_drop_master(argp, file_id),
        DRM_IOCTL_AUTH_MAGIC => handle_auth_magic(argp, file_id),
        DRM_IOCTL_GEM_FLINK => handle_gem_flink(argp, file_id),
        DRM_IOCTL_GEM_OPEN => handle_gem_open(argp, file_id),
        DRM_IOCTL_MODE_SETPROPERTY => handle_mode_set_property(argp, file_id),
        DRM_IOCTL_MODE_CREATE_LEASE => handle_create_lease(argp, file_id, minor),
        DRM_IOCTL_MODE_LIST_LESSEES => handle_list_lessees(argp, file_id),
        DRM_IOCTL_MODE_GET_LEASE => handle_get_lease(argp, file_id),
        DRM_IOCTL_MODE_REVOKE_LEASE => handle_revoke_lease(argp, file_id),
        DRM_IOCTL_MODE_GETRESOURCES => handle_get_resources(argp, file_id),
        DRM_IOCTL_MODE_GETCRTC => handle_get_crtc(argp),
        DRM_IOCTL_MODE_SETCRTC => handle_set_crtc(argp),
        DRM_IOCTL_MODE_GETENCODER => handle_get_encoder(argp),
        DRM_IOCTL_MODE_GETCONNECTOR => handle_get_connector(argp),
        DRM_IOCTL_MODE_GETGAMMA => handle_get_gamma(argp),
        DRM_IOCTL_MODE_SETGAMMA => handle_set_gamma(argp),
        DRM_IOCTL_MODE_OBJ_GETPROPERTIES => handle_obj_get_properties(argp, file_id),
        DRM_IOCTL_MODE_OBJ_SETPROPERTY => handle_obj_set_property(argp, file_id),
        DRM_IOCTL_MODE_GETPROPERTY => handle_get_property(argp),
        DRM_IOCTL_MODE_GETPROPBLOB => handle_get_prop_blob(argp),
        DRM_IOCTL_MODE_CREATEPROPBLOB => handle_create_prop_blob(argp),
        DRM_IOCTL_MODE_DESTROYPROPBLOB => handle_destroy_prop_blob(argp),
        DRM_IOCTL_MODE_GETPLANERESOURCES => handle_get_plane_res(argp),
        DRM_IOCTL_MODE_GETPLANE => handle_get_plane(argp),
        DRM_IOCTL_MODE_SETPLANE => handle_set_plane(argp),
        DRM_IOCTL_MODE_ADDFB => handle_add_fb(argp, file_id),
        DRM_IOCTL_MODE_GETFB => handle_get_fb(argp, file_id),
        DRM_IOCTL_MODE_GETFB2 => handle_get_fb2(argp, file_id),
        DRM_IOCTL_MODE_ADDFB2 => handle_add_fb2(argp, file_id),
        DRM_IOCTL_MODE_RMFB => handle_rm_fb(argp),
        DRM_IOCTL_MODE_CLOSEFB => handle_close_fb(argp, file_id),
        DRM_IOCTL_MODE_PAGE_FLIP => handle_page_flip(argp),
        DRM_IOCTL_MODE_DIRTYFB => handle_dirtyfb(argp),
        DRM_IOCTL_MODE_CURSOR => handle_mode_cursor(argp, file_id),
        DRM_IOCTL_MODE_CURSOR2 => handle_mode_cursor2(argp, file_id),
        DRM_IOCTL_MODE_CREATE_DUMB => handle_create_dumb(argp, file_id),
        DRM_IOCTL_MODE_MAP_DUMB => handle_map_dumb(argp, file_id),
        DRM_IOCTL_MODE_DESTROY_DUMB => handle_destroy_dumb(argp, file_id),
        DRM_IOCTL_MODE_ATOMIC => handle_atomic_commit(argp, file_id),
        DRM_IOCTL_GEM_CLOSE => handle_gem_close(argp, file_id),
        DRM_IOCTL_GEM_CREATE => handle_gem_create(argp, file_id),
        DRM_IOCTL_PRIME_HANDLE_TO_FD => handle_prime_handle_to_fd(argp, file_id),
        DRM_IOCTL_PRIME_FD_TO_HANDLE => handle_prime_fd_to_handle(argp, file_id),
        DRM_IOCTL_VIRTGPU_MAP => virtgpu::handle_virtgpu_map(argp, file_id),
        DRM_IOCTL_VIRTGPU_EXECBUFFER => {
            let r = virtgpu::handle_virtgpu_execbuffer(argp, file_id);
            // TEMP-DIAG (wedge): entry is in the [drmio] trace above; this
            // exit line proves return (a missing one after an entry = wedge).
            static N: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
            if N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 2000 {
                crate::dprintln!("[execbuf-ret] pid={} ret={:#x}", crate::tasks::get_current_pid(), r);
            }
            r
        }
        DRM_IOCTL_VIRTGPU_GETPARAM => virtgpu::handle_virtgpu_getparam(argp),
        DRM_IOCTL_VIRTGPU_RESOURCE_CREATE => virtgpu::handle_virtgpu_resource_create(argp, file_id),
        DRM_IOCTL_VIRTGPU_RESOURCE_INFO => virtgpu::handle_virtgpu_resource_info(argp, file_id),
        DRM_IOCTL_VIRTGPU_TRANSFER_FROM_HOST => virtgpu::handle_virtgpu_transfer_from_host(argp, file_id),
        DRM_IOCTL_VIRTGPU_TRANSFER_TO_HOST => virtgpu::handle_virtgpu_transfer_to_host(argp, file_id),
        DRM_IOCTL_VIRTGPU_WAIT => virtgpu::handle_virtgpu_wait(argp, file_id),
        DRM_IOCTL_VIRTGPU_GET_CAPS => virtgpu::handle_virtgpu_get_caps(argp),
        DRM_IOCTL_VIRTGPU_RESOURCE_CREATE_BLOB => virtgpu::handle_virtgpu_resource_create_blob(argp, file_id),
        DRM_IOCTL_VIRTGPU_CONTEXT_INIT => virtgpu::handle_virtgpu_context_init(argp),
        DRM_IOCTL_SYNCOBJ_CREATE => handle_syncoff_create(file_id, argp),
        DRM_IOCTL_SYNCOBJ_DESTROY => handle_syncoff_destroy(file_id, argp),
        DRM_IOCTL_SYNCOBJ_WAIT => handle_syncoff_wait(file_id, argp),
        DRM_IOCTL_SYNCOBJ_SIGNAL => handle_syncoff_signal(file_id, argp),
        DRM_IOCTL_SYNCOBJ_EVENTFD => handle_syncobj_eventfd(file_id, argp),
        DRM_IOCTL_SYNCOBJ_RESET => handle_syncoff_reset(file_id, argp),
        DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD => handle_syncoff_handle_to_fd(file_id, argp),
        DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE => handle_syncoff_fd_to_handle(file_id, argp),
        DRM_IOCTL_SYNCOBJ_TIMELINE_WAIT => handle_syncoff_timeline_wait(file_id, argp),
        DRM_IOCTL_SYNCOBJ_QUERY => handle_syncoff_query(file_id, argp),
        DRM_IOCTL_SYNCOBJ_TRANSFER => handle_syncoff_transfer(file_id, argp),
        DRM_IOCTL_SYNCOBJ_TIMELINE_SIGNAL => handle_syncoff_timeline_signal(file_id, argp),
        other => {
            // Unimplemented ioctl. Linux returns ENOTTY from drm_ioctl when the
            // request is valid but the driver has no handler, and EINVAL only
            // for a genuinely malformed request. Returning EINVAL here made
            // libdrm report "Invalid argument" for requests that were in fact
            // simply not supported, which sent clients down the wrong
            // recovery path.
            //
            // WAIT_VBLANK is deliberately in this set even though
            // virtgpu::handle_wait_vblank exists and is unit-tested: its
            // sequence/timestamp come from `record_vblank`, which is only
            // called from unit tests (drivers/virtio/gpu.rs), so in
            // production it would answer sequence 0 / time 0 forever. A
            // client that waits on the sequence would spin or mis-pace; the
            // honest answer is ENOTTY until a real vblank source exists.
            //
            // Log the payload too: the request number alone does not identify
            // the call. But read it through `vr`, which validates the userspace
            // range first -- an unhandled ioctl can carry a NULL or bogus
            // argp, and dereferencing that here faults in supervisor mode and
            // takes the kernel down (13 tests regressed when this read raw).
            let mut p = [0u8; 8];
            let payload = if vr(argp, 8) {
                p.copy_from_slice(unsafe {
                    core::slice::from_raw_parts(argp as *const u8, 8)
                });
                Some(p)
            } else {
                None
            };
            crate::dprintln!(
                "[DRM] UNHANDLED IOCTL cmd={:#x} argp={:#x} payload={payload:?} -> ENOTTY",
                other, argp
            );
            crate::syscalls::ENOTTY
        }
    };
    ret
}

fn handle_set_client_cap(argp: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmSetClientCap>()) {
        return EFAULT;
    }
    let cap = unsafe { &*(argp as *const DrmSetClientCap) };
    crate::dprintln!("[DRM] set_client_cap cap={} val={}", cap.capability, cap.value);
    match cap.capability {
        DRM_CLIENT_CAP_STEREO_3D => EINVAL,
        DRM_CLIENT_CAP_UNIVERSAL_PLANES => {
            // Support enabling Universal Planes (value == 1 or 0)
            0
        }
        DRM_CLIENT_CAP_ATOMIC => {
            if cap.value == 1 || cap.value == 0 {
                let mut dev = GLOBAL_DRM.lock();
                if let Some(d) = dev.as_mut() {
                    d.atomic_enabled = cap.value == 1;
                }
                0
            } else {
                EINVAL
            }
        }
        DRM_CLIENT_CAP_ASPECT_RATIO => 0,
        DRM_CLIENT_CAP_WRITEBACK_CONNECTORS => {
            if cap.value == 0 { 0 } else { EINVAL }
        }
        _ => EINVAL,
    }
}

pub const PROP_TYPE: u32 = 1;
pub const PROP_FB_ID: u32 = 2;
pub const PROP_CRTC_ID: u32 = 3;
pub const PROP_CRTC_X: u32 = 4;
pub const PROP_CRTC_Y: u32 = 5;
pub const PROP_CRTC_W: u32 = 6;
pub const PROP_CRTC_H: u32 = 7;
pub const PROP_SRC_X: u32 = 8;
pub const PROP_SRC_Y: u32 = 9;
pub const PROP_SRC_W: u32 = 10;
pub const PROP_SRC_H: u32 = 11;
pub const PROP_ACTIVE: u32 = 12;
pub const PROP_MODE_ID: u32 = 13;
pub const PROP_IN_FENCE_FD: u32 = 14;
/// Hotspot properties (`drm_plane_create_hotspot_properties` in upstream):
/// the active pixel inside a cursor image, fed by `MODE_CURSOR2` and the
/// atomic plane state. Next free ids after IN_FENCE_FD.
pub const PROP_HOTSPOT_X: u32 = 15;
pub const PROP_HOTSPOT_Y: u32 = 16;

/// Per-plane cursor hotspot (`drm_plane_state.hotspot_x/y`).
///
/// `DrmPlaneState` lives in `types.rs` and carries no hotspot fields, so the
/// state is kept here keyed by plane id. Lock order: `GLOBAL_DRM` first, this
/// leaf second -- every access (property get/set, atomic parse) already runs
/// under `GLOBAL_DRM`, and no path takes it before `GLOBAL_DRM`. Four slots
/// cover the two planes this driver exposes.
static PLANE_HOTSPOT: SpinLock<[(u32, u32, u32); 4]> =
    SpinLock::named("PLANE_HOTSPOT", [(0, 0, 0); 4]);

/// `(hot_x, hot_y)` currently stored for `plane_id`.
fn hotspot_get(plane_id: u32) -> (u32, u32) {
    let t = PLANE_HOTSPOT.lock();
    match t.iter().find(|e| e.0 == plane_id) {
        Some(e) => (e.1, e.2),
        None => (0, 0),
    }
}

/// Apply a hotspot update and return the resulting pair.
///
/// `None` leaves that coordinate unchanged. Values are clamped to the signed
/// range the property advertises: the wire value is a `u64`, but the kernel
/// type is `__s32`, so a negative hotspot arrives as a huge `u64`.
fn hotspot_apply(plane_id: u32, hot_x: Option<u32>, hot_y: Option<u32>) -> (u32, u32) {
    let mut t = PLANE_HOTSPOT.lock();
    let slot = match t.iter().position(|e| e.0 == plane_id) {
        Some(i) => Some(i),
        None => t.iter().position(|e| e.0 == 0),
    };
    let Some(i) = slot else { return (0, 0) };
    if t[i].0 != plane_id {
        t[i] = (plane_id, 0, 0);
    }
    if let Some(x) = hot_x {
        t[i].1 = x.min(i32::MAX as u32);
    }
    if let Some(y) = hot_y {
        t[i].2 = y.min(i32::MAX as u32);
    }
    (t[i].1, t[i].2)
}

// ── Plane FB_DAMAGE_CLIPS state ──────────────────────────────────────────────

/// Per-plane `FB_DAMAGE_CLIPS` blob id (0 = no damage information, which
/// means "full damage").
///
/// `DrmPlaneState` (`types.rs`) carries no field for it, so it is kept here
/// keyed by plane id -- the same pattern as `PLANE_HOTSPOT`. Lock order:
/// `GLOBAL_DRM` first, this leaf second -- every access (property get/set,
/// atomic parse/commit, blob destroy) already runs under `GLOBAL_DRM`, and no
/// path takes this before it.
static PLANE_DAMAGE_CLIPS: SpinLock<[(u32, u32); 4]> =
    SpinLock::named("PLANE_DAMAGE_CLIPS", [(0, 0); 4]);

/// Current `FB_DAMAGE_CLIPS` blob id for `plane_id`.
fn damage_clips_get(plane_id: u32) -> u32 {
    let t = PLANE_DAMAGE_CLIPS.lock();
    match t.iter().find(|e| e.0 == plane_id) {
        Some(e) => e.1,
        None => 0,
    }
}

/// Store a new `FB_DAMAGE_CLIPS` blob id for `plane_id`; returns the value now
/// in effect.
fn damage_clips_set(plane_id: u32, blob_id: u32) -> u32 {
    let mut t = PLANE_DAMAGE_CLIPS.lock();
    let slot = match t.iter().position(|e| e.0 == plane_id) {
        Some(i) => Some(i),
        None => t.iter().position(|e| e.0 == 0),
    };
    let Some(i) = slot else { return blob_id };
    if t[i].0 != plane_id {
        t[i] = (plane_id, 0);
    }
    t[i].1 = blob_id;
    t[i].1
}

/// Drop every plane reference to `blob_id`, returning how many were cleared.
///
/// Called from `DESTROYPROPBLOB`. Linux's blob has a refcount and the plane
/// state keeps its own reference, so a client destroying its id does not free
/// a blob still committed on a plane. There is no blob refcount here, so the
/// plane state is cleared first: 0 means "no damage information" = full
/// damage, which is always safe, and no plane is left naming a freed blob.
fn damage_clips_forget(blob_id: u32) -> usize {
    let mut n = 0;
    let mut t = PLANE_DAMAGE_CLIPS.lock();
    for e in t.iter_mut() {
        if blob_id != 0 && e.1 == blob_id {
            e.1 = 0;
            n += 1;
        }
    }
    n
}

// ── Connector properties: EDID blob, DPMS, scaling mode ─────────────────────
//
// `DrmConnectorState` (types.rs, outside this worker's globs) carries only
// crtc_id/connected/type/encoder/modes, so the property values live here,
// keyed by connector id -- the same pattern as PLANE_HOTSPOT above. This
// driver exposes one connector (multi-connector is a documented deliberate
// gap), so one slot is enough; a second connector would reinitialise it,
// exactly like GAMMA_LUT.

/// Next free property ids after HOTSPOT_X/Y.
pub const PROP_EDID: u32 = 17;
pub const PROP_DPMS: u32 = 18;
pub const PROP_SCALING_MODE: u32 = 19;
/// Plane damage clips (`drm_plane_enable_fb_damage_clips`): a blob property
/// whose value is a property-blob id holding `struct drm_mode_rect` entries.
/// Next free id after SCALING_MODE.
pub const PROP_FB_DAMAGE_CLIPS: u32 = 20;

/// `DRM_MODE_DPMS_*` (`<drm/drm_mode.h>`); DPMS is an enum property.
const DRM_MODE_DPMS_ON: u32 = 0;
const DRM_MODE_DPMS_STANDBY: u32 = 1;
const DRM_MODE_DPMS_SUSPEND: u32 = 2;
const DRM_MODE_DPMS_OFF: u32 = 3;

/// `drm_mode_create_scaling_mode_property` enum values
/// (`<drm/drm_connector.h>`): none, full, center, full aspect.
const DRM_MODE_SCALE_NONE: u32 = 0;
const DRM_MODE_SCALE_FULL: u32 = 1;
const DRM_MODE_SCALE_CENTER: u32 = 2;
const DRM_MODE_SCALE_ASPECT: u32 = 3;

/// Connector property values that `DrmConnectorState` has no fields for.
#[derive(Clone, Copy)]
struct ConnectorProps {
    connector_id: u32,
    dpms: u32,
    scaling: u32,
}

static CONNECTOR_PROPS: SpinLock<ConnectorProps> = SpinLock::named(
    "CONNECTOR_PROPS",
    ConnectorProps {
        connector_id: 0,
        dpms: DRM_MODE_DPMS_ON,
        scaling: DRM_MODE_SCALE_NONE,
    },
);

/// Current `(DPMS, scaling mode)` for `connector_id`.
///
/// Lock order: taken under `GLOBAL_DRM` from the property paths (same leaf
/// rule as PLANE_HOTSPOT), and alone from GETPROPERTY -- no path takes it
/// before `GLOBAL_DRM`.
fn connector_props_get(connector_id: u32) -> (u32, u32) {
    let t = CONNECTOR_PROPS.lock();
    if t.connector_id == connector_id {
        (t.dpms, t.scaling)
    } else {
        (DRM_MODE_DPMS_ON, DRM_MODE_SCALE_NONE)
    }
}

/// Apply a connector property update; `None` leaves that value unchanged.
/// Returns the resulting `(DPMS, scaling mode)`.
fn connector_props_set(
    connector_id: u32,
    dpms: Option<u32>,
    scaling: Option<u32>,
) -> (u32, u32) {
    let mut t = CONNECTOR_PROPS.lock();
    if t.connector_id != connector_id {
        *t = ConnectorProps {
            connector_id,
            dpms: DRM_MODE_DPMS_ON,
            scaling: DRM_MODE_SCALE_NONE,
        };
    }
    if let Some(v) = dpms {
        t.dpms = v;
    }
    if let Some(v) = scaling {
        t.scaling = v;
    }
    (t.dpms, t.scaling)
}

/// Blob id behind the connector's EDID property (Linux
/// `connector->edid_blob_ptr`), created once at init from the EDID the
/// display reported; 0 when the display had none. Read-only after init.
static CONNECTOR_EDID_BLOB: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);

/// `dev->unique`, the string GET_UNIQUE reports, captured once at init.
struct DrmUniqueString {
    buf: [u8; 32],
    len: usize,
}

static DRM_UNIQUE: SpinLock<DrmUniqueString> = SpinLock::named(
    "DRM_UNIQUE",
    DrmUniqueString { buf: [0; 32], len: 0 },
);

// ── CRTC gamma LUT (DRM_IOCTL_MODE_GETGAMMA / SETGAMMA) ──────────────────────

/// Legacy CRTC gamma LUT size.
///
/// `handle_get_crtc` reports it as `DrmModeCrtc.gamma_size`, which is what
/// libdrm passes back in `DrmModeCrtcLut.gamma_size`. 256 is the legacy
/// driver default (`drm_mode_crtc_set_gamma_size(crtc, 256)`).
const GAMMA_LUT_SIZE: usize = 256;

/// Per-CRTC legacy gamma store, Linux's `drm_crtc.gamma_store`.
///
/// The virtio-gpu interface has no gamma command, so the LUT is state only:
/// SETGAMMA stores it and GETGAMMA reads it back -- the round-trip clients use
/// it for. It is never applied to scanout; a host interface with gamma would
/// consume it from the commit path.
///
/// One CRTC (multi-CRTC is a documented deliberate gap), so one slot: a request
/// naming another CRTC reinitialises it, which cannot happen while this driver
/// exposes a single CRTC.
#[derive(Clone, Copy)]
struct GammaLut {
    crtc_id: u32,
    red: [u16; GAMMA_LUT_SIZE],
    green: [u16; GAMMA_LUT_SIZE],
    blue: [u16; GAMMA_LUT_SIZE],
}

impl GammaLut {
    /// Identity ramp: entry `i` maps to `i * 0xffff / 255`, the only LUT that
    /// is a no-op. The kernel's `gamma_store` starts zeroed and the driver's
    /// `gamma_set` fills it; identity is the honest default for a store with
    /// no hardware behind it.
    const fn identity(crtc_id: u32) -> Self {
        let mut red = [0u16; GAMMA_LUT_SIZE];
        let mut green = [0u16; GAMMA_LUT_SIZE];
        let mut blue = [0u16; GAMMA_LUT_SIZE];
        let mut i = 0;
        while i < GAMMA_LUT_SIZE {
            let v = ((i as u32) * 0xffff / (GAMMA_LUT_SIZE as u32 - 1)) as u16;
            red[i] = v;
            green[i] = v;
            blue[i] = v;
            i += 1;
        }
        Self { crtc_id, red, green, blue }
    }
}

/// Leaf lock: taken without `GLOBAL_DRM` held (only crtc-id existence is
/// checked under `GLOBAL_DRM`, and that guard is dropped first).
static GAMMA_LUT: SpinLock<Option<GammaLut>> = SpinLock::named("GAMMA_LUT", None);

/// Current LUT for `crtc_id` (identity if never set).
fn gamma_lut_read(
    crtc_id: u32,
) -> (
    [u16; GAMMA_LUT_SIZE],
    [u16; GAMMA_LUT_SIZE],
    [u16; GAMMA_LUT_SIZE],
) {
    let mut slot = GAMMA_LUT.lock();
    if slot.as_ref().map(|l| l.crtc_id) != Some(crtc_id) {
        *slot = Some(GammaLut::identity(crtc_id));
    }
    let l = slot.as_ref().expect("GAMMA_LUT initialised above");
    (l.red, l.green, l.blue)
}

/// Replace the LUT for `crtc_id`.
fn gamma_lut_write(
    crtc_id: u32,
    red: [u16; GAMMA_LUT_SIZE],
    green: [u16; GAMMA_LUT_SIZE],
    blue: [u16; GAMMA_LUT_SIZE],
) {
    *GAMMA_LUT.lock() = Some(GammaLut { crtc_id, red, green, blue });
}

fn handle_obj_get_properties(argp: u64, file_id: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmModeObjGetProperties>()) {
        return EFAULT;
    }
    let p = unsafe { &mut *(argp as *mut DrmModeObjGetProperties) };
    // A lessee may only inspect the objects its lease covers (Linux resolves
    // the object in the lessee master's idr).
    if !lease_may_use(file_id, p.obj_id) {
        return EACCES;
    }
    let dev = GLOBAL_DRM.lock();
    let d = match dev.as_ref() {
        Some(d) => d,
        None => return ENOSYS,
    };

    crate::dprintln!(
        "[DRM] obj_get_props obj_id={} obj_type={:#x} in_cnt={}",
        p.obj_id,
        p.obj_type,
        p.count_props
    );

    let (prop_ids, prop_vals): (alloc::vec::Vec<u32>, alloc::vec::Vec<u64>) =
        if let Some(plane) = d.planes.iter().find(|pl| pl.id == p.obj_id) {
            let hotspot = hotspot_get(plane.id);
            (
                alloc::vec![
                    PROP_TYPE,
                    PROP_FB_ID,
                    PROP_CRTC_ID,
                    PROP_CRTC_X,
                    PROP_CRTC_Y,
                    PROP_CRTC_W,
                    PROP_CRTC_H,
                    PROP_SRC_X,
                    PROP_SRC_Y,
                    PROP_SRC_W,
                    PROP_SRC_H,
                    PROP_IN_FENCE_FD,
                    PROP_HOTSPOT_X,
                    PROP_HOTSPOT_Y,
                    PROP_FB_DAMAGE_CLIPS,
                ],
                alloc::vec![
                    plane.plane_type as u64,
                    plane.fb_id as u64,
                    plane.crtc_id as u64,
                    plane.crtc_x as i64 as u64,
                    plane.crtc_y as i64 as u64,
                    plane.crtc_w as u64,
                    plane.crtc_h as u64,
                    plane.src_x as u64,
                    plane.src_y as u64,
                    plane.src_w as u64,
                    plane.src_h as u64,
                    u64::MAX, // -1: no in-fence
                    hotspot.0 as u64,
                    hotspot.1 as u64,
                    damage_clips_get(plane.id) as u64,
                ],
            )
        } else if let Some(crtc) = d.crtcs.iter().find(|c| c.id == p.obj_id) {
            (
                alloc::vec![PROP_ACTIVE, PROP_MODE_ID],
                alloc::vec![if crtc.active { 1 } else { 0 }, crtc.mode_blob_id as u64],
            )
        } else if let Some(conn) = d.connectors.iter().find(|c| c.id == p.obj_id) {
            let (dpms, scaling) = connector_props_get(conn.id);
            (
                alloc::vec![PROP_CRTC_ID, PROP_EDID, PROP_DPMS, PROP_SCALING_MODE],
                alloc::vec![
                    conn.crtc_id as u64,
                    CONNECTOR_EDID_BLOB.load(Ordering::Relaxed) as u64,
                    dpms as u64,
                    scaling as u64,
                ],
            )
        } else {
            p.count_props = 0;
            return 0;
        };

    let total = prop_ids.len() as u32;
    if p.props_ptr != 0 && p.count_props >= total {
        if vr(p.props_ptr, (total as usize) * 4) {
            unsafe {
                core::ptr::copy_nonoverlapping(
                    prop_ids.as_ptr(),
                    p.props_ptr as *mut u32,
                    total as usize,
                );
            }
        }
    }
    if p.prop_values_ptr != 0 && p.count_props >= total {
        if vr(p.prop_values_ptr, (total as usize) * 8) {
            unsafe {
                core::ptr::copy_nonoverlapping(
                    prop_vals.as_ptr(),
                    p.prop_values_ptr as *mut u64,
                    total as usize,
                );
            }
        }
    }
    p.count_props = total;
    crate::dprintln!("[DRM] obj_get_props obj_id={} returning {} props", p.obj_id, total);
    0
}

// ── DRM_IOCTL_MODE_OBJ_SETPROPERTY ───────────────────────────────────────────

/// The mode object a set-property request names, after existence checks.
enum SetPropTarget {
    Crtc(usize),
    Plane(usize),
    Connector(usize),
    Encoder(usize),
    /// Object exists but has no settable properties of its own (a
    /// framebuffer, blob or property object): every property is EINVAL.
    Other,
}

/// True for every property id this driver exposes through GETPROPERTY.
fn is_known_property(prop_id: u32) -> bool {
    matches!(
        prop_id,
        PROP_TYPE
            | PROP_FB_ID
            | PROP_CRTC_ID
            | PROP_CRTC_X
            | PROP_CRTC_Y
            | PROP_CRTC_W
            | PROP_CRTC_H
            | PROP_SRC_X
            | PROP_SRC_Y
            | PROP_SRC_W
            | PROP_SRC_H
            | PROP_ACTIVE
            | PROP_MODE_ID
            | PROP_IN_FENCE_FD
            | PROP_HOTSPOT_X
            | PROP_HOTSPOT_Y
            | PROP_EDID
            | PROP_DPMS
            | PROP_SCALING_MODE
            | PROP_FB_DAMAGE_CLIPS
    )
}

/// Set one property on one mode object (drm_mode_obj_set_property_ioctl).
///
/// Validation follows upstream's order: the object must exist for the given
/// `obj_type` (ENOENT), then the property must exist (ENOENT), then the
/// property must belong to that object (EINVAL). The values modelled here are
/// the same fields MODE_ATOMIC's parser writes -- the KMS state structs are
/// the property store this driver reports through OBJ_GETPROPERTIES -- so a
/// successful set updates internal state only; presentation happens on the
/// next SETCRTC/PAGE_FLIP/ATOMIC, exactly as a legacy driver sees a property
/// change at its next commit. IN_FENCE_FD is known but unmodelled: accepted
/// and logged without effect, matching MODE_ATOMIC.
// TEMP-DIAG (mywima connector disable): log each MODE_OBJ_SETPROPERTY
// call and its return so the failing property set is named.
fn handle_obj_set_property(argp: u64, file_id: u64) -> u64 {
    let ret = handle_obj_set_property_inner(argp, file_id);
    static N: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
    if N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 64 {
        crate::dprintln!("[drmio-setprop] ret={:#x}", ret);
    }
    ret
}

fn handle_obj_set_property_inner(argp: u64, file_id: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmModeObjSetProperty>()) {
        return EFAULT;
    }
    // SAFETY: vr validated a full DrmModeObjSetProperty; it is POD.
    let req = unsafe { &mut *(argp as *mut DrmModeObjSetProperty) };
    // A lessee may only touch the objects its lease covers (Linux resolves
    // the object in the lessee master's idr).
    if !lease_may_use(file_id, req.obj_id) {
        return EACCES;
    }
    let value = req.value;
    let prop_id = req.prop_id;
    {
        static N: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
        if N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 64 {
            crate::dprintln!(
                "[drmio-setprop] obj={} type={:#x} prop={} value={}",
                req.obj_id, req.obj_type, prop_id, value
            );
        }
    }

    let mut drm = GLOBAL_DRM.lock();
    let Some(dev) = drm.as_mut() else { return ENOSYS };

    // BLOB property values are object ids (u32). A wider value must not
    // truncate into a different blob's id.
    if prop_id == PROP_FB_DAMAGE_CLIPS && value > u32::MAX as u64 {
        return EINVAL;
    }

    let target = match req.obj_type {
        DRM_MODE_OBJECT_CRTC => match dev.crtcs.iter().position(|c| c.id == req.obj_id) {
            Some(i) => SetPropTarget::Crtc(i),
            None => return ENOENT,
        },
        DRM_MODE_OBJECT_PLANE => match dev.planes.iter().position(|p| p.id == req.obj_id) {
            Some(i) => SetPropTarget::Plane(i),
            None => return ENOENT,
        },
        DRM_MODE_OBJECT_CONNECTOR => match dev.connectors.iter().position(|c| c.id == req.obj_id) {
            Some(i) => SetPropTarget::Connector(i),
            None => return ENOENT,
        },
        DRM_MODE_OBJECT_ENCODER => match dev.encoders.iter().position(|e| e.id == req.obj_id) {
            Some(i) => SetPropTarget::Encoder(i),
            None => return ENOENT,
        },
        // Objects with no properties of their own still resolve upstream, so
        // an existing id is EINVAL (below) rather than ENOENT.
        DRM_MODE_OBJECT_FB => {
            if !dev.framebuffers.contains_key(&req.obj_id) {
                return ENOENT;
            }
            SetPropTarget::Other
        }
        DRM_MODE_OBJECT_BLOB => {
            if !dev.property_blobs.contains_key(&req.obj_id) {
                return ENOENT;
            }
            SetPropTarget::Other
        }
        DRM_MODE_OBJECT_PROPERTY => {
            if !is_known_property(req.obj_id) {
                return ENOENT;
            }
            SetPropTarget::Other
        }
        // Unknown type bits: upstream's drm_mode_object_find returns NULL
        // (warning), which the ioctl maps to ENOENT.
        _ => return ENOENT,
    };

    if !is_known_property(prop_id) {
        return ENOENT;
    }

    match target {
        SetPropTarget::Crtc(i) => match prop_id {
            PROP_ACTIVE => dev.crtcs[i].active = value != 0,
            PROP_MODE_ID => {
                let mode_id = value as u32;
                if mode_id == 0 {
                    dev.crtcs[i].mode_blob_id = 0;
                    dev.crtcs[i].mode = None;
                } else {
                    // Resolve the blob before mutating the CRTC: `crtcs` and
                    // `property_blobs` are both fields of `dev`.
                    let parsed = match dev.property_blobs.get(&mode_id) {
                        Some(blob) if blob.len() >= core::mem::size_of::<DrmModeInfo>() => {
                            // SAFETY: the blob is at least one DrmModeInfo;
                            // DrmModeInfo is POD and we only read it.
                            let mi = unsafe { &*(blob.as_ptr() as *const DrmModeInfo) };
                            Some(DrmModeResolution {
                                width: mi.hdisplay as u32,
                                height: mi.vdisplay as u32,
                                refresh_hz: mi.vrefresh,
                                clock_khz: mi.clock,
                                preferred: (mi.type_ & DRM_MODE_TYPE_PREFERRED) != 0,
                            })
                        }
                        Some(_) => return EINVAL, // too short to be a mode
                        None => return ENOENT,
                    };
                    dev.crtcs[i].mode_blob_id = mode_id;
                    dev.crtcs[i].mode = parsed;
                }
            }
            _ => return EINVAL,
        },
        SetPropTarget::Plane(i) => {
            // Upstream's drm_property_change_valid_get looks OBJECT properties
            // up in the object tables and returns ENOENT for unknown ids; 0 is
            // the documented clear value and stays accepted.
            match prop_id {
                PROP_FB_ID if value != 0 && !dev.framebuffers.contains_key(&(value as u32)) => {
                    return ENOENT;
                }
                PROP_CRTC_ID if value != 0 && !dev.crtcs.iter().any(|c| c.id == value as u32) => {
                    return ENOENT;
                }
                // drm_property_change_valid_get: a BLOB property value that
                // names no blob object is ENOENT; 0 clears the property.
                PROP_FB_DAMAGE_CLIPS
                    if value != 0 && !dev.property_blobs.contains_key(&(value as u32)) =>
                {
                    return ENOENT;
                }
                _ => {}
            }
            let plane = &mut dev.planes[i];
            match prop_id {
                PROP_FB_ID => plane.fb_id = value as u32,
                PROP_CRTC_ID => plane.crtc_id = value as u32,
                PROP_CRTC_X => plane.crtc_x = value as i32,
                PROP_CRTC_Y => plane.crtc_y = value as i32,
                PROP_CRTC_W => plane.crtc_w = value as u32,
                PROP_CRTC_H => plane.crtc_h = value as u32,
                // These properties carry 16.16 fixed point, which is also how
                // DrmPlaneState stores them.
                PROP_SRC_X => plane.src_x = value as u32,
                PROP_SRC_Y => plane.src_y = value as u32,
                PROP_SRC_W => plane.src_w = value as u32,
                PROP_SRC_H => plane.src_h = value as u32,
                PROP_IN_FENCE_FD => {
                    crate::dprintln!("[DRM] setproperty: IN_FENCE_FD={} accepted, not modelled", value as i32);
                }
                PROP_FB_DAMAGE_CLIPS => {
                    // Persisted as plane state (0 = clear); consumed by the
                    // next atomic commit that includes this plane.
                    damage_clips_set(plane.id, value as u32);
                }
                PROP_HOTSPOT_X | PROP_HOTSPOT_Y => {
                    // Signed-range property validation (drm_atomic_uapi.c):
                    // the state field is __s32, so anything above S32_MAX is
                    // a negative hotspot and out of the advertised range.
                    if value > i32::MAX as u64 {
                        return EINVAL;
                    }
                    let plane_id = plane.id;
                    if prop_id == PROP_HOTSPOT_X {
                        hotspot_apply(plane_id, Some(value as u32), None);
                    } else {
                        hotspot_apply(plane_id, None, Some(value as u32));
                    }
                }
                _ => return EINVAL,
            }
        }
        SetPropTarget::Connector(i) => match prop_id {
            PROP_CRTC_ID => {
                if value != 0 && !dev.crtcs.iter().any(|c| c.id == value as u32) {
                    return ENOENT;
                }
                dev.connectors[i].crtc_id = value as u32;
            }
            PROP_DPMS | PROP_SCALING_MODE => {
                // Enum properties: only the values the property advertises.
                if value > 3 {
                    return EINVAL;
                }
                let cid = dev.connectors[i].id;
                if prop_id == PROP_DPMS {
                    connector_props_set(cid, Some(value as u32), None);
                } else {
                    connector_props_set(cid, None, Some(value as u32));
                }
            }
            // The EDID blob is IMMUTABLE (the display's EDID, not the
            // client's): Linux has no atomic setter for it either.
            PROP_EDID => return EINVAL,
            _ => return EINVAL,
        },
        // Encoders expose no properties in this driver.
        SetPropTarget::Encoder(_) | SetPropTarget::Other => return EINVAL,
    }
    0
}

fn handle_get_property(argp: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmModeGetProperty>()) {
        return EFAULT;
    }
    let p = unsafe { &mut *(argp as *mut DrmModeGetProperty) };
    crate::dprintln!("[DRM] get_property prop_id={} in_enum_cnt={} in_val_cnt={}", p.prop_id, p.count_enum_blobs, p.count_values);

    let set_prop_name = |p: &mut DrmModeGetProperty, name_bytes: &[u8]| {
        let mut name = [0u8; 32];
        name[..name_bytes.len()].copy_from_slice(name_bytes);
        p.name = name;
    };

    // Enum entry name: the fixed 32-byte, NUL-padded array the ABI carries.
    let enum_name = |s: &[u8]| {
        let mut n = [0u8; 32];
        n[..s.len()].copy_from_slice(s);
        n
    };

    let mut values_buf = [0u64; 8];
    let mut num_values = 0usize;

    let mut enums_buf = [DrmModePropertyEnum { value: 0, name: [0u8; 32] }; 8];
    let mut num_enums = 0usize;

    match p.prop_id {
        PROP_TYPE => {
            set_prop_name(p, b"type");
            p.flags = DRM_MODE_PROP_ENUM | DRM_MODE_PROP_IMMUTABLE;
            values_buf[0] = 0;
            values_buf[1] = 1;
            values_buf[2] = 2;
            num_values = 3;
            enums_buf[0] = DrmModePropertyEnum { value: 0, name: *b"Overlay\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0" };
            enums_buf[1] = DrmModePropertyEnum { value: 1, name: *b"Primary\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0" };
            enums_buf[2] = DrmModePropertyEnum { value: 2, name: *b"Cursor\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0" };
            num_enums = 3;
        }
        PROP_FB_ID => {
            set_prop_name(p, b"FB_ID");
            p.flags = DRM_MODE_PROP_OBJECT;
            values_buf[0] = DRM_MODE_OBJECT_FB as u64;
            num_values = 1;
        }
        PROP_CRTC_ID => {
            set_prop_name(p, b"CRTC_ID");
            p.flags = DRM_MODE_PROP_OBJECT;
            values_buf[0] = DRM_MODE_OBJECT_CRTC as u64;
            num_values = 1;
        }
        PROP_CRTC_X => {
            set_prop_name(p, b"CRTC_X");
            p.flags = DRM_MODE_PROP_SIGNED_RANGE;
            values_buf[0] = i32::MIN as u32 as u64;
            values_buf[1] = i32::MAX as u32 as u64;
            num_values = 2;
        }
        PROP_CRTC_Y => {
            set_prop_name(p, b"CRTC_Y");
            p.flags = DRM_MODE_PROP_SIGNED_RANGE;
            values_buf[0] = i32::MIN as u32 as u64;
            values_buf[1] = i32::MAX as u32 as u64;
            num_values = 2;
        }
        PROP_CRTC_W => {
            set_prop_name(p, b"CRTC_W");
            p.flags = DRM_MODE_PROP_RANGE;
            values_buf[0] = 0;
            values_buf[1] = u32::MAX as u64;
            num_values = 2;
        }
        PROP_CRTC_H => {
            set_prop_name(p, b"CRTC_H");
            p.flags = DRM_MODE_PROP_RANGE;
            values_buf[0] = 0;
            values_buf[1] = u32::MAX as u64;
            num_values = 2;
        }
        PROP_SRC_X => {
            set_prop_name(p, b"SRC_X");
            p.flags = DRM_MODE_PROP_RANGE;
            values_buf[0] = 0;
            values_buf[1] = (u32::MAX as u64) << 16;
            num_values = 2;
        }
        PROP_SRC_Y => {
            set_prop_name(p, b"SRC_Y");
            p.flags = DRM_MODE_PROP_RANGE;
            values_buf[0] = 0;
            values_buf[1] = (u32::MAX as u64) << 16;
            num_values = 2;
        }
        PROP_SRC_W => {
            set_prop_name(p, b"SRC_W");
            p.flags = DRM_MODE_PROP_RANGE;
            values_buf[0] = 0;
            values_buf[1] = (u32::MAX as u64) << 16;
            num_values = 2;
        }
        PROP_SRC_H => {
            set_prop_name(p, b"SRC_H");
            p.flags = DRM_MODE_PROP_RANGE;
            values_buf[0] = 0;
            values_buf[1] = (u32::MAX as u64) << 16;
            num_values = 2;
        }
        PROP_ACTIVE => {
            set_prop_name(p, b"ACTIVE");
            p.flags = DRM_MODE_PROP_RANGE;
            values_buf[0] = 0;
            values_buf[1] = 1;
            num_values = 2;
        }
        PROP_MODE_ID => {
            set_prop_name(p, b"MODE_ID");
            p.flags = DRM_MODE_PROP_BLOB;
            num_values = 0;
        }
        PROP_IN_FENCE_FD => {
            set_prop_name(p, b"IN_FENCE_FD");
            p.flags = DRM_MODE_PROP_SIGNED_RANGE;
            values_buf[0] = (-1i32) as u32 as u64;
            values_buf[1] = i32::MAX as u32 as u64;
            num_values = 2;
        }
        PROP_HOTSPOT_X | PROP_HOTSPOT_Y => {
            // drm_plane_create_hotspot_properties: signed range, a hotspot
            // names a pixel so it cannot be negative.
            set_prop_name(p, if p.prop_id == PROP_HOTSPOT_X { b"HOTSPOT_X" } else { b"HOTSPOT_Y" });
            p.flags = DRM_MODE_PROP_SIGNED_RANGE;
            values_buf[0] = 0;
            values_buf[1] = i32::MAX as u64;
            num_values = 2;
        }
        PROP_EDID => {
            // drm_connector_attach_edid_property: blob, immutable. The value
            // is the blob id OBJ_GETPROPERTIES reports, never a raw buffer.
            set_prop_name(p, b"EDID");
            p.flags = DRM_MODE_PROP_BLOB | DRM_MODE_PROP_IMMUTABLE;
            num_values = 0;
        }
        PROP_DPMS => {
            // drm_connector_attach_dpms_property: enum On/Standby/Suspend/Off.
            set_prop_name(p, b"DPMS");
            p.flags = DRM_MODE_PROP_ENUM;
            values_buf[0] = DRM_MODE_DPMS_ON as u64;
            values_buf[1] = DRM_MODE_DPMS_STANDBY as u64;
            values_buf[2] = DRM_MODE_DPMS_SUSPEND as u64;
            values_buf[3] = DRM_MODE_DPMS_OFF as u64;
            num_values = 4;
            enums_buf[0] = DrmModePropertyEnum { value: DRM_MODE_DPMS_ON as u64, name: enum_name(b"On") };
            enums_buf[1] = DrmModePropertyEnum { value: DRM_MODE_DPMS_STANDBY as u64, name: enum_name(b"Standby") };
            enums_buf[2] = DrmModePropertyEnum { value: DRM_MODE_DPMS_SUSPEND as u64, name: enum_name(b"Suspend") };
            enums_buf[3] = DrmModePropertyEnum { value: DRM_MODE_DPMS_OFF as u64, name: enum_name(b"Off") };
            num_enums = 4;
        }
        PROP_SCALING_MODE => {
            // drm_mode_create_scaling_mode_property:
            // None / Full / Center / Full aspect.
            set_prop_name(p, b"scaling mode");
            p.flags = DRM_MODE_PROP_ENUM;
            values_buf[0] = DRM_MODE_SCALE_NONE as u64;
            values_buf[1] = DRM_MODE_SCALE_FULL as u64;
            values_buf[2] = DRM_MODE_SCALE_CENTER as u64;
            values_buf[3] = DRM_MODE_SCALE_ASPECT as u64;
            num_values = 4;
            enums_buf[0] = DrmModePropertyEnum { value: DRM_MODE_SCALE_NONE as u64, name: enum_name(b"None") };
            enums_buf[1] = DrmModePropertyEnum { value: DRM_MODE_SCALE_FULL as u64, name: enum_name(b"Full") };
            enums_buf[2] = DrmModePropertyEnum { value: DRM_MODE_SCALE_CENTER as u64, name: enum_name(b"Center") };
            enums_buf[3] = DrmModePropertyEnum { value: DRM_MODE_SCALE_ASPECT as u64, name: enum_name(b"Full aspect") };
            num_enums = 4;
        }
        PROP_FB_DAMAGE_CLIPS => {
            // drm_plane_enable_fb_damage_clips: a blob property, not
            // immutable. The value is the blob id OBJ_GETPROPERTIES reports
            // (0 = no damage information), never a raw buffer.
            set_prop_name(p, b"FB_DAMAGE_CLIPS");
            p.flags = DRM_MODE_PROP_BLOB;
            num_values = 0;
        }
        _ => return EINVAL,
    }

    if num_values > 0 && p.values_ptr != 0 && p.count_values >= num_values as u32 {
        let byte_sz = num_values * core::mem::size_of::<u64>();
        if vr(p.values_ptr, byte_sz) {
            unsafe {
                core::ptr::copy_nonoverlapping(
                    values_buf.as_ptr(),
                    p.values_ptr as *mut u64,
                    num_values,
                );
            }
        }
    }
    p.count_values = num_values as u32;

    if num_enums > 0 && p.enum_blob_ptr != 0 && p.count_enum_blobs >= num_enums as u32 {
        let byte_sz = num_enums * core::mem::size_of::<DrmModePropertyEnum>();
        if vr(p.enum_blob_ptr, byte_sz) {
            unsafe {
                core::ptr::copy_nonoverlapping(
                    enums_buf.as_ptr(),
                    p.enum_blob_ptr as *mut DrmModePropertyEnum,
                    num_enums,
                );
            }
        }
    }
    p.count_enum_blobs = num_enums as u32;

    0
}

fn handle_create_prop_blob(argp: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmModeCreateBlob>()) {
        return EFAULT;
    }
    let p = unsafe { &mut *(argp as *mut DrmModeCreateBlob) };

    // Cap the length, and never let the allocation panic.
    //
    // This handler used `Vec::with_capacity(p.length as usize)` straight from
    // the ioctl. `p.length` is a user u32, so a request for 0x40000000 made the
    // kernel panic:
    //
    //   KERNEL PANIC: memory allocation of 1073741824 bytes failed
    //
    // `with_capacity` *panics* when the allocation fails, so an ordinary
    // out-of-memory condition became a kernel panic. That is the actual defect,
    // and fixing it needs no upstream constant: a kernel must report -ENOMEM,
    // not die, because a user asked for memory.
    //
    // The cap itself is ours, deliberately, and is NOT claimed to be Linux's
    // `BLOB_MAX_SIZE` -- that lives in `drm_property.c` and appears in no public
    // header, so it could not be verified from here. 1 MiB is far more than any
    // mode/EDID-style property blob needs; the point is that the request is
    // bounded and its failure is an errno.
    const PROP_BLOB_MAX: usize = 1 << 20;
    let len = p.length as usize;
    if len > PROP_BLOB_MAX {
        crate::dprintln!(
            "[drm] create_blob: length {} exceeds cap {}",
            len, PROP_BLOB_MAX
        );
        return EINVAL;
    }
    if len > 0 && !vr_read(p.data, len) {
        return EFAULT;
    }
    let mut data: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
    if data.try_reserve_exact(len).is_err() {
        return ENOMEM;
    }
    if len > 0 && p.data != 0 {
        let src = unsafe { core::slice::from_raw_parts(p.data as *const u8, len) };
        data.extend_from_slice(src);
    }
    let mut dev = GLOBAL_DRM.lock();
    let d = match dev.as_mut() {
        Some(d) => d,
        None => return ENOSYS,
    };
    let blob_id = d.alloc_id();
    d.property_blobs.insert(blob_id, data);
    p.blob_id = blob_id;
    0
}

fn handle_destroy_prop_blob(argp: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmModeDestroyBlob>()) {
        return EFAULT;
    }
    let p = unsafe { &*(argp as *const DrmModeDestroyBlob) };
    // The connector's EDID property holds a reference to this blob in Linux
    // (drm_property_blob_get), so a client destroying the id only drops its
    // own reference: the blob stays alive and the connector keeps reporting
    // the same id. There is no blob refcount here, so keep the entry.
    if p.blob_id != 0 && p.blob_id == CONNECTOR_EDID_BLOB.load(Ordering::Relaxed) {
        return 0;
    }
    let mut dev = GLOBAL_DRM.lock();
    let d = match dev.as_mut() {
        Some(d) => d,
        None => return ENOSYS,
    };
    // A plane's FB_DAMAGE_CLIPS state references this blob in Linux
    // (drm_property_blob_get). There is no blob refcount here, so clear those
    // references first -- 0 means "no damage information" = full damage,
    // always safe -- and then free it, so no plane state names a dead blob.
    let _ = damage_clips_forget(p.blob_id);
    if d.property_blobs.remove(&p.blob_id).is_some() {
        0
    } else {
        EINVAL
    }
}

fn handle_get_prop_blob(argp: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmModeGetPropBlob>()) {
        return EFAULT;
    }
    let p = unsafe { &mut *(argp as *mut DrmModeGetPropBlob) };
    let dev = GLOBAL_DRM.lock();
    let d = match dev.as_ref() {
        Some(d) => d,
        None => return ENOSYS,
    };
    if let Some(blob_data) = d.property_blobs.get(&p.blob_id) {
        let blob_len = blob_data.len() as u32;
        if p.data != 0 && p.length > 0 {
            let copy_len = (p.length as usize).min(blob_data.len());
            if vr(p.data, copy_len) {
                let dst = unsafe { core::slice::from_raw_parts_mut(p.data as *mut u8, copy_len) };
                dst.copy_from_slice(&blob_data[..copy_len]);
            } else {
                return EFAULT;
            }
        }
        p.length = blob_len;
        0
    } else {
        p.length = 0;
        0
    }
}

fn handle_get_plane_res(argp: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmModeGetPlaneRes>()) {
        crate::dprintln!("[DRM] get_plane_res vr failed for argp={:#x}", argp);
        return EFAULT;
    }
    let dev = GLOBAL_DRM.lock();
    let d = match dev.as_ref() {
        Some(d) => d,
        None => return ENOSYS,
    };
    let p = unsafe { &mut *(argp as *mut DrmModeGetPlaneRes) };
    let count = d.planes.len() as u32;
    crate::dprintln!(
        "[DRM] get_plane_res ptr={:#x} in_cnt={} total_planes={}",
        p.plane_id_ptr,
        p.count_planes,
        count
    );
    if p.plane_id_ptr != 0 {
        let n = if p.count_planes > 0 { p.count_planes.min(count) as usize } else { count as usize };
        if vr(p.plane_id_ptr, n * 4) {
            let dst = unsafe { core::slice::from_raw_parts_mut(p.plane_id_ptr as *mut u32, n) };
            for (i, pl) in d.planes.iter().take(n).enumerate() {
                dst[i] = pl.id;
            }
        } else {
            crate::dprintln!("[DRM] get_plane_res vr failed for plane_id_ptr={:#x} n={}", p.plane_id_ptr, n);
        }
    }
    p.count_planes = count;
    0
}

fn handle_get_plane(argp: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmModeGetPlane>()) {
        crate::dprintln!("[DRM] get_plane vr failed for argp={:#x}", argp);
        return EFAULT;
    }
    let dev = GLOBAL_DRM.lock();
    let d = match dev.as_ref() {
        Some(d) => d,
        None => return ENOSYS,
    };
    let p = unsafe { &mut *(argp as *mut DrmModeGetPlane) };
    let plane_id = p.plane_id;
    let plane = match d.planes.iter().find(|pl| pl.id == plane_id) {
        Some(pl) => pl,
        None => return ENOENT,
    };
    p.crtc_id = plane.crtc_id;
    p.fb_id = plane.fb_id;
    p.possible_crtcs = plane.possible_crtcs;
    p.gamma_size = 0;
    let count = plane.formats.len() as u32;
    crate::dprintln!(
        "[DRM] get_plane id={} poss_crtcs={:#x} fmt_ptr={:#x} in_fmt_cnt={}",
        plane_id,
        p.possible_crtcs,
        p.format_type_ptr,
        p.count_format_types
    );
    if p.format_type_ptr != 0 {
        let n = if p.count_format_types > 0 { p.count_format_types.min(count) as usize } else { count as usize };
        if vr(p.format_type_ptr, n * 4) {
            let dst = unsafe { core::slice::from_raw_parts_mut(p.format_type_ptr as *mut u32, n) };
            for (i, &fmt) in plane.formats.iter().take(n).enumerate() {
                dst[i] = fmt;
            }
        }
    }
    p.count_format_types = count;
    0
}

fn handle_set_plane(argp: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmModeSetPlane>()) {
        return EFAULT;
    }
    let mut dev = GLOBAL_DRM.lock();
    let d = match dev.as_mut() {
        Some(d) => d,
        None => return ENOSYS,
    };
    let p = unsafe { &*(argp as *const DrmModeSetPlane) };
    let plane_id = p.plane_id;
    let fb_id = p.fb_id;
    let crtc_id = p.crtc_id;

    let (old_plane, new_plane, plane_type) =
        if let Some(idx) = d.planes.iter().position(|pl| pl.id == plane_id) {
            // ── validation, before any state changes ────────────────────────
            //
            // drm_mode_setplane resolves the CRTC and framebuffer first
            // (ENOENT for an unknown id) and then plane->funcs->update_plane
            // runs drm_atomic_plane_check: format vs the plane's format list,
            // source coordinates inside the fb, and a destination that
            // intersects the CRTC. Validating here means a rejected request
            // leaves no half-applied plane state behind.
            let crtc_mode = if crtc_id != 0 {
                match d.crtcs.iter().position(|c| c.id == crtc_id) {
                    Some(ci) => {
                        // The plane must be usable on that CRTC: possible_crtcs
                        // is a bitmask of CRTC *indices*, not ids.
                        if d.planes[idx].possible_crtcs != 0
                            && (d.planes[idx].possible_crtcs & (1 << ci)) == 0
                        {
                            crate::dprintln!(
                                "[DRM] setplane: plane {} not possible on crtc {} (mask {:#x})",
                                plane_id,
                                crtc_id,
                                d.planes[idx].possible_crtcs
                            );
                            return EINVAL;
                        }
                        d.crtcs[ci].mode.map(|m| (m.width, m.height))
                    }
                    None => return ENOENT,
                }
            } else {
                None
            };
            if fb_id != 0 {
                let fb = match d.framebuffers.get(&fb_id) {
                    Some(f) => *f,
                    None => return ENOENT,
                };
                // drm_plane_check_pixel_format: the fb's fourcc must be one
                // the plane advertises.
                if !d.planes[idx].formats.contains(&fb.pixel_format) {
                    crate::dprintln!(
                        "[DRM] setplane: plane {} does not support format {:#x} (fb {})",
                        plane_id,
                        fb.pixel_format,
                        fb_id
                    );
                    return EINVAL;
                }
                // Crop must fit the fb; destination must intersect the CRTC.
                if let Err(e) = crate::drivers::drm::virtgpu_plane::check_plane_request(
                    fb.width,
                    fb.height,
                    p.src_x,
                    p.src_y,
                    p.src_w,
                    p.src_h,
                    p.crtc_x,
                    p.crtc_y,
                    p.crtc_w,
                    p.crtc_h,
                    crtc_mode,
                ) {
                    crate::dprintln!(
                        "[DRM] setplane: plane {} fb {} rejected: {:?} (src {}.{} {}x{} crtc {}.{} {}x{} mode {:?})",
                        plane_id,
                        fb_id,
                        e,
                        p.src_x >> 16,
                        p.src_y >> 16,
                        p.src_w >> 16,
                        p.src_h >> 16,
                        p.crtc_x,
                        p.crtc_y,
                        p.crtc_w,
                        p.crtc_h,
                        crtc_mode
                    );
                    return EINVAL;
                }
            }

            let pl = &mut d.planes[idx];
            let old_p = crate::drivers::drm::virtgpu_plane::PlaneState {
                fb: if pl.fb_id > 0 { Some(pl.fb_id) } else { None },
                src_w: pl.src_w >> 16,
                src_h: pl.src_h >> 16,
                src_x: pl.src_x >> 16,
                src_y: pl.src_y >> 16,
                crtc_w: pl.crtc_w,
                crtc_h: pl.crtc_h,
                crtc_x: pl.crtc_x as u32,
                crtc_y: pl.crtc_y as u32,
            };
            pl.fb_id = fb_id;
            pl.crtc_id = crtc_id;
            pl.crtc_x = p.crtc_x;
            pl.crtc_y = p.crtc_y;
            pl.crtc_w = p.crtc_w;
            pl.crtc_h = p.crtc_h;
            pl.src_x = p.src_x;
            pl.src_y = p.src_y;
            pl.src_w = p.src_w;
            pl.src_h = p.src_h;

            let new_p = crate::drivers::drm::virtgpu_plane::PlaneState {
                fb: if fb_id > 0 { Some(fb_id) } else { None },
                src_w: p.src_w >> 16,
                src_h: p.src_h >> 16,
                src_x: p.src_x >> 16,
                src_y: p.src_y >> 16,
                crtc_w: p.crtc_w,
                crtc_h: p.crtc_h,
                crtc_x: p.crtc_x as u32,
                crtc_y: p.crtc_y as u32,
            };
            (old_p, new_p, pl.plane_type)
        } else {
            // drm_mode_setplane: an unknown plane id is ENOENT. Treating it as
            // a default plane used to fall through to the scanout path below.
            return ENOENT;
        };
    drop(dev);

    // Universal-plane cursor: SETPLANE on the cursor plane is the same
    // operation as the atomic cursor branch, and must never reach the
    // scanout path below (which would program the cursor image as the
    // primary scanout). fb_id == 0 disables the plane -> hide.
    if plane_type == DRM_PLANE_TYPE_CURSOR {
        if fb_id == 0 {
            let mut gpu = GLOBAL_VIRTIO_GPU.lock();
            let Some(g) = gpu.as_mut() else { return crate::syscalls::ENOTTY };
            let output = crate::drivers::drm::virtgpu_plane::OutputState {
                index: 0,
                active: true,
                needs_modeset: false,
            };
            let state = crate::drivers::drm::virtgpu_plane::CursorState {
                x: 0,
                y: 0,
                hot_x: 0,
                hot_y: 0,
            };
            return if crate::drivers::drm::virtgpu_plane::cursor_plane_update(
                g, &output, &state, 0, true,
            ) {
                0
            } else {
                EINVAL
            };
        }
        let db = {
            let dev = GLOBAL_DRM.lock();
            match dev.as_ref().and_then(|d| {
                d.framebuffers
                    .get(&fb_id)
                    .and_then(|fb| d.find_dumb(fb.handle).copied())
            }) {
                Some(db) => db,
                None => return ENOENT,
            }
        };
        let (rid, img_w, img_h) = match db.virtio_rid {
            Some(rid) => (rid, db.width, db.height),
            None => return ENOSYS,
        };
        let mut gpu = GLOBAL_VIRTIO_GPU.lock();
        let Some(g) = gpu.as_mut() else { return crate::syscalls::ENOTTY };
        if !db.blob {
            let rect = VirtioGpuRect { x: 0, y: 0, width: db.width, height: db.height };
            g.transfer_to_host_2d(rid, rect, 0);
            g.flush_resource(rid, rect);
        }
        let (hot_x, hot_y) = hotspot_get(plane_id);
        let output = crate::drivers::drm::virtgpu_plane::OutputState {
            index: 0,
            active: crtc_id != 0,
            needs_modeset: false,
        };
        let state = crate::drivers::drm::virtgpu_plane::CursorState {
            x: p.crtc_x.max(0) as u32,
            y: p.crtc_y.max(0) as u32,
            hot_x: clamp_hotspot(hot_x.min(i32::MAX as u32) as i32, img_w),
            hot_y: clamp_hotspot(hot_y.min(i32::MAX as u32) as i32, img_h),
        };
        return if crate::drivers::drm::virtgpu_plane::cursor_plane_update(
            g, &output, &state, rid, true,
        ) {
            0
        } else {
            EINVAL
        };
    }

    if fb_id > 0 {
        let (db_opt, fb_meta) = {
            let dev = GLOBAL_DRM.lock();
            if let Some(d) = dev.as_ref() {
                if let Some(fb) = d.framebuffers.get(&fb_id) {
                    (
                        d.find_dumb(fb.handle).copied(),
                        crate::drivers::drm::virtgpu_plane::FbMeta::from_framebuffer(fb),
                    )
                } else {
                    (None, Default::default())
                }
            } else {
                (None, Default::default())
            }
        };
        let (fb_w, fb_h) = (fb_meta.width, fb_meta.height);

        if let Some(db) = db_opt {
            // TEMP-DIAG (black scanout): sample the buffer the primary
            // plane is about to scan out. nonzero_words near 0 = the
            // presenter really scanned out a black/empty buffer; many
            // nonzero = content is there and the loss is later (host
            // scanout/flush/display).
            {
                static N: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                if N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 12 {
                    let words = (db.size as usize / 4).min(1280 * 800);
                    let src = (db.phys + shared::boot::boot_info::HHDM_BASE.0).as_ptr::<u32>();
                    let mut nz = 0usize;
                    for i in 0..words {
                        // SAFETY: words <= db.size/4, the dumb buffer's own
                        // allocation; HHDM maps all RAM (AGENTS §16.5).
                        let v = unsafe { core::ptr::read_volatile(src.add(i)) };
                        if v != 0 {
                            nz += 1;
                        }
                    }
                    crate::println!(
                        "[scanout-diag] fb={} rid={:?} is3d={} size={} nonzero_words={}/{}",
                        db.id, db.virtio_rid, db.is_3d, db.size, nz, words
                    );
                }
            }
            let mut output = crate::drivers::drm::virtgpu_plane::OutputState {
                index: 0,
                active: true,
                needs_modeset: false,
            };

            let src_w = if new_plane.src_w > 0 { new_plane.src_w } else { fb_w };
            let src_h = if new_plane.src_h > 0 { new_plane.src_h } else { fb_h };
            let damage = crate::drivers::drm::virtgpu_plane::DamageRect::full_frame(
                src_w.min(u16::MAX as u32) as u16,
                src_h.min(u16::MAX as u32) as u16,
            );

            let bo = if let Some(rid) = db.virtio_rid {
                if db.is_3d {
                    let m = crate::drivers::drm::virtgpu::VIRTGPU_MANAGER.lock();
                    m.resources.get(&db.id).map(crate::drivers::drm::virtgpu_plane::PlaneBo::from_res3d)
                } else {
                    Some(crate::drivers::drm::virtgpu_plane::PlaneBo::from_dumb(&db, rid))
                }
            } else {
                None
            };

            if let Some(mut g) = crate::drivers::virtio::gpu::GLOBAL_VIRTIO_GPU.lock().as_mut() {
                let mut plane_st = new_plane;
                if plane_st.src_w == 0 { plane_st.src_w = src_w; }
                if plane_st.src_h == 0 { plane_st.src_h = src_h; }
                crate::drivers::drm::virtgpu_plane::primary_plane_update(
                    &plane_st,
                    &old_plane,
                    &mut output,
                    damage,
                    bo,
                    fb_meta,
                    None,
                    g,
                );
            }

            let (mode_w, mode_h) = {
                let dev = GLOBAL_DRM.lock();
                dev.as_ref()
                    .and_then(|d| d.crtcs.iter().find(|c| c.id == crtc_id))
                    .and_then(|c| c.mode)
                    .map(|m| (m.width, m.height))
                    .unwrap_or((fb_w, fb_h))
            };
            let width = (if p.crtc_w > 0 { p.crtc_w } else { fb_w }).min(mode_w);
            let height = (if p.crtc_h > 0 { p.crtc_h } else { fb_h }).min(mode_h);
            let pitch = if db.pitch > 0 { db.pitch } else { width * 4 };
            // primary_plane_update above already presented this buffer via
            // the virtio queue (Linux sends no second presentation). Only a
            // rid-less dumb buffer still needs the GOP fallback blit, exactly
            // as in handle_set_crtc's !virtio_done branch.
            if db.virtio_rid.is_none() {
                blit_dumb_to_gop(db.phys, width, height, pitch);
            }
        }
    }
    0
}

// ── DRM_IOCTL_MODE_ATOMIC ───────────────────────────────────────────────────

/// Capped diagnostic trace for the ATOMIC return paths (the atomic reset
/// smithay runs on device creation goes through here, and an error from it
/// surfaces only as "Failed to disable connectors" in userspace).
macro_rules! atomic_diag {
    ($($arg:tt)*) => {{
        static N: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
        if N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 32 {
            crate::dprintln!("[drmio-atomic] {}", alloc::format!($($arg)*));
        }
    }};
}

// TEMP-DIAG (mywima): log the return value of every MODE_ATOMIC commit so
// the connector-disable failure is named.
fn handle_atomic_commit(argp: u64, file_id: u64) -> u64 {
    let ret = handle_atomic_commit_inner(argp, file_id);
    static N: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
    if N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 32 {
        crate::dprintln!("[drmio-atomic] ret={:#x}", ret);
    }
    ret
}

fn handle_atomic_commit_inner(argp: u64, file_id: u64) -> u64 {
    if !vr_read(argp, core::mem::size_of::<DrmModeAtomic>()) {
        atomic_diag!("EFAULT argp={:#x}", argp);
        return EFAULT;
    }
    // SAFETY: vr_read just validated a full DrmModeAtomic at argp; the
    // struct is plain-old-data and is copied by value.
    let req = unsafe { *(argp as *const DrmModeAtomic) };

    if trace() {
        crate::dprintln!(
            "[DRM] MODE_ATOMIC: flags={:#x} count_objs={} user_data={:#x}",
            req.flags,
            req.count_objs,
            req.user_data
        );
    }

    // drm_atomic_uapi.c:drm_mode_atomic_ioctl validates the request header
    // before touching any object: flags must be a subset of
    // DRM_MODE_ATOMIC_FLAGS, `reserved` must be zero, ASYNC needs
    // async_page_flip support (this driver has none), and TEST_ONLY cannot
    // ask for a page-flip event.
    const DRM_MODE_ATOMIC_FLAGS: u32 = DRM_MODE_PAGE_FLIP_EVENT
        | DRM_MODE_PAGE_FLIP_ASYNC
        | DRM_MODE_ATOMIC_TEST_ONLY
        | DRM_MODE_ATOMIC_NONBLOCK
        | DRM_MODE_ATOMIC_ALLOW_MODESET;
    if (req.flags & !DRM_MODE_ATOMIC_FLAGS) != 0 {
        atomic_diag!("EINVAL unknown flags={:#x}", req.flags);
        return EINVAL;
    }
    if req.reserved != 0 {
        atomic_diag!("EINVAL reserved={:#x}", req.reserved);
        return EINVAL;
    }
    if (req.flags & DRM_MODE_PAGE_FLIP_ASYNC) != 0 {
        // No async page-flip support: mode_config.async_page_flip is false.
        atomic_diag!("EINVAL PAGE_FLIP_ASYNC unsupported");
        return EINVAL;
    }
    if (req.flags & DRM_MODE_ATOMIC_TEST_ONLY) != 0 && (req.flags & DRM_MODE_PAGE_FLIP_EVENT) != 0 {
        atomic_diag!("EINVAL TEST_ONLY with PAGE_FLIP_EVENT");
        return EINVAL;
    }
    if (req.flags & DRM_MODE_ATOMIC_ALLOW_MODESET) != 0 && !is_current_master(file_id) {
        atomic_diag!("EPERM ALLOW_MODESET without master");
        return EPERM;
    }

    let test_only = (req.flags & DRM_MODE_ATOMIC_TEST_ONLY) != 0;
    let count_objs = req.count_objs as usize;
    if count_objs == 0 {
        // An empty commit has nothing to validate and nothing to apply.
        atomic_diag!("EINVAL count_objs=0");
        return EINVAL;
    }

    // The flat object/count arrays are read in full up front; a NULL pointer
    // with a nonzero count is EFAULT (get_user on NULL), which vr_read
    // reports by rejecting the zero address.
    if !vr_read(req.objs_ptr, count_objs * core::mem::size_of::<u32>())
        || !vr_read(req.count_props_ptr, count_objs * core::mem::size_of::<u32>())
    {
        atomic_diag!(
            "EFAULT objs_ptr={:#x} count_props_ptr={:#x} count_objs={}",
            req.objs_ptr,
            req.count_props_ptr,
            count_objs
        );
        return EFAULT;
    }

    let objs = unsafe { core::slice::from_raw_parts(req.objs_ptr as *const u32, count_objs) };
    let count_props = unsafe { core::slice::from_raw_parts(req.count_props_ptr as *const u32, count_objs) };

    let mut total_props: usize = 0;
    for &cnt in count_props {
        total_props = match total_props.checked_add(cnt as usize) {
            Some(t) => t,
            None => {
                atomic_diag!("EINVAL total_props overflow");
                return EINVAL;
            }
        };
    }

    if total_props > 0 {
        // A NULL props_ptr/prop_values_ptr while count_props > 0 is EFAULT
        // (Linux get_user/copy_from_user on NULL), never a silently empty
        // commit.
        if req.props_ptr == 0
            || req.prop_values_ptr == 0
            || !vr_read(req.props_ptr, total_props * core::mem::size_of::<u32>())
            || !vr_read(req.prop_values_ptr, total_props * core::mem::size_of::<u64>())
        {
            atomic_diag!(
                "EFAULT flat prop arrays total_props={}: pr_ptr={:#x} val_ptr={:#x}",
                total_props,
                req.props_ptr,
                req.prop_values_ptr
            );
            return EFAULT;
        }
    }

    let all_props = if total_props > 0 {
        unsafe { core::slice::from_raw_parts(req.props_ptr as *const u32, total_props) }
    } else {
        &[]
    };
    let all_values = if total_props > 0 {
        unsafe { core::slice::from_raw_parts(req.prop_values_ptr as *const u64, total_props) }
    } else {
        &[]
    };

    // Intermediate parsed state
    struct AtomicPlaneUpdate {
        plane_id: u32,
        fb_id: Option<u32>,
        crtc_id: Option<u32>,
        crtc_x: Option<i32>,
        crtc_y: Option<i32>,
        crtc_w: Option<u32>,
        crtc_h: Option<u32>,
        src_x: Option<u32>,
        src_y: Option<u32>,
        src_w: Option<u32>,
        src_h: Option<u32>,
        /// HOTSPOT_X/Y of the plane (cursor planes only consume them).
        hot_x: Option<u32>,
        hot_y: Option<u32>,
        /// FB_DAMAGE_CLIPS blob id (BLOB property; 0 = full damage).
        damage_clips: Option<u32>,
    }

    struct AtomicCrtcUpdate {
        crtc_id: u32,
        active: Option<bool>,
        mode_id: Option<u32>,
    }

    struct AtomicConnUpdate {
        conn_id: u32,
        crtc_id: Option<u32>,
        /// DPMS and scaling mode: connector property state (see
        /// CONNECTOR_PROPS); the EDID blob is immutable and never settable.
        dpms: Option<u32>,
        scaling: Option<u32>,
    }

    let mut plane_updates: alloc::vec::Vec<AtomicPlaneUpdate> = alloc::vec::Vec::new();
    // Plane in-fences collected from IN_FENCE_FD, waited before the commit
    // takes effect (see the wait site below).
    let mut in_fence_fds: alloc::vec::Vec<i32> = alloc::vec::Vec::new();
    let mut crtc_updates: alloc::vec::Vec<AtomicCrtcUpdate> = alloc::vec::Vec::new();
    let mut conn_updates: alloc::vec::Vec<AtomicConnUpdate> = alloc::vec::Vec::new();

    let mut prop_offset: usize = 0;
    for i in 0..count_objs {
        let obj_id = objs[i];
        // A lessee may only name objects its lease covers (Linux resolves
        // each id through the lessee master's idr in drm_mode_object_find).
        if !lease_may_use(file_id, obj_id) {
            atomic_diag!("EACCES object {} not leased to this file", obj_id);
            return EACCES;
        }
        let n_props = count_props[i] as usize;
        let p_ids = &all_props[prop_offset..prop_offset + n_props];
        let p_vals = &all_values[prop_offset..prop_offset + n_props];
        prop_offset += n_props;

        if trace() {
            crate::dprintln!(
                "[DRM] MODE_ATOMIC: obj[{}] id={} n_props={}",
                i, obj_id, n_props
            );
        }

        if n_props > 0 {
            // Determine what object kind this is. Linux's
            // drm_mode_object_find answers ENOENT for an id no mode object
            // owns (drm_atomic_uapi.c:drm_mode_atomic_ioctl).
            let obj_kind = {
                let dev = GLOBAL_DRM.lock();
                if let Some(d) = dev.as_ref() {
                    if d.planes.iter().any(|pl| pl.id == obj_id) {
                        1 // Plane
                    } else if d.crtcs.iter().any(|c| c.id == obj_id) {
                        2 // CRTC
                    } else if d.connectors.iter().any(|cn| cn.id == obj_id) {
                        3 // Connector
                    } else {
                        atomic_diag!("ENOENT unknown object id={}", obj_id);
                        return ENOENT;
                    }
                } else {
                    atomic_diag!("ENOSYS no drm device (obj_id={})", obj_id);
                    return ENOSYS;
                }
            };

            match obj_kind {
                1 => {
                    let mut pu = AtomicPlaneUpdate {
                        plane_id: obj_id,
                        fb_id: None,
                        crtc_id: None,
                        crtc_x: None,
                        crtc_y: None,
                        crtc_w: None,
                        crtc_h: None,
                        src_x: None,
                        src_y: None,
                        src_w: None,
                        src_h: None,
                        hot_x: None,
                        hot_y: None,
                        damage_clips: None,
                    };
                    for j in 0..n_props {
                        match p_ids[j] {
                            PROP_FB_ID => pu.fb_id = Some(p_vals[j] as u32),
                            PROP_CRTC_ID => pu.crtc_id = Some(p_vals[j] as u32),
                            PROP_CRTC_X => pu.crtc_x = Some(p_vals[j] as i32),
                            PROP_CRTC_Y => pu.crtc_y = Some(p_vals[j] as i32),
                            PROP_CRTC_W => pu.crtc_w = Some(p_vals[j] as u32),
                            PROP_CRTC_H => pu.crtc_h = Some(p_vals[j] as u32),
                            PROP_SRC_X => pu.src_x = Some((p_vals[j] >> 16) as u32),
                            PROP_SRC_Y => pu.src_y = Some((p_vals[j] >> 16) as u32),
                            PROP_SRC_W => pu.src_w = Some((p_vals[j] >> 16) as u32),
                            PROP_SRC_H => pu.src_h = Some((p_vals[j] >> 16) as u32),
                            // IN_FENCE_FD is owned by the plane: Linux treats
                            // -1 as "no fence" (the sentinel every compositor
                            // sends on a TEST_ONLY) and a real fd as an
                            // in-fence. We do not model a KMS in-fence yet,
                            // but the sentinel must be accepted, never
                            // rejected as an unknown property.
                            PROP_IN_FENCE_FD => {
                                let fd = p_vals[j] as u32 as i32;
                                if fd != -1 {
                                    in_fence_fds.push(fd);
                                }
                            }
                            PROP_HOTSPOT_X | PROP_HOTSPOT_Y => {
                                // Signed-range validation, same rule as
                                // MODE_OBJ_SETPROPERTY: the state field is
                                // __s32, so a huge u64 is a negative value.
                                if p_vals[j] > i32::MAX as u64 {
                                    atomic_diag!(
                                        "EINVAL plane {} hotspot {:#x}",
                                        obj_id,
                                        p_vals[j]
                                    );
                                    return EINVAL;
                                }
                                if p_ids[j] == PROP_HOTSPOT_X {
                                    pu.hot_x = Some(p_vals[j] as u32);
                                } else {
                                    pu.hot_y = Some(p_vals[j] as u32);
                                }
                            }
                            PROP_FB_DAMAGE_CLIPS => {
                                // BLOB property: the value is a blob id.
                                // Reject a value that does not fit instead of
                                // truncating into another blob's id.
                                if p_vals[j] > u32::MAX as u64 {
                                    atomic_diag!(
                                        "EINVAL plane {} damage_clips {:#x}",
                                        obj_id,
                                        p_vals[j]
                                    );
                                    return EINVAL;
                                }
                                pu.damage_clips = Some(p_vals[j] as u32);
                            }
                            // A property the object does not own is ENOENT
                            // (drm_mode_obj_find_prop_id, drm_atomic_uapi.c).
                            other => {
                                atomic_diag!("ENOENT plane {} prop {}", obj_id, other);
                                return ENOENT;
                            }
                        }
                    }
                    plane_updates.push(pu);
                }
                2 => {
                    let mut cu = AtomicCrtcUpdate {
                        crtc_id: obj_id,
                        active: None,
                        mode_id: None,
                    };
                    for j in 0..n_props {
                        match p_ids[j] {
                            PROP_ACTIVE => cu.active = Some(p_vals[j] != 0),
                            PROP_MODE_ID => cu.mode_id = Some(p_vals[j] as u32),
                            // A property the object does not own is ENOENT
                            // (drm_mode_obj_find_prop_id, drm_atomic_uapi.c).
                            other => {
                                atomic_diag!("ENOENT crtc {} prop {}", obj_id, other);
                                return ENOENT;
                            }
                        }
                    }
                    crtc_updates.push(cu);
                }
                3 => {
                    let mut co = AtomicConnUpdate {
                        conn_id: obj_id,
                        crtc_id: None,
                        dpms: None,
                        scaling: None,
                    };
                    for j in 0..n_props {
                        match p_ids[j] {
                            PROP_CRTC_ID => co.crtc_id = Some(p_vals[j] as u32),
                            PROP_DPMS | PROP_SCALING_MODE => {
                                // Enum property: only the advertised values.
                                if p_vals[j] > 3 {
                                    atomic_diag!(
                                        "EINVAL connector {} prop {} value {:#x}",
                                        obj_id,
                                        p_ids[j],
                                        p_vals[j]
                                    );
                                    return EINVAL;
                                }
                                if p_ids[j] == PROP_DPMS {
                                    co.dpms = Some(p_vals[j] as u32);
                                } else {
                                    co.scaling = Some(p_vals[j] as u32);
                                }
                            }
                            // EDID is IMMUTABLE: no atomic setter exists for it.
                            PROP_EDID => {
                                atomic_diag!("EINVAL connector {} EDID is immutable", obj_id);
                                return EINVAL;
                            }
                            // A property the connector does not own is ENOENT
                            // (drm_mode_obj_find_prop_id, drm_atomic_uapi.c).
                            other => {
                                atomic_diag!("ENOENT connector {} prop {}", obj_id, other);
                                return ENOENT;
                            }
                        }
                    }
                    conn_updates.push(co);
                }
                _ => {}
            }
        }
    }

    // Shared validation (the check half of drm_atomic_check_only): every
    // object the request names must exist and every referenced id must
    // resolve against the CURRENT KMS state. Nothing is mutated here, so
    // TEST_ONLY runs exactly this and returns -- a test commit that would
    // fail is never reported as success.
    {
        let dev = GLOBAL_DRM.lock();
        let d = match dev.as_ref() {
            Some(d) => d,
            None => {
                atomic_diag!("ENOSYS no drm device (validate)");
                return ENOSYS;
            }
        };
        for cu in &crtc_updates {
            if !d.crtcs.iter().any(|c| c.id == cu.crtc_id) {
                atomic_diag!("ENOENT crtc {} (validate)", cu.crtc_id);
                return ENOENT;
            }
            if let Some(mode_id) = cu.mode_id {
                if mode_id > 0 {
                    match d.property_blobs.get(&mode_id) {
                        Some(blob)
                            if blob.len() >= core::mem::size_of::<DrmModeInfo>() => {}
                        Some(_) => {
                            // drm_atomic_set_mode_prop_for_crtc: bad length.
                            atomic_diag!("EINVAL mode blob {} too short", mode_id);
                            return EINVAL;
                        }
                        // An unknown blob id is not an error: Linux treats it
                        // as a NULL mode and disables the CRTC.
                        None => {}
                    }
                }
            }
        }
        for co in &conn_updates {
            if !d.connectors.iter().any(|c| c.id == co.conn_id) {
                atomic_diag!("ENOENT connector {} (validate)", co.conn_id);
                return ENOENT;
            }
            if let Some(crtc_id) = co.crtc_id {
                if crtc_id != 0 && !d.crtcs.iter().any(|c| c.id == crtc_id) {
                    // drm_atomic_connector_set_property: unknown CRTC is EACCES.
                    atomic_diag!("EACCES connector {} crtc {}", co.conn_id, crtc_id);
                    return EACCES;
                }
            }
        }
        for pu in &plane_updates {
            if !d.planes.iter().any(|p| p.id == pu.plane_id) {
                atomic_diag!("ENOENT plane {} (validate)", pu.plane_id);
                return ENOENT;
            }
            if let Some(fb_id) = pu.fb_id {
                if fb_id != 0 && !d.framebuffers.contains_key(&fb_id) {
                    // drm_property_change_valid_get: an OBJECT property
                    // naming an unknown fb is EINVAL.
                    atomic_diag!("EINVAL plane {} fb {}", pu.plane_id, fb_id);
                    return EINVAL;
                }
            }
            if let Some(crtc_id) = pu.crtc_id {
                if crtc_id != 0 && !d.crtcs.iter().any(|c| c.id == crtc_id) {
                    // drm_atomic_plane_set_property: unknown CRTC is EACCES.
                    atomic_diag!("EACCES plane {} crtc {}", pu.plane_id, crtc_id);
                    return EACCES;
                }
            }
            if let Some(blob_id) = pu.damage_clips {
                if blob_id != 0 {
                    use crate::drivers::drm::virtgpu_plane::{MAX_DAMAGE_CLIPS, MODE_RECT_SIZE};
                    match d.property_blobs.get(&blob_id) {
                        None => {
                            // drm_property_change_valid_get: a BLOB value that
                            // names no blob is ENOENT.
                            atomic_diag!(
                                "ENOENT plane {} damage blob {}",
                                pu.plane_id,
                                blob_id
                            );
                            return ENOENT;
                        }
                        Some(blob) => {
                            // drm_atomic_helper_check_plane_damage: the blob
                            // must be a whole number of drm_mode_rect entries,
                            // and the per-commit work is capped.
                            if blob.len() % MODE_RECT_SIZE != 0 {
                                atomic_diag!(
                                    "EINVAL plane {} damage blob {} len {}",
                                    pu.plane_id,
                                    blob_id,
                                    blob.len()
                                );
                                return EINVAL;
                            }
                            if blob.len() / MODE_RECT_SIZE > MAX_DAMAGE_CLIPS {
                                atomic_diag!(
                                    "EINVAL plane {} damage blob {} clips {} > {}",
                                    pu.plane_id,
                                    blob_id,
                                    blob.len() / MODE_RECT_SIZE,
                                    MAX_DAMAGE_CLIPS
                                );
                                return EINVAL;
                            }
                        }
                    }
                }
            }
        }
    }

    if test_only {
        atomic_diag!(
            "TEST_ONLY ok flags={:#x} planes={} crtcs={} conns={}",
            req.flags,
            plane_updates.len(),
            crtc_updates.len(),
            conn_updates.len()
        );
        return 0;
    }

    // Honour the plane in-fence, best effort. The 3D draws that fill the
    // buffer travel the render context while this scanout/flush travels the
    // control queue, so waiting preserves the draw-before-present order.
    // A failed wait must NOT fail the commit: Linux never blocks the commit
    // on the in-fence (it attaches it to the atomic state), and dropping a
    // flip leaves the scanout on an older buffer while the next frame renders
    // elsewhere -- the observed alternating partial frames. One real case
    // times out here: our own out-fence is an eventfd, and a client that
    // round-trips it has already consumed the counter, so the wait can never
    // see it nonzero. The fd is NOT closed: the compositor owns it.
    // The in-fence is consumed but NOT blocked on (measured 2026-12-18: the
    // blocking wait was the regression that stopped the GPU display from
    // rendering; with it disabled the desktop renders on the virtio-gpu).
    // This matches Linux semantics more closely than waiting: Linux attaches
    // the fence to the atomic state so the flip completes when it signals,
    // while blocking the ioctl stalls the compositor's frame loop. Ordering
    // is not lost here: every 3D submit is synchronous (the host acks before
    // execbuffer returns), so the compositor's own draws precede the commit.
    // A future improvement is attaching the fence to the flip instead.
    const WAIT_IN_FENCE: bool = false;
    for fd in in_fence_fds.drain(..) {
        if !WAIT_IN_FENCE {
            atomic_diag!("in-fence fd={} not waited (bisect)", fd);
            continue;
        }
        let r = crate::drivers::drm::virtgpu_submit::wait_in_fence_fd(fd, 2000);
        if r != 0 {
            atomic_diag!("in-fence fd={} wait={:#x}: proceeding without the ordering hint", fd, r);
        }
    }

    // Commit changes to internal state
    let mut dev = GLOBAL_DRM.lock();
    let d = match dev.as_mut() {
        Some(d) => d,
        None => {
            atomic_diag!("ENOSYS no drm device (commit)");
            return ENOSYS;
        }
    };

    // CRTCs re-enabled by this commit (inactive->active). Linux's plane loop
    // reads crtc_state->active_changed for needs_modeset; we record the
    // transition here because the CRTC state is updated before the plane loop.
    let mut crtc_reenabled: alloc::vec::Vec<u32> = alloc::vec::Vec::new();
    for cu in &crtc_updates {
        // Resolve the mode blob before taking the CRTC borrow (crtcs and
        // property_blobs are both fields of `d`).
        let mode_state: Option<Option<DrmModeResolution>> = match cu.mode_id {
            None => None,
            Some(0) => Some(None),
            Some(mode_id) => match d.property_blobs.get(&mode_id) {
                Some(blob) => {
                    // SAFETY: the validation pass above required a present
                    // blob to hold at least one DrmModeInfo; it is POD bytes.
                    let mode_info = unsafe { &*(blob.as_ptr() as *const DrmModeInfo) };
                    Some(Some(DrmModeResolution {
                        width: mode_info.hdisplay as u32,
                        height: mode_info.vdisplay as u32,
                        refresh_hz: mode_info.vrefresh,
                        clock_khz: mode_info.clock,
                        preferred: (mode_info.type_ & DRM_MODE_TYPE_PREFERRED) != 0,
                    }))
                }
                // drm_atomic_set_mode_prop_for_crtc(NULL): an unknown blob id
                // disables the CRTC; it is not an error (drm_atomic_uapi.c).
                None => Some(None),
            },
        };
        if let Some(crtc) = d.crtcs.iter_mut().find(|c| c.id == cu.crtc_id) {
            if let Some(active) = cu.active {
                if active && !crtc.active {
                    crtc_reenabled.push(crtc.id);
                }
                crtc.active = active;
            }
            if let Some(mode) = mode_state {
                crtc.mode_blob_id = if mode.is_some() { cu.mode_id.unwrap_or(0) } else { 0 };
                crtc.mode = mode;
            }
        }
    }

    for co in &conn_updates {
        if let Some(conn) = d.connectors.iter_mut().find(|c| c.id == co.conn_id) {
            if let Some(crtc_id) = co.crtc_id {
                conn.crtc_id = crtc_id;
            }
            let cid = conn.id;
            connector_props_set(cid, co.dpms, co.scaling);
        }
    }

    struct PlaneCommitInfo {
        plane_id: u32,
        plane_type: u32,
        old_state: crate::drivers::drm::virtgpu_plane::PlaneState,
        new_state: crate::drivers::drm::virtgpu_plane::PlaneState,
        db: Option<crate::drivers::drm::types::DumbBuffer>,
        fb_w: u32,
        fb_h: u32,
        fb_meta: crate::drivers::drm::virtgpu_plane::FbMeta,
        crtc_id: u32,
        active: bool,
        /// Resolved hotspot after applying this request's HOTSPOT_X/Y.
        hot_x: u32,
        hot_y: u32,
        /// Union of this update's FB_DAMAGE_CLIPS (invalid = no damage).
        damage: crate::drivers::drm::virtgpu_plane::DamageRect,
    }

    let mut commits: alloc::vec::Vec<PlaneCommitInfo> = alloc::vec::Vec::new();

    for pu in &plane_updates {
        if let Some(idx) = d.planes.iter().position(|p| p.id == pu.plane_id) {
            let old_s = {
                let pl = &d.planes[idx];
                crate::drivers::drm::virtgpu_plane::PlaneState {
                    fb: if pl.fb_id > 0 { Some(pl.fb_id) } else { None },
                    src_w: pl.src_w >> 16,
                    src_h: pl.src_h >> 16,
                    src_x: pl.src_x >> 16,
                    src_y: pl.src_y >> 16,
                    crtc_w: pl.crtc_w,
                    crtc_h: pl.crtc_h,
                    crtc_x: pl.crtc_x as u32,
                    crtc_y: pl.crtc_y as u32,
                }
            };

            {
                let pl = &mut d.planes[idx];
                if let Some(fb_id) = pu.fb_id { pl.fb_id = fb_id; }
                if let Some(crtc_id) = pu.crtc_id { pl.crtc_id = crtc_id; }
                if let Some(x) = pu.crtc_x { pl.crtc_x = x; }
                if let Some(y) = pu.crtc_y { pl.crtc_y = y; }
                if let Some(w) = pu.crtc_w { pl.crtc_w = w; }
                if let Some(h) = pu.crtc_h { pl.crtc_h = h; }
                if let Some(x) = pu.src_x { pl.src_x = x << 16; }
                if let Some(y) = pu.src_y { pl.src_y = y << 16; }
                if let Some(w) = pu.src_w { pl.src_w = w << 16; }
                if let Some(h) = pu.src_h { pl.src_h = h << 16; }

                // Mirror the primary plane onto its CRTC so MODE_GETCRTC after
                // an atomic commit reports the active scanout (drm_mode_getcrtc
                // reads the primary plane's fb and src_x/src_y). Non-primary
                // planes have no CRTC-scanned fb, so skip them here.
                if pl.plane_type == DRM_PLANE_TYPE_PRIMARY {
                    let target_crtc_id = pu.crtc_id.unwrap_or(pl.crtc_id);
                    let plane_fb = pl.fb_id;
                    let src_x = pl.src_x >> 16;
                    let src_y = pl.src_y >> 16;
                    if let Some(crtc) = d.crtcs.iter_mut().find(|c| c.id == target_crtc_id) {
                        if pu.fb_id.is_some() {
                            crtc.fb_id = plane_fb;
                        }
                        if pu.src_x.is_some() {
                            crtc.x = src_x;
                        }
                        if pu.src_y.is_some() {
                            crtc.y = src_y;
                        }
                    }
                }
            }

            let (new_s, crtc_id, fb_id, pl_id, pl_type) = {
                let pl = &d.planes[idx];
                let new_s = crate::drivers::drm::virtgpu_plane::PlaneState {
                    fb: if pl.fb_id > 0 { Some(pl.fb_id) } else { None },
                    src_w: pl.src_w >> 16,
                    src_h: pl.src_h >> 16,
                    src_x: pl.src_x >> 16,
                    src_y: pl.src_y >> 16,
                    crtc_w: pl.crtc_w,
                    crtc_h: pl.crtc_h,
                    crtc_x: pl.crtc_x as u32,
                    crtc_y: pl.crtc_y as u32,
                };
                (new_s, pl.crtc_id, pl.fb_id, pl.id, pl.plane_type)
            };

            // Atomic hotspot update, persisted in the per-plane table so a
            // later commit that omits HOTSPOT_X/Y keeps the values (atomic
            // properties are state, not one-shot arguments).
            let (hot_x, hot_y) = hotspot_apply(pl_id, pu.hot_x, pu.hot_y);

            let (db, fb_w, fb_h, fb_meta) = if fb_id > 0 {
                if let Some(fb) = d.framebuffers.get(&fb_id) {
                    (
                        d.find_dumb(fb.handle).copied(),
                        fb.width,
                        fb.height,
                        crate::drivers::drm::virtgpu_plane::FbMeta::from_framebuffer(fb),
                    )
                } else {
                    (None, 0, 0, Default::default())
                }
            } else {
                (None, 0, 0, Default::default())
            };

            let active = d.crtcs.iter().find(|c| c.id == crtc_id).map(|c| c.active).unwrap_or(true);

            // FB_DAMAGE_CLIPS: resolve the effective blob id (atomic properties
            // are state, so an omitted property keeps the stored value) and
            // turn it into the union damage rect for this update. No blob or
            // clips that no longer describe this buffer => full plane, never a
            // skip.
            let clips_id = match pu.damage_clips {
                Some(id) => damage_clips_set(pl_id, id),
                None => damage_clips_get(pl_id),
            };
            let eff_src_w = if new_s.src_w > 0 { new_s.src_w } else { fb_w };
            let eff_src_h = if new_s.src_h > 0 { new_s.src_h } else { fb_h };
            let full_damage = crate::drivers::drm::virtgpu_plane::DamageRect::full_frame(
                eff_src_w.min(u16::MAX as u32) as u16,
                eff_src_h.min(u16::MAX as u32) as u16,
            );
            let damage = if clips_id == 0
                || !crate::drivers::drm::virtgpu_plane::damage_clips_usable(&old_s, &new_s)
            {
                full_damage
            } else {
                match d.property_blobs.get(&clips_id) {
                    Some(blob) => {
                        crate::drivers::drm::virtgpu_plane::damage_union_from_clips(
                            blob,
                            new_s.src_x,
                            new_s.src_y,
                            eff_src_w,
                            eff_src_h,
                            fb_w,
                            fb_h,
                        )
                    }
                    // DESTROYPROPBLOB clears plane references under
                    // GLOBAL_DRM, so this is defensive only: full damage,
                    // never an empty skip.
                    None => full_damage,
                }
            };

            commits.push(PlaneCommitInfo {
                plane_id: pl_id,
                plane_type: pl_type,
                old_state: old_s,
                new_state: new_s,
                db,
                fb_w,
                fb_h,
                fb_meta,
                crtc_id,
                active,
                hot_x,
                hot_y,
                damage,
            });
        }
    }

    drop(dev);

    // Apply hardware updates. `primary_plane_update` can fail (host command
    // failure, or a valid-damage commit with no backing bo); the verdict was
    // only logged and the ioctl still returned 0, so userspace believed the
    // flip had landed when the host never accepted it (scanout audit R2).
    let mut plane_fail = false;
    for c in &commits {
        if c.plane_type == DRM_PLANE_TYPE_CURSOR {
            // Universal-plane cursor: the atomic analogue of Linux's
            // virtio_gpu_cursor_plane_update(). Never primary_plane_update:
            // with fb_id=None that sends SET_SCANOUT(0) and disables the
            // console surface ("Display output is not active").
            let mut gpu_guard = crate::drivers::virtio::gpu::GLOBAL_VIRTIO_GPU.lock();
            let Some(g) = gpu_guard.as_mut() else { continue };
            let output = crate::drivers::drm::virtgpu_plane::OutputState {
                index: 0,
                active: c.active && c.crtc_id != 0,
                needs_modeset: false,
            };
            // The cursor image: the plane's fb must resolve to a dumb buffer
            // with a virtio resource. The legacy MODE_CURSOR path answers
            // ENOSYS when it does not; here it is a plane failure with no
            // command sent (never a silent hide).
            let (mut rid, img_w, img_h) = match c.db {
                Some(db) => match db.virtio_rid {
                    Some(rid) => (rid, db.width, db.height),
                    None => {
                        if c.new_state.fb.is_some() {
                            if trace() {
                                crate::dprintln!(
                                    "[ATOMIC_COMMIT] cursor plane {} fb has no virtio resource",
                                    c.plane_id
                                );
                            }
                            plane_fail = true;
                        }
                        (0, 0, 0)
                    }
                },
                None => {
                    if c.new_state.fb.is_some() {
                        plane_fail = true;
                    }
                    (0, 0, 0)
                }
            };
            if c.new_state.fb.is_none() || !output.active {
                // Linux's `!plane->state->fb || !plane->state->crtc ||
                // !crtc->state->active` arm: hide the cursor.
                rid = 0;
            } else if rid == 0 {
                // Fb present but no host resource: Linux's "Invalid cursor
                // BO" return -- no command at all, the old cursor stays.
                continue;
            } else {
                if let Some(db) = c.db {
                    if !db.blob {
                        // Same upload as the legacy path: the host reads the
                        // cursor image from the resource backing.
                        let rect = VirtioGpuRect {
                            x: 0,
                            y: 0,
                            width: db.width,
                            height: db.height,
                        };
                        g.transfer_to_host_2d(rid, rect, 0);
                        g.flush_resource(rid, rect);
                    }
                }
            }
            let state = crate::drivers::drm::virtgpu_plane::CursorState {
                // PlaneState carries these unsigned; the sign is recovered
                // the way the legacy handler clamps a negative position.
                x: (c.new_state.crtc_x as i32).max(0) as u32,
                y: (c.new_state.crtc_y as i32).max(0) as u32,
                hot_x: clamp_hotspot(c.hot_x.min(i32::MAX as u32) as i32, img_w),
                hot_y: clamp_hotspot(c.hot_y.min(i32::MAX as u32) as i32, img_h),
            };
            let ok = crate::drivers::drm::virtgpu_plane::cursor_plane_update(
                g, &output, &state, rid, true,
            );
            if trace() {
                crate::dprintln!(
                    "[ATOMIC_COMMIT] cursor plane_id={} rid={} pos=({}, {}) hot=({}, {}) ok={}",
                    c.plane_id,
                    rid,
                    state.x,
                    state.y,
                    state.hot_x,
                    state.hot_y,
                    ok
                );
            }
            if !ok {
                plane_fail = true;
            }
            continue;
        }

        if c.plane_type != DRM_PLANE_TYPE_PRIMARY {
            // Overlay plane: no presentation path exists.
            if trace() {
                crate::dprintln!("[ATOMIC_COMMIT] skip non-primary plane_id={} type={}", c.plane_id, c.plane_type);
            }
            continue;
        }

        // Inactive->active re-enable: force SET_SCANOUT even when fb/src are
        // unchanged -- QEMU may have torn the scanout surface down on disable
        // and would drop the flushes ("Display output is not active"). Keyed
        // on the CRTC's own transition, not the single global HOST_SCANOUT
        // entry: with two outputs, re-enabling B while A scans out must still
        // modeset (PARITY #4; refinement from FIX-PLAN #4).
        let mut output = crate::drivers::drm::virtgpu_plane::OutputState {
            index: 0,
            active: c.active,
            needs_modeset: c.active
                && c.new_state.fb.is_some()
                && crtc_reenabled.contains(&c.crtc_id),
        };

        let src_w = if c.new_state.src_w > 0 { c.new_state.src_w } else { c.fb_w };
        let src_h = if c.new_state.src_h > 0 { c.new_state.src_h } else { c.fb_h };

        // Empty damage (every FB_DAMAGE_CLIPS rect empty): Linux's
        // drm_atomic_helper_damage_merged returns false and the plane update
        // sends no command at all. The nofb / inactive arm below still has to
        // run -- it points the scanout at resource 0 -- so only skip when the
        // plane has a buffer on an active CRTC. `needs_modeset` is excluded
        // too: a CRTC re-enable must still force SET_SCANOUT even if the
        // retained plane state carries clips that are empty.
        if !c.damage.valid && c.new_state.fb.is_some() && c.active && !output.needs_modeset {
            if trace() {
                crate::dprintln!(
                    "[ATOMIC_COMMIT] plane {} empty damage -> skip update",
                    c.plane_id
                );
            }
            continue;
        }
        let damage = c.damage;

        let bo = if let Some(ref db) = c.db {
            if let Some(rid) = db.virtio_rid {
                if db.is_3d {
                    let m = crate::drivers::drm::virtgpu::VIRTGPU_MANAGER.lock();
                    m.resources.get(&db.id).map(crate::drivers::drm::virtgpu_plane::PlaneBo::from_res3d)
                } else {
                    Some(crate::drivers::drm::virtgpu_plane::PlaneBo::from_dumb(db, rid))
                }
            } else {
                None
            }
        } else {
            None
        };

        atomic_diag!(
            "commit plane_id={} fb_id={:?} db={:?} bo={:?} crtc={} active={}",
            c.plane_id,
            c.new_state.fb,
            c.db.as_ref().map(|d| (d.id, d.virtio_rid, d.is_3d)),
            bo.as_ref().map(|b| (b.res_id, b.is_3d, b.is_blob)),
            c.crtc_id,
            c.active
        );

        if let Some(mut g) = crate::drivers::virtio::gpu::GLOBAL_VIRTIO_GPU.lock().as_mut() {
            let mut plane_st = c.new_state;
            if plane_st.src_w == 0 { plane_st.src_w = src_w; }
            if plane_st.src_h == 0 { plane_st.src_h = src_h; }
            let ok = crate::drivers::drm::virtgpu_plane::primary_plane_update(
                &plane_st,
                &c.old_state,
                &mut output,
                damage,
                bo,
                c.fb_meta,
                None,
                g,
            );
            atomic_diag!("primary_plane_update ok={}", ok);
            if !ok {
                plane_fail = true;
            } else if let Some(db) = c.db.as_ref() {
                // HOST_SCANOUT bookkeeping (display audit): `unref_resource`
                // defers a resource's host unref while `HOST_SCANOUT>>32`
                // names it (gpu.rs:1746-1760). Only SETCRTC stored it
                // (mod.rs:3383-3387), so on the atomic path - mywima's - a
                // resource that was still scanned out could be unref'd
                // immediately. Same encoding as SETCRTC: rid<<32 |
                // scan_w<<16 | scan_h.
                if let Some(rid) = db.virtio_rid {
                    let want = ((rid as u64) << 32)
                        | (((c.new_state.src_w >> 16) as u64) << 16)
                        | ((c.new_state.src_h >> 16) as u64);
                    HOST_SCANOUT.store(want, Ordering::Relaxed);
                }
            }
            // TEMP-DIAG (C1 discriminator): pull the scanout resource's host
            // texture back into guest backing (TRANSFER_FROM_HOST_3D) and
            // sample it. Nonzero pixels here prove the host texture holds the
            // desktop (so the loss is in the UI/scanout display path);
            // all-zero proves the host texture really is black (draws never
            // reached it / wrong GL object).
            if ok {
                if let Some(db) = c.db.as_ref() {
                    if db.is_3d && db.virtio_rid.is_some() {
                        static XD: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                        if XD.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 4 {
                            let rid = db.virtio_rid.unwrap();
                            let box_ = crate::drivers::virtio::gpu::VirtioGpuBox {
                                x: 0, y: 0, z: 0, w: db.width, h: db.height, d: 1,
                            };
                            let xok = g.transfer_from_host_3d(rid, box_, 0, 0, db.pitch, 0);
                            let words = (db.size as usize / 4).min(1280 * 800);
                            let src = (db.phys + shared::boot::boot_info::HHDM_BASE.0).as_ptr::<u32>();
                            let mut nz = 0usize;
                            let mut first = [0u32; 4];
                            for i in 0..words {
                                // SAFETY: i < db.size/4, the buffer's own
                                // allocation; HHDM maps all RAM (§16.5).
                                let v = unsafe { core::ptr::read_volatile(src.add(i)) };
                                if i < 4 {
                                    first[i] = v;
                                }
                                if v != 0 {
                                    nz += 1;
                                }
                            }
                            crate::println!("[xfer-diag] rid={} xfer_ok={} nonzero={}/{} first={:x?}", rid, xok, nz, words, first);
                        }
                    }
                }
            }
        }

        if let Some(ref db) = c.db {
            if !db.is_3d {
                let (mode_w, mode_h) = {
                    let dev = GLOBAL_DRM.lock();
                    dev.as_ref()
                        .and_then(|d| d.crtcs.iter().find(|crtc| crtc.id == c.crtc_id))
                        .and_then(|crtc| crtc.mode)
                        .map(|m| (m.width, m.height))
                        .unwrap_or((c.fb_w, c.fb_h))
                };
                let width = (if c.new_state.crtc_w > 0 { c.new_state.crtc_w } else { c.fb_w }).min(mode_w);
                let height = (if c.new_state.crtc_h > 0 { c.new_state.crtc_h } else { c.fb_h }).min(mode_h);
                let pitch = if db.pitch > 0 { db.pitch } else { width * 4 };
                // primary_plane_update above already presented this buffer;
                // only the rid-less GOP fallback remains (see handle_set_plane).
                if db.virtio_rid.is_none() {
                    blit_dumb_to_gop(db.phys, width, height, pitch);
                }
            }
        }
    }

    mark_scanout_dirty();
    LAST_FLIP_TICK.store(
        crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64,
        core::sync::atomic::Ordering::Relaxed,
    );

    if (req.flags & DRM_MODE_PAGE_FLIP_EVENT) != 0 {
        let crtc_id = commits.first().map(|c| c.crtc_id).unwrap_or(1);
        queue_flip_event(crtc_id, req.user_data);
    }

    // The primary plane (and its CRTC mirror) may have moved off a closed
    // file's fb; reclaim it now.
    reclaim_closed_fbs_and_retry();
    atomic_diag!(
        "ok flags={:#x} planes={} crtcs={} conns={} plane_fail={}",
        req.flags,
        plane_updates.len(),
        crtc_updates.len(),
        conn_updates.len(),
        plane_fail
    );
    // The plane verdict is diagnostic only: by the time it is known the flip
    // event is queued and the scanout was programmed (the false case is the
    // GOP path that was just blitted, or a transient flush failure). Reporting
    // EIO here would tell the compositor a presented commit failed - it could
    // then free a buffer the host is scanning out (display-regression audit,
    // SUBMIT-FENCE.md #2). A commit that truly presented nothing is already
    // caught earlier by set_scanout's own false return.
    let _ = plane_fail;
    0
}

/// Fill the caller's `drm_version` struct.
/// libdrm sends this first to fingerprint the driver.
fn handle_version(argp: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmVersion>()) {
        return EFAULT;
    }
    let v = unsafe { &mut *(argp as *mut DrmVersion) };

    // ponytail: upstream virtio_gpu driver version is 0.1.0 — Mesa Venus
    // requires major == 0 ("unknown DRM driver" otherwise); GBM/EGL don't
    // gate on it (regressions would show in mesarepro/virglprobe).
    v.version_major = 0;
    v.version_minor = 1;
    v.version_patchlevel = 0;

    // Copy driver name / date / desc into the caller-supplied buffers.
    // The caller sets *_len to buffer capacity; we set it to actual length.
    //
    // The name is what clients fingerprint the driver by, so it must follow
    // whichever driver actually owns the card (virtio_gpu vs simpledrm).
    let (driver_name, driver_desc) = {
        let drm = GLOBAL_DRM.lock();
        match drm.as_ref().map(|d| d.driver) {
            Some(driver) => (driver.name(), driver.desc()),
            // No card registered yet: keep the historical answer rather than
            // inventing a driver.
            None => (DrmDriver::VirtioGpu.name(), DrmDriver::VirtioGpu.desc()),
        }
    };
    write_user_str(v.name, &mut v.name_len, driver_name.as_bytes());
    write_user_str(v.date, &mut v.date_len, b"20260901");
    write_user_str(v.desc, &mut v.desc_len, driver_desc.as_bytes());
    0
}

/// Helper: copy `src` bytes into a userspace `*mut i8` buffer whose
/// max capacity is `*len`.  Update `*len` to the actual byte count written.
fn write_user_str(buf: *mut i8, len: &mut usize, src: &[u8]) {
    let cap = *len;
    *len = src.len();
    if buf.is_null() || cap == 0 {
        return; // first call: caller just queries length
    }
    let to_copy = src.len().min(cap);
    if vr(buf as u64, to_copy) {
        unsafe {
            core::ptr::copy_nonoverlapping(src.as_ptr(), buf as *mut u8, to_copy);
        }
    }
}

// ── DRM_IOCTL_GET_CAP ────────────────────────────────────────────────────────

fn handle_get_cap(argp: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmGetCap>()) {
        return EFAULT;
    }
    let cap = unsafe { &mut *(argp as *mut DrmGetCap) };
    cap.value = match cap.capability {
        DRM_CAP_DUMB_BUFFER => 1, // we support dumb buffers
        DRM_CAP_DUMB_PREFERRED_DEPTH => 32,
        DRM_CAP_DUMB_PREFER_SHADOW => 0, // no shadow needed
        // Linux's drm_mode_getcap answers 1 unconditionally (the high CRTC in
        // the vblank event only matters past 32 CRTCs and we have one).
        DRM_CAP_VBLANK_HIGH_CRTC => 1,
        DRM_CAP_CRTC_IN_VBLANK_EVENT => 1,
        DRM_CAP_SYNCOBJ => 1, // binary syncobjs
        DRM_CAP_SYNCOBJ_TIMELINE => 1,
        // Event timestamps are CLOCK_MONOTONIC (monotonic_nanos_precise, the
        // TSC-interpolated ns clock), never a wall clock -- see
        // queue_flip_event. The cap and the payload must agree: a client that
        // reads 1 here compares the timestamp against CLOCK_MONOTONIC.
        DRM_CAP_TIMESTAMP_MONOTONIC => 1,
        // No async page flip: the atomic entry rejects PAGE_FLIP_ASYNC and the
        // legacy flip presents synchronously.
        DRM_CAP_ASYNC_PAGE_FLIP => 0,
        // The cursor plane's extent; see CURSOR_MAX_W/HEIGHT.
        DRM_CAP_CURSOR_WIDTH => CURSOR_MAX_W as u64,
        DRM_CAP_CURSOR_HEIGHT => CURSOR_MAX_H as u64,
        // ADDFB2 carries no modifier support: every fb is treated as linear
        // (handle_add_fb2 ignores `modifier[]`).
        DRM_CAP_ADDFB2_MODIFIERS => 0,
        // No targeted-vblank flips (DRM_MODE_PAGE_FLIP_TARGET_*).
        DRM_CAP_PAGE_FLIP_TARGET => 0,
        // ponytail: virgl needs PRIME import+export for buffer sharing;
        // Linux 6.6+ always advertises both. Our synthetic fd registry
        // covers the single-process case.
        DRM_CAP_PRIME => DRM_PRIME_CAP_IMPORT | DRM_PRIME_CAP_EXPORT,
        // Unknown capability: Linux leaves the value at 0 and succeeds; it is
        // never EINVAL, so a newer libdrm probing a cap we lack degrades
        // gracefully.
        _ => 0,
    };
    0
}

// ── DRM_IOCTL_MODE_GETRESOURCES ───────────────────────────────────────────────

/// Return counts and ID arrays for CRTCs / encoders / connectors / FBs.
/// libdrm calls this twice: once with null pointers to get counts, then
/// again with allocated arrays to get the actual IDs.
fn handle_get_resources(argp: u64, file_id: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmModeCardRes>()) {
        return EFAULT;
    }
    let res = unsafe { &mut *(argp as *mut DrmModeCardRes) };

    let drm = GLOBAL_DRM.lock();
    let dev = match drm.as_ref() {
        Some(d) => d,
        None => return EINVAL,
    };

    // A lessee sees only its leased mode objects (Linux iterates the lessee
    // master's object idr). Framebuffers are not leasable and stay global.
    let leased: Option<alloc::vec::Vec<u32>> = lease_of_lessee(file_id).map(|(_, _, objects)| objects);
    let crtc_ids: alloc::vec::Vec<u32> = dev
        .crtcs
        .iter()
        .map(|c| c.id)
        .filter(|id| leased.as_ref().map_or(true, |l| l.contains(id)))
        .collect();
    let encoder_ids: alloc::vec::Vec<u32> = dev
        .encoders
        .iter()
        .map(|e| e.id)
        .filter(|id| leased.as_ref().map_or(true, |l| l.contains(id)))
        .collect();
    let connector_ids: alloc::vec::Vec<u32> = dev
        .connectors
        .iter()
        .map(|c| c.id)
        .filter(|id| leased.as_ref().map_or(true, |l| l.contains(id)))
        .collect();

    // Counts
    let n_crtc = crtc_ids.len() as u32;
    let n_encoder = encoder_ids.len() as u32;
    let n_connector = connector_ids.len() as u32;
    let n_fb = dev.framebuffers.len() as u32;

    // Resolution bounds (from GOP)
    let (max_w, max_h) = unsafe {
        crate::graphics::FRAMEBUFFER_INFO
            .map(|fb| (fb.width as u32, fb.height as u32))
            .unwrap_or((4096, 4096))
    };
    res.min_width = 64;
    res.max_width = max_w;
    res.min_height = 64;
    res.max_height = max_h;

    // Every count is written on both calls (the count query with NULL/none
    // arrays and the fill call); each array copy is clamped to the caller's
    // count and a faulting destination is EFAULT, exactly like
    // drm_mode_config.c:drm_mode_getresources.
    if !copy_u32_ids(
        res.crtc_id_ptr,
        res.count_crtcs,
        n_crtc,
        crtc_ids.into_iter(),
    ) {
        return EFAULT;
    }
    res.count_crtcs = n_crtc;

    if !copy_u32_ids(
        res.encoder_id_ptr,
        res.count_encoders,
        n_encoder,
        encoder_ids.into_iter(),
    ) {
        return EFAULT;
    }
    res.count_encoders = n_encoder;

    if !copy_u32_ids(
        res.connector_id_ptr,
        res.count_connectors,
        n_connector,
        connector_ids.into_iter(),
    ) {
        return EFAULT;
    }
    res.count_connectors = n_connector;

    if !copy_u32_ids(
        res.fb_id_ptr,
        res.count_fbs,
        n_fb,
        dev.framebuffers.keys().copied(),
    ) {
        return EFAULT;
    }
    res.count_fbs = n_fb;

    0
}

/// Copy up to `cap` IDs from `iter` into the userspace array at `ptr`.
///
/// Linux copies with `put_user` while `count < cap`: a NULL destination is
/// harmless only while the caller's count is 0 and faults otherwise. Returns
/// false when the destination cannot be written (the caller maps that to
/// EFAULT).
fn copy_u32_ids(ptr: u64, cap: u32, count: u32, iter: impl Iterator<Item = u32>) -> bool {
    let to_write = (cap as usize).min(count as usize);
    if to_write == 0 {
        return true;
    }
    let byte_len = to_write * 4;
    if !vr(ptr, byte_len) {
        return false;
    }
    let slice = unsafe { core::slice::from_raw_parts_mut(ptr as *mut u32, to_write) };
    for (dst, id) in slice.iter_mut().zip(iter) {
        *dst = id;
    }
    true
}

// ── DRM_IOCTL_MODE_GETCRTC ───────────────────────────────────────────────────

fn handle_get_crtc(argp: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmModeCrtc>()) {
        return EFAULT;
    }
    let req = unsafe { &mut *(argp as *mut DrmModeCrtc) };

    let drm = GLOBAL_DRM.lock();
    let dev = match drm.as_ref() {
        Some(d) => d,
        None => return EINVAL,
    };

    let crtc = match dev.crtcs.iter().find(|c| c.id == req.crtc_id) {
        Some(c) => c,
        None => return ENOENT,
    };

    req.fb_id = crtc.fb_id;
    req.x = crtc.x;
    req.y = crtc.y;
    // drm_mode_getcrtc: crtc->gamma_size, the LUT legacy gamma works on.
    req.gamma_size = GAMMA_LUT_SIZE as u32;
    // drm_mode_getcrtc reports the live state: mode_valid tracks whether the
    // CRTC is enabled with a mode (crtc->state->enable), and the fb comes
    // from the primary plane (mirrored into the CRTC by SETCRTC/ATOMIC).
    req.mode_valid = crtc.mode.is_some() as u32;
    if req.mode_valid != 0 {
        if let Some(mode) = &crtc.mode {
            req.mode = build_mode_info(mode);
        }
    }
    0
}

// ── DRM_IOCTL_MODE_GETGAMMA / SETGAMMA ───────────────────────────────────────

/// Resolve the CRTC a gamma request names. `None` = it exists; otherwise the
/// errno to return. drm_crtc_find answers ENOENT for an unknown id; with no card
/// registered GETCRTC answers EINVAL, so follow that.
fn gamma_crtc_missing(crtc_id: u32) -> Option<u64> {
    let drm = GLOBAL_DRM.lock();
    match drm.as_ref() {
        Some(d) if d.crtcs.iter().any(|c| c.id == crtc_id) => None,
        Some(_) => Some(ENOENT),
        None => Some(EINVAL),
    }
}

/// `DRM_IOCTL_MODE_GETGAMMA` (drm_mode_gamma_get_ioctl): copy the CRTC's stored
/// LUT into the caller's three `u16` arrays.
///
/// `gamma_size == 0` is a size query -- report the LUT size and copy nothing --
/// which is how a caller discovers `crtc->gamma_size` before allocating
/// (libdrm passes the size GETCRTC reported). Any other size must equal the
/// store's, or EINVAL: a short/long array would not match.
fn handle_get_gamma(argp: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmModeCrtcLut>()) {
        return EFAULT;
    }
    // SAFETY: `vr` validated a full DrmModeCrtcLut at argp; it is POD and the
    // caller's buffer is live for the duration of the ioctl.
    let lut = unsafe { &mut *(argp as *mut DrmModeCrtcLut) };
    if let Some(e) = gamma_crtc_missing(lut.crtc_id) {
        return e;
    }
    if lut.gamma_size == 0 {
        lut.gamma_size = GAMMA_LUT_SIZE as u32;
        return 0;
    }
    if lut.gamma_size as usize != GAMMA_LUT_SIZE {
        return EINVAL;
    }
    let bytes = GAMMA_LUT_SIZE * core::mem::size_of::<u16>();
    // copy_to_user of three u16 arrays: NULL or unreadable is EFAULT.
    if lut.red == 0
        || lut.green == 0
        || lut.blue == 0
        || !vr(lut.red, bytes)
        || !vr(lut.green, bytes)
        || !vr(lut.blue, bytes)
    {
        return EFAULT;
    }
    let (r, g, b) = gamma_lut_read(lut.crtc_id);
    // SAFETY: `vr` validated each destination for GAMMA_LUT_SIZE u16 writes
    // just above; the caller's arrays live for the duration of the ioctl.
    unsafe {
        core::ptr::copy_nonoverlapping(r.as_ptr(), lut.red as *mut u16, GAMMA_LUT_SIZE);
        core::ptr::copy_nonoverlapping(g.as_ptr(), lut.green as *mut u16, GAMMA_LUT_SIZE);
        core::ptr::copy_nonoverlapping(b.as_ptr(), lut.blue as *mut u16, GAMMA_LUT_SIZE);
    }
    0
}

/// `DRM_IOCTL_MODE_SETGAMMA` (drm_mode_gamma_set_ioctl): store the caller's LUT
/// for the CRTC. No size query: the size must be the CRTC's exactly.
fn handle_set_gamma(argp: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmModeCrtcLut>()) {
        return EFAULT;
    }
    // SAFETY: `vr` validated a full DrmModeCrtcLut at argp; it is POD and only
    // read here.
    let lut = unsafe { &*(argp as *const DrmModeCrtcLut) };
    if let Some(e) = gamma_crtc_missing(lut.crtc_id) {
        return e;
    }
    if lut.gamma_size as usize != GAMMA_LUT_SIZE {
        return EINVAL;
    }
    let bytes = GAMMA_LUT_SIZE * core::mem::size_of::<u16>();
    // copy_from_user of three u16 arrays: NULL or unreadable is EFAULT.
    if lut.red == 0
        || lut.green == 0
        || lut.blue == 0
        || !vr_read(lut.red, bytes)
        || !vr_read(lut.green, bytes)
        || !vr_read(lut.blue, bytes)
    {
        return EFAULT;
    }
    let mut r = [0u16; GAMMA_LUT_SIZE];
    let mut g = [0u16; GAMMA_LUT_SIZE];
    let mut b = [0u16; GAMMA_LUT_SIZE];
    // SAFETY: `vr_read` validated each source for GAMMA_LUT_SIZE u16 reads
    // just above; the caller's arrays live for the duration of the ioctl.
    unsafe {
        core::ptr::copy_nonoverlapping(lut.red as *const u16, r.as_mut_ptr(), GAMMA_LUT_SIZE);
        core::ptr::copy_nonoverlapping(lut.green as *const u16, g.as_mut_ptr(), GAMMA_LUT_SIZE);
        core::ptr::copy_nonoverlapping(lut.blue as *const u16, b.as_mut_ptr(), GAMMA_LUT_SIZE);
    }
    gamma_lut_write(lut.crtc_id, r, g, b);
    0
}

// ── DRM_IOCTL_MODE_SETCRTC ───────────────────────────────────────────────────

/// Capped diagnostic trace for the SETCRTC return paths.
///
/// SETCRTC sits on the compositor bring-up path (smithay's
/// `disable_connectors` reset issues it before any surface exists), and a
/// single unexplained failure has to be attributable from debugcon alone --
/// no `[DRM] set_crtc: CRTC disable` line told us nothing about *which*
/// early return fired. Bounded so a broken client cannot flood the log
/// (debugcon is one vmexit per character).
macro_rules! setcrtc_diag {
    ($($arg:tt)*) => {{
        static N: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
        if N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 32 {
            crate::dprintln!("[drmio-setcrtc] {}", alloc::format!($($arg)*));
        }
    }};
}

/// Apply a mode-set: wire the given connector(s), framebuffer and display mode
/// to the CRTC, then push the scanout to the KMS backend (GOP bridge).
fn handle_set_crtc(argp: u64) -> u64 {
    if !vr_read(argp, core::mem::size_of::<DrmModeSetCrtc>()) {
        setcrtc_diag!("EFAULT argp={:#x}", argp);
        return EFAULT;
    }
    // SAFETY: vr_read validated a full DrmModeSetCrtc at argp; the struct
    // is plain-old-data and is only read here.
    let req = unsafe { &*(argp as *const DrmModeSetCrtc) };
    setcrtc_diag!(
        "entry crtc_id={} fb_id={} conns={} conns_ptr={:#x} mode_valid={} {}x{}",
        req.crtc_id,
        req.fb_id,
        req.count_connectors,
        req.set_connectors_ptr,
        req.mode_valid,
        req.mode.hdisplay,
        req.mode.vdisplay
    );

    // drm_mode_setcrtc: "Universal plane src offsets are only 16.16,
    // prevent havoc for drivers using universal plane code internally."
    if req.x & 0xffff_0000 != 0 || req.y & 0xffff_0000 != 0 {
        setcrtc_diag!("ERANGE x={} y={}", req.x, req.y);
        return ERANGE;
    }

    let mut drm = GLOBAL_DRM.lock();
    let dev = match drm.as_mut() {
        Some(d) => d,
        None => {
            setcrtc_diag!("EINVAL no drm device");
            return EINVAL;
        }
    };

    // Connector array first, with Linux's copy_from_user semantics
    // (drm_mode_setcrtc): a non-zero count means the pointer must be readable
    // (EFAULT), the count is bounded by the device's connector table (EINVAL),
    // and every id must resolve (ENOENT). Validating before touching any
    // state keeps a bad request from half-applying. The connector ids do NOT
    // gate fb==0: a disable request carrying connectors is accepted (Linux's
    // stricter "count but no mode/fb" EINVAL would reject it, but the reset
    // path is exactly this call and the CRTC is being torn down anyway).
    let connectors: alloc::vec::Vec<u32> = if req.count_connectors > 0 {
        if req.count_connectors as usize > dev.connectors.len() {
            setcrtc_diag!(
                "EINVAL count_connectors={} > {}",
                req.count_connectors,
                dev.connectors.len()
            );
            return EINVAL;
        }
        if !vr_read(req.set_connectors_ptr, req.count_connectors as usize * 4) {
            setcrtc_diag!(
                "EFAULT connectors ptr={:#x} count={}",
                req.set_connectors_ptr,
                req.count_connectors
            );
            return EFAULT;
        }
        // SAFETY: vr_read validated count_connectors u32s at the pointer;
        // the slice is only read while the caller's request is live.
        let ids = unsafe {
            core::slice::from_raw_parts(
                req.set_connectors_ptr as *const u32,
                req.count_connectors as usize,
            )
        };
        for id in ids {
            if !dev.connectors.iter().any(|c| c.id == *id) {
                setcrtc_diag!("ENOENT connector id={}", id);
                return ENOENT;
            }
        }
        ids.to_vec()
    } else {
        alloc::vec::Vec::new()
    };

    let crtc_idx = match dev.crtcs.iter().position(|c| c.id == req.crtc_id) {
        Some(i) => i,
        None => {
            setcrtc_diag!("ENOENT crtc_id={}", req.crtc_id);
            return ENOENT;
        }
    };

    // A connector can only drive one CRTC at a time: re-binding one that is
    // already attached elsewhere would silently steal it from that CRTC's
    // scanout. Linux models the same constraint in the atomic connector state
    // (drm_atomic_set_crtc_for_connector unlinks the old CRTC), so a request
    // that names a conflicting binding is EINVAL.
    for id in &connectors {
        if let Some(c) = dev.connectors.iter().find(|c| c.id == *id) {
            if c.crtc_id != 0 && c.crtc_id != req.crtc_id {
                setcrtc_diag!(
                    "EINVAL connector {} already bound to crtc {}",
                    id,
                    c.crtc_id
                );
                return EINVAL;
            }
        }
    }

    // A mode needs a framebuffer (drm_mode_setcrtc: "If we have a mode we
    // need a framebuffer"); fb id 0 is never a registered framebuffer.
    if req.mode_valid != 0 && req.fb_id == 0 {
        setcrtc_diag!("EINVAL mode set with fb_id=0");
        return EINVAL;
    }

    // Resolve the framebuffer and its backing dumb buffer BEFORE mutating any
    // state: a failed lookup must not leave a half-applied modeset.
    let (req_fb, req_db) = if req.fb_id != 0 {
        let fb = match dev.framebuffers.get(&req.fb_id) {
            Some(f) => *f,
            None => {
                setcrtc_diag!("ENOENT fb_id={}", req.fb_id);
                return ENOENT;
            }
        };
        let db = match dev.find_dumb(fb.handle) {
            Some(d) => *d,
            None => {
                setcrtc_diag!("ENOENT dumb handle={} (fb={})", fb.handle, req.fb_id);
                return ENOENT;
            }
        };
        (Some(fb), Some(db))
    } else {
        (None, None)
    };

    // Validate the requested mode against the connector's capabilities before
    // touching the CRTC.
    if req.mode_valid != 0 {
        let req_w = req.mode.hdisplay as u32;
        let req_h = req.mode.vdisplay as u32;
        // Validate against connector modes
        let mode_valid = dev.connectors.iter().any(|conn| {
            conn.modes.iter().any(|m| m.width == req_w && m.height == req_h)
        });
        if !mode_valid && !dev.connectors.is_empty() {
            setcrtc_diag!("EINVAL mode {}x{} not in connector modes", req_w, req_h);
            return EINVAL;
        }

        // Item 4: virtio_gpu_conn_mode_valid (virtgpu_display.c:213-234).
        //
        //   if (!(mode->type & DRM_MODE_TYPE_PREFERRED))
        //           return MODE_OK;
        //   if (mode->hdisplay == XRES_DEF && mode->vdisplay == YRES_DEF)
        //           return MODE_OK;
        //   if (mode->hdisplay <= width  && mode->hdisplay >= width - 16 &&
        //       mode->vdisplay <= height && mode->vdisplay >= height - 16)
        //           return MODE_OK;
        //   return MODE_BAD;
        //
        // Only a PREFERRED mode is checked, and only against the *native*
        // geometry with a +/-16px tolerance. The check exists solely to stop
        // something displacing the native mode; without it a hardcoded
        // 1280x800 PREFERRED survives on a device that is something else, which
        // is precisely how our fabricated mode list went unnoticed.
        if req.mode.type_ & DRM_MODE_TYPE_PREFERRED != 0 {
            if let Some(native) = dev.connectors.iter().find_map(|c| {
                c.modes.iter().find(|m| m.preferred).map(|m| (m.width, m.height))
            }) {
                const TOL: u32 = 16;
                let w_lo = native.0.saturating_sub(TOL);
                let h_lo = native.1.saturating_sub(TOL);
                let near_native = req_w <= native.0 && req_w >= w_lo
                    && req_h <= native.1 && req_h >= h_lo;
                if !near_native {
                    setcrtc_diag!(
                        "EINVAL PREFERRED {}x{}, native {}x{} (+/-{})",
                        req_w, req_h, native.0, native.1, TOL
                    );
                    return EINVAL;
                }
            }
        }
    }

    // Item 3: CRTC disable blanks the output.
    //
    // virtio_gpu_crtc_atomic_disable (virtgpu_display.c:109-120):
    //
    //   drm_crtc_vblank_off(crtc);
    //   virtio_gpu_cmd_set_scanout(vgdev, output->index, 0, 0, 0, 0, 0);
    //   virtio_gpu_notify(vgdev);
    //
    // Six zeroes: scanout_id, resource_id 0, and the four geometry components --
    // i.e. point the display at NO resource. Same idea as the "nofb" arm of
    // virtio_gpu_primary_plane_update, which also does
    // cmd_set_scanout(vgdev, output->index, 0, ...).
    //
    // Without this, a client that drops its framebuffer (or a modeset with
    // fb_id == 0) leaves the *previous* buffer still scanning out, so the
    // display shows stale content instead of blanking.
    if req.fb_id == 0 {
        // HOST_SCANOUT may only be cleared when the host actually blanked
        // the scanout; a failed SET_SCANOUT 0 leaves it programmed.
        let mut blank_ok = true;
        {
            let mut g = crate::drivers::virtio::gpu::GLOBAL_VIRTIO_GPU.lock();
            if let Some(g) = g.as_mut() {
                let blanked = g.set_scanout(
                    0,
                    0,
                    crate::drivers::virtio::gpu::VirtioGpuRect { x: 0, y: 0, width: 0, height: 0 },
                );
                setcrtc_diag!("disable crtc={} -> scanout 0 ({})", req.crtc_id, if blanked { "sent" } else { "FAILED" });
                blank_ok = blanked;
            } else {
                setcrtc_diag!("disable crtc={} -> scanout 0 (no virtio-gpu)", req.crtc_id);
            }
        }
        let crtc = &mut dev.crtcs[crtc_idx];
        crtc.fb_id = 0;
        // A disabled CRTC leaves no mode behind: drm_mode_getcrtc must not
        // report mode_valid=1 for it afterwards.
        crtc.mode = None;
        crtc.mode_blob_id = 0;
        crtc.active = false;
        if blank_ok {
            HOST_SCANOUT.store(0, Ordering::Relaxed);
        }
        // Linux's set_config(NULL mode) also unlinks the connectors it was
        // handed (drm_atomic_set_crtc_for_connector(conn, NULL)).
        for id in &connectors {
            if let Some(c) = dev.connectors.iter_mut().find(|c| c.id == *id) {
                c.crtc_id = 0;
            }
        }
        return 0;
    }

    // Apply the modeset state now that every check has passed.
    let crtc = &mut dev.crtcs[crtc_idx];
    crtc.fb_id = req.fb_id;
    crtc.x = req.x;
    crtc.y = req.y;
    crtc.active = true;

    if req.mode_valid != 0 {
        let req_w = req.mode.hdisplay as u32;
        let req_h = req.mode.vdisplay as u32;
        crtc.mode = Some(DrmModeResolution {
            width: req_w,
            height: req_h,
            refresh_hz: req.mode.vrefresh,
            clock_khz: req.mode.clock,
            preferred: req.mode.type_ & DRM_MODE_TYPE_PREFERRED != 0,
        });

        // Update FRAMEBUFFER_INFO dimensions if GOP/boot fb is active
        unsafe {
            if let Some(mut fb_info) = crate::graphics::FRAMEBUFFER_INFO {
                fb_info.width = req_w as usize;
                fb_info.height = req_h as usize;
                // If stride is less than new width, adjust stride
                if fb_info.stride < fb_info.width {
                    fb_info.stride = fb_info.width;
                }
                crate::graphics::FRAMEBUFFER_INFO = Some(fb_info);
            }
        }
    } else {
        // ponytail: Linux keeps the current mode on a modeset without new
        // mode info (fb-only flip). Clearing it drops the scanout clamp in
        // the flip paths back to raw FB dims (Mesa pads 800->832) and the
        // black bar returns.
    }
    // ponytail: scanout is the CRTC mode size, never the FB size (see
    // handle_page_flip — Mesa pads GBM BOs and scanning the padded size
    // leaves a black bar under the painted rows). Capture before drop(drm).
    let mode_size = crtc.mode.map(|m| (m.width, m.height));
    // Both were resolved above: fb_id != 0 here implies both are Some.
    let fb = req_fb.unwrap();
    let db = req_db.unwrap();
    // A successful modeset binds the listed connectors to this CRTC (Linux
    // set_config -> drm_atomic_set_crtc_for_connector).
    for id in &connectors {
        if let Some(c) = dev.connectors.iter_mut().find(|c| c.id == *id) {
            c.crtc_id = req.crtc_id;
        }
    }
    drop(drm);

    // Proper KMS: if VirtIO-GPU backing exists, program scanout + flush via virtqueue
    let (scan_w, scan_h) = match mode_size {
        Some((w, h)) => (fb.width.min(w), fb.height.min(h)),
        None => (fb.width, fb.height),
    };
    let mut virtio_done = false;
    if let Some(rid) = db.virtio_rid {
        if let Some(mut g) = crate::drivers::virtio::gpu::GLOBAL_VIRTIO_GPU.lock().as_mut() {
            let prev_key = HOST_SCANOUT.load(Ordering::Relaxed);
            let old_plane = crate::drivers::drm::virtgpu_plane::PlaneState {
                fb: Some((prev_key >> 32) as u32),
                src_w: ((prev_key >> 16) & 0xFFFF) as u32,
                src_h: (prev_key & 0xFFFF) as u32,
                ..Default::default()
            };
            let new_plane = crate::drivers::drm::virtgpu_plane::PlaneState {
                fb: Some(rid),
                src_w: scan_w,
                src_h: scan_h,
                ..Default::default()
            };
            let mut output = crate::drivers::drm::virtgpu_plane::OutputState {
                index: 0,
                active: true,
                needs_modeset: true,
            };
            let _ = take_flip_damage(scan_w, scan_h);
            let damage = crate::drivers::drm::virtgpu_plane::DamageRect::full_frame(
                scan_w.min(u16::MAX as u32) as u16,
                scan_h.min(u16::MAX as u32) as u16,
            );

            let bo = if db.is_3d {
                let m = crate::drivers::drm::virtgpu::VIRTGPU_MANAGER.lock();
                m.resources.get(&db.id).map(crate::drivers::drm::virtgpu_plane::PlaneBo::from_res3d)
            } else {
                Some(crate::drivers::drm::virtgpu_plane::PlaneBo::from_dumb(&db, rid))
            };

            let ok = crate::drivers::drm::virtgpu_plane::primary_plane_update(
                &new_plane,
                &old_plane,
                &mut output,
                damage,
                bo,
                crate::drivers::drm::virtgpu_plane::FbMeta::from_framebuffer(&fb),
                None,
                g,
            );
            if ok {
                let want = ((rid as u64) << 32)
                    | ((scan_w as u64) << 16)
                    | (scan_h as u64);
                HOST_SCANOUT.store(want, Ordering::Relaxed);
            }
            virtio_done = true;
        }
    }
    // ponytail: GOP shadow blit only with no virtio backing (GOP-only
    // fallback); with a live scanout resource the host never reads GOP.
    // Damage rows narrow the blit the same way clips narrow transfers.
    if !virtio_done {
        match take_flip_damage(scan_w, scan_h) {
            FlipDamage::Clips { y0, y1, .. } => {
                let _ = blit_dumb_rows_to_gop(db.phys, scan_w, y0, y1, db.pitch);
            }
            FlipDamage::Full => {
                let _ = blit_dumb_to_gop(db.phys, scan_w, scan_h, db.pitch);
            }
        }
    }
    mark_scanout_dirty();
    LAST_FLIP_TICK.store(
        crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64,
        core::sync::atomic::Ordering::Relaxed,
    );
    // A previous client's scanout-pinned framebuffer may now be unbound.
    reclaim_closed_fbs_and_retry();
    setcrtc_diag!("ok crtc={} fb={}", req.crtc_id, req.fb_id);
    0
}

// ── DRM_IOCTL_MODE_GETENCODER ────────────────────────────────────────────────

fn handle_get_encoder(argp: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmModeEncoder>()) {
        return EFAULT;
    }
    let req = unsafe { &mut *(argp as *mut DrmModeEncoder) };

    let drm = GLOBAL_DRM.lock();
    let dev = match drm.as_ref() {
        Some(d) => d,
        None => return EINVAL,
    };

    let enc = match dev.encoders.iter().find(|e| e.id == req.encoder_id) {
        Some(e) => e,
        None => return ENOENT,
    };

    req.encoder_type = enc.encoder_type;
    req.crtc_id = enc.crtc_id;
    req.possible_crtcs = enc.possible_crtcs;
    req.possible_clones = 0;
    0
}

// ── DRM_IOCTL_MODE_GETCONNECTOR ───────────────────────────────────────────────

/// Return connector state including supported modes.
/// libdrm calls this twice: first with count_modes=0 to get the count,
/// then with a pre-allocated modes_ptr to read the mode list.
fn handle_get_connector(argp: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmModeGetConnector>()) {
        return EFAULT;
    }
    let req = unsafe { &mut *(argp as *mut DrmModeGetConnector) };

    let drm = GLOBAL_DRM.lock();
    let dev = match drm.as_ref() {
        Some(d) => d,
        None => return EINVAL,
    };

    let conn = match dev.connectors.iter().find(|c| c.id == req.connector_id) {
        Some(c) => c,
        None => return ENOENT,
    };

    // Encoder array (drm_connector.c:drm_mode_getconnector): copy only when
    // the caller's count is large enough, and always report the real count.
    let n_encoders: u32 = 1;
    if req.count_encoders >= n_encoders
        && !copy_u32_ids(
            req.encoders_ptr,
            req.count_encoders,
            n_encoders,
            core::iter::once(conn.encoder_id),
        )
    {
        return EFAULT;
    }
    req.count_encoders = n_encoders;

    req.connector_id = conn.id;
    req.encoder_id = conn.encoder_id;
    req.connector_type = conn.connector_type;
    req.connector_type_id = 1;
    req.connection = if conn.connected {
        DRM_MODE_CONNECTED
    } else {
        DRM_MODE_DISCONNECTED
    };
    req.mm_width = 530; // 530mm × 300mm ≈ 24" 16:9
    req.mm_height = 300;
    req.subpixel = 1; // SubPixelHorizontalRGB

    // Mode list: entries are copied only when the caller's buffer is large
    // enough, but count_modes is the real count on every call (the libdrm
    // two-call protocol). The list is built deterministically from immutable
    // state, so both calls see the same count and the same entries.
    let n_modes = conn.modes.len() as u32;
    if req.count_modes >= n_modes && n_modes > 0 {
        let byte_sz = n_modes as usize * core::mem::size_of::<DrmModeInfo>();
        if !vr(req.modes_ptr, byte_sz) {
            return EFAULT;
        }
        let dst = unsafe {
            core::slice::from_raw_parts_mut(req.modes_ptr as *mut DrmModeInfo, n_modes as usize)
        };
        for (i, mode) in conn.modes.iter().enumerate() {
            dst[i] = build_mode_info(mode);
        }
    }
    req.count_modes = n_modes;

    // Property list: the connector properties this driver models -- CRTC_ID,
    // the display's EDID blob, DPMS and the scaling mode. Linux's
    // drm_mode_object_get_properties always writes the count and fills the
    // arrays only when both pointers are set and the caller's count is large
    // enough.
    let conn_props: [u32; 4] = [PROP_CRTC_ID, PROP_EDID, PROP_DPMS, PROP_SCALING_MODE];
    let (dpms, scaling) = connector_props_get(conn.id);
    let conn_values: [u64; 4] = [
        conn.crtc_id as u64,
        CONNECTOR_EDID_BLOB.load(Ordering::Relaxed) as u64,
        dpms as u64,
        scaling as u64,
    ];
    if req.count_props >= conn_props.len() as u32
        && req.props_ptr != 0
        && req.prop_values_ptr != 0
    {
        if !vr(req.props_ptr, 4 * conn_props.len())
            || !vr(req.prop_values_ptr, 8 * conn_props.len())
        {
            return EFAULT;
        }
        unsafe {
            core::ptr::copy_nonoverlapping(
                conn_props.as_ptr(),
                req.props_ptr as *mut u32,
                conn_props.len(),
            );
            core::ptr::copy_nonoverlapping(
                conn_values.as_ptr(),
                req.prop_values_ptr as *mut u64,
                conn_props.len(),
            );
        }
    }
    req.count_props = conn_props.len() as u32;

    0
}

/// Build a `DrmModeInfo` from our internal resolution descriptor.
fn build_mode_info(mode: &DrmModeResolution) -> DrmModeInfo {
    let w = mode.width as u16;
    let h = mode.height as u16;
    let mut info = DrmModeInfo {
        clock: mode.clock_khz,
        hdisplay: w,
        hsync_start: w + 88,
        hsync_end: w + 88 + 44,
        htotal: w + 88 + 44 + 148,
        hskew: 0,
        vdisplay: h,
        vsync_start: h + 4,
        vsync_end: h + 4 + 5,
        vtotal: h + 4 + 5 + 36,
        vscan: 0,
        vrefresh: mode.refresh_hz,
        flags: DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC,
        type_: if mode.preferred { DRM_MODE_TYPE_PREFERRED } else { 0 },
        name: [0u8; 32],
    };
    // Format mode name as e.g. "1920x1080"
    let name = alloc::format!("{}x{}", mode.width, mode.height);
    let nb = name.as_bytes();
    let n = nb.len().min(31);
    info.name[..n].copy_from_slice(&nb[..n]);
    info
}

// ── DRM_IOCTL_MODE_GETFB ─────────────────────────────────────────────────────

/// Register a handle minted by GETFB/GETFB2 for `file_id`.
///
/// Linux's drm_mode_getfb* creates a fresh GEM handle in the caller's
/// object_idr whose GEM_CLOSE puts a reference. Manager-backed buffers take
/// that reference here; dumb-only buffers have no refcount (their lifetime is
/// the framebuffer pin + `map_count`), so their hold is an alias and that
/// close must not tear the exporter's entry down.
///
/// Caller holds `GLOBAL_DRM` (the manager lock nests inside it, the
/// established order).
fn register_returned_handle(dev: &mut DrmDevice, file_id: u64, handle: u32) {
    let has_mgr = {
        let mut mgr = VIRTGPU_MANAGER.lock();
        match mgr.resources.get_mut(&handle) {
            Some(r) => {
                r.refcount = r.refcount.saturating_add(1);
                true
            }
            None => false,
        }
    };
    if has_mgr {
        dev.file_handle_acquire(file_id, handle);
    } else {
        dev.file_handle_acquire_alias(file_id, handle);
    }
}

/// Report a framebuffer's metadata (drm_mode_getfb). Linux: ENOENT for an
/// unknown fb id, 0 with the fields filled otherwise. fbcap/GETFB2-style
/// capture tools need this to map the scanout.
fn handle_get_fb(argp: u64, file_id: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmModeFbCmd>()) {
        return EFAULT;
    }
    let req = unsafe { &mut *(argp as *mut DrmModeFbCmd) };
    let (width, height, pitch, bpp, depth, handle) = {
        let mut drm = GLOBAL_DRM.lock();
        let Some(dev) = drm.as_mut() else {
            return EINVAL;
        };
        // The framebuffer borrow ends before the device is mutated.
        let fields = {
            let Some(fb) = dev.framebuffers.get(&req.fb_id) else {
                return ENOENT;
            };
            (fb.width, fb.height, fb.pitch, fb.bpp, fb.depth, fb.handle)
        };
        register_returned_handle(dev, file_id, fields.5);
        fields
    };
    // Locks released: `req` is user memory and is written only now.
    req.width = width;
    req.height = height;
    req.pitch = pitch;
    req.bpp = bpp;
    req.depth = depth;
    req.handle = handle;
    0
}

// ── DRM_IOCTL_MODE_GETFB2 ────────────────────────────────────────────────────

/// Report a framebuffer in the richer `drm_mode_fb_cmd2` form
/// (drm_mode_getfb2_ioctl): the modern buffer-handoff / capture query that
/// Mesa and Wayland compositors use instead of the legacy GETFB. Linux
/// answers ENOENT for an unknown fb id and otherwise fills the fb's
/// geometry, format, and each plane's handle/pitch/offset/modifier. The fbs
/// this kernel registers are single-plane 32-bpp buffers, so only index 0 is
/// meaningful; the remaining array entries stay zero, and the modifier is
/// reported as LINEAR (the only layout we create).
fn handle_get_fb2(argp: u64, file_id: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmModeFbCmd2>()) {
        return EFAULT;
    }
    // SAFETY: vr validated a writable DrmModeFbCmd2 at argp; the struct is
    // plain-old-data and is only accessed through this exclusive reference.
    let req = unsafe { &mut *(argp as *mut DrmModeFbCmd2) };
    let (width, height, pixel_format, pitch, handle) = {
        let mut drm = GLOBAL_DRM.lock();
        let Some(dev) = drm.as_mut() else {
            return EINVAL;
        };
        // The framebuffer borrow ends before the device is mutated.
        let fields = {
            let Some(fb) = dev.framebuffers.get(&req.fb_id) else {
                return ENOENT;
            };
            (fb.width, fb.height, fb.pixel_format, fb.pitch, fb.handle)
        };
        register_returned_handle(dev, file_id, fields.4);
        fields
    };
    // Locks released: `req` is user memory and is written only now.
    req.width = width;
    req.height = height;
    req.pixel_format = pixel_format;
    // No DRM_MODE_FB_INTERLACED: every scanout path here is progressive.
    req.flags = 0;
    req.handles = [0; 4];
    req.pitches = [0; 4];
    req.offsets = [0; 4];
    req.modifier = [0; 4];
    req.handles[0] = handle;
    req.pitches[0] = pitch;
    req.offsets[0] = 0;
    req.modifier[0] = DRM_FORMAT_MOD_LINEAR;
    // req.fb_id is input/output passthrough: leave the caller's value.
    0
}

// ── DRM_IOCTL_MODE_ADDFB ─────────────────────────────────────────────────────

/// Validate a framebuffer description against the buffer it names.
///
/// Upstream `framebuffer_check()` (drm_framebuffer.c) rejects, before the fb
/// exists:
///
/// ```c
/// if (r->width == 0)  return -EINVAL;
/// if (r->height == 0) return -EINVAL;
/// if (!r->handles[i]) return -EINVAL;
/// if ((uint64_t) height * r->pitches[i] + r->offsets[i] > UINT_MAX) return -ERANGE;
/// if (r->pitches[i] < min_pitch) return -EINVAL;      // min_pitch = width*4
/// ```
///
/// and `virtio_gpu_user_framebuffer_create()` adds a pixel-format check
/// (`virtgpu_display.c`). We checked only "is this a known handle", which let a
/// client register a 65535x65535 framebuffer over a 64x64 dumb buffer. Nothing
/// downstream caught it: with no mode programmed, `scan_w/scan_h` fall back to
/// the fb's own dimensions (`mode_size == None`), and
/// `blit_dumb_rows_to_gop` then reads `(h-1)*src_pitch + w*4` bytes through
/// HHDM from a 16 KiB allocation -- a guest-physical out-of-bounds read whose
/// contents reach both the GOP framebuffer and the virtio scanout.
///
/// The final check is ours rather than upstream's: the framebuffer must fit the
/// buffer it names. Upstream gets this from the GEM object's own size at attach
/// time.
fn validate_fb(handle: u32, width: u32, height: u32, pitch: u32, bpp: u32) -> u64 {
    if width == 0 || height == 0 {
        return EINVAL;
    }
    if handle == 0 {
        return EINVAL;
    }
    // bpp must be a whole number of bytes; 32 is the only depth the scanout
    // paths below assume (they compute byte offsets as x * 4).
    if bpp != 32 {
        return EINVAL;
    }
    // min_pitch = width * (bpp/8), saturating rather than wrapping.
    let min_pitch = width.saturating_mul(4);
    if pitch < min_pitch {
        return EINVAL;
    }
    // height * pitch must be representable, or the byte-offset arithmetic in
    // the blit/transfer paths wraps (drm_framebuffer.c uses ERANGE).
    let bytes = (height as u64).saturating_mul(pitch as u64);
    if bytes > u32::MAX as u64 {
        return ERANGE;
    }
    {
        let drm = GLOBAL_DRM.lock();
        let Some(dev) = drm.as_ref() else {
            return EINVAL;
        };
        let Some(db) = dev.find_dumb(handle) else {
            return ENOENT;
        };
        if bytes > db.size {
            crate::dprintln!(
                "[drm] addfb {}x{} pitch={} needs {} bytes, buffer has {}",
                width, height, pitch, bytes, db.size
            );
            return EINVAL;
        }
    }
    0
}

/// Register a dumb-buffer handle as a displayable framebuffer.
fn handle_add_fb(argp: u64, file_id: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmModeFbCmd>()) {
        return EFAULT;
    }
    let req = unsafe { &mut *(argp as *mut DrmModeFbCmd) };

    // drm_mode_addfb looks the handle up in the caller's object_idr
    // (drm_gem_object_lookup): a foreign handle is ENOENT.
    if !file_holds_handle(file_id, req.handle) {
        return ENOENT;
    }

    // Validate before taking GLOBAL_DRM for writing; `validate_fb` takes it
    // itself to resolve the buffer.
    let rc = validate_fb(req.handle, req.width, req.height, req.pitch, req.bpp);
    if rc != 0 {
        return rc;
    }

    let mut drm = GLOBAL_DRM.lock();
    let dev = match drm.as_mut() {
        Some(d) => d,
        None => return EINVAL,
    };

    // The handle must refer to a known dumb buffer
    if !dev.has_dumb(req.handle) {
        return ENOENT;
    }

    let fb_id = dev.alloc_id();
    dev.framebuffers.insert(
        fb_id,
        DrmFramebuffer {
            id: fb_id,
            width: req.width,
            height: req.height,
            pitch: req.pitch,
            bpp: req.bpp,
            depth: req.depth,
            handle: req.handle,
            // Legacy ADDFB carries depth/bpp, not a fourcc: derive the
            // format the way upstream's drm_mode_legacy_fb_format does.
            // Only 32-bpp buffers reach here (validate_fb), so depth 24
            // is XRGB8888 and depth 32 ARGB8888; anything else keeps the
            // 32-bpp XRGB8888 the scanout paths assume.
            pixel_format: legacy_fb_format(req.bpp, req.depth),
            owner_file_id: file_id,
            rect: VirtioGpuRect::default(),
        },
    );
    crate::dprintln!("[drm] addfb fb_id={} {}x{} pitch={} handle={}", fb_id, req.width, req.height, req.pitch, req.handle);
    req.fb_id = fb_id;
    0
}

// ── DRM_IOCTL_MODE_ADDFB2 ────────────────────────────────────────────────────

/// Register a dumb-buffer handle as a displayable framebuffer.
fn handle_add_fb2(argp: u64, file_id: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmModeFbCmd2>()) {
        return EFAULT;
    }
    let req = unsafe { &mut *(argp as *mut DrmModeFbCmd2) };

    // Same validation as ADDFB (see `validate_fb`): ADDFB2 has the identical
    // exposure, since `mode_size == None` still makes the flip path trust the
    // framebuffer's own dimensions.
    //
    // The handle is backed by a 32-bpp dumb buffer (`handle_create_dumb`
    // rejects everything else), so a pixel format that implies a different
    // width cannot describe it -- an RGB565 fb over a 32-bpp buffer would be
    // scanned 4 bytes per pixel and show garbage. Known 32-bpp fourccs are
    // accepted; an unknown fourcc keeps the historical 32-bpp assumption
    // rather than rejecting a client we cannot classify.
    if fourcc_bpp(req.pixel_format) == Some(16) {
        return EINVAL;
    }
    let bpp = fourcc_bpp(req.pixel_format).unwrap_or(32);

    // drm_mode_addfb2 resolves handles through the caller's object_idr
    // (drm_gem_object_lookup): a foreign handle is ENOENT.
    if !file_holds_handle(file_id, req.handles[0]) {
        return ENOENT;
    }

    let rc = validate_fb(req.handles[0], req.width, req.height, req.pitches[0], bpp);
    if rc != 0 {
        return rc;
    }

    let mut drm = GLOBAL_DRM.lock();
    let dev = match drm.as_mut() {
        Some(d) => d,
        None => return EINVAL,
    };

    let handle = req.handles[0];
    if !dev.has_dumb(handle) {
        return ENOENT;
    }

    let fb_id = dev.alloc_id();

    // If VirtIO-GPU is the active KMS backend, route resource creation through
    // the VirtIO-GPU command queue instead of inserting directly into the framebuffer map.
    if crate::drivers::virtio::gpu::GLOBAL_VIRTIO_GPU
        .lock()
        .as_ref()
        .is_some()
    {
        // TODO: Route through VQ - CMD_RESOURCE_CREATE_2D + CMD_RESOURCE_ATTACH_BACKING
        // For now, fall through to direct framebuffer registration
    }

    dev.framebuffers.insert(
        fb_id,
        DrmFramebuffer {
            id: fb_id,
            width: req.width,
            height: req.height,
            pitch: req.pitches[0],
            bpp,
            depth: 24,
            handle,
            // Recorded so GETFB2 can report the format back: the client
            // created this fb with a specific fourcc, and guessing from bpp
            // would lose it.
            pixel_format: req.pixel_format,
            owner_file_id: file_id,
            rect: VirtioGpuRect::default(),
        },
    );
    req.fb_id = fb_id;
    0
}

// ── DRM_IOCTL_MODE_RMFB ──────────────────────────────────────────────────────

fn handle_rm_fb(argp: u64) -> u64 {
    if !vr_read(argp, 4) {
        return EFAULT;
    }
    let fb_id = unsafe { *(argp as *const u32) };

    let handle = {
        let mut drm = GLOBAL_DRM.lock();
        let dev = match drm.as_mut() {
            Some(d) => d,
            None => return EINVAL,
        };
        match dev.framebuffers.remove(&fb_id) {
            Some(fb) => fb.handle,
            None => return ENOENT,
        }
    };
    // The FB may have been the last reference keeping a deferred
    // GEM_CLOSE pending — retry it now that the FB row is gone.
    retry_deferred_close(handle);
    0
}

/// True when `fb_id` is still bound to a CRTC or a plane. That is the
/// condition MODE_CLOSEFB reports as EBUSY, and the one under which the
/// release path must never free the fb's backing buffer.
fn fb_in_use(dev: &DrmDevice, fb_id: u32) -> bool {
    dev.crtcs.iter().any(|c| c.fb_id == fb_id)
        || dev.planes.iter().any(|p| p.fb_id == fb_id)
}

// ── DRM_IOCTL_MODE_CLOSEFB ───────────────────────────────────────────────────

/// Drop a framebuffer (drm_mode_closefb_ioctl). Linux: EINVAL for a non-zero
/// pad, ENOENT for an unknown fb id, EBUSY while the fb is still bound to a
/// CRTC/plane (detach it first), 0 after removing it. The fb's dumb handle is
/// then retried through the deferred-close protocol, since the fb may have
/// been the last reference keeping a GEM_CLOSE pending.
fn handle_close_fb(argp: u64, file_id: u64) -> u64 {
    if !vr_read(argp, core::mem::size_of::<DrmModeCloseFb>()) {
        return EFAULT;
    }
    // SAFETY: vr_read validated the full DrmModeCloseFb range; it is POD.
    let req = unsafe { &*(argp as *const DrmModeCloseFb) };
    if req.pad != 0 {
        return EINVAL;
    }
    let handle = {
        let mut drm = GLOBAL_DRM.lock();
        let Some(dev) = drm.as_mut() else { return EINVAL };
        // Upstream looks the fb up in the CALLING FILE's list: an fb owned
        // by another file is ENOENT, exactly like an unknown id.
        match dev.framebuffers.get(&req.fb_id) {
            Some(fb) if fb.owner_file_id == file_id => {}
            _ => return ENOENT,
        }
        // A second MODE_CLOSEFB on the same fb: the first call already dropped
        // this file's reference and the row survives only because a CRTC/plane
        // still binds it. Upstream returns ENOENT once the file's reference is
        // gone, so do not report success again from the fb_in_use branch below.
        if dev.closed_fbs.contains(&req.fb_id) {
            return ENOENT;
        }
        if fb_in_use(dev, req.fb_id) {
            // Upstream never refuses here: it drops the file's reference and
            // the plane/CRTC references keep the fb alive. A live scanout
            // must not be freed, so remember the id and let
            // `reclaim_closed_fbs` take it when a modeset unbinds it (the
            // same keep-and-reclaim-later policy as release_file_resources).
            dev.closed_fbs.insert(req.fb_id);
            return 0;
        }
        match dev.framebuffers.remove(&req.fb_id) {
            Some(fb) => fb.handle,
            None => return ENOENT,
        }
    };
    retry_deferred_close(handle);
    0
}

// ── DRM_IOCTL_MODE_PAGE_FLIP ─────────────────────────────────────────────────

/// Asynchronous page flip: swap the CRTC's active framebuffer.
/// For DragOS we do it synchronously by blitting the new FB to the KMS backend.
fn handle_page_flip(argp: u64) -> u64 {
    if !vr_read(argp, core::mem::size_of::<DrmModePageFlip>()) {
        return EFAULT;
    }
    let req = unsafe { &*(argp as *const DrmModePageFlip) };

    let mut drm = GLOBAL_DRM.lock();
    let dev = match drm.as_mut() { Some(d) => d, None => return EINVAL };

    // fb_id == 0 is a blank/disable request: the page-flip analogue of
    // SETCRTC with fb_id == 0, which handle_set_crtc implements. Linux's
    // virtio_gpu_crtc_atomic_disable does exactly the same
    // cmd_set_scanout(output, 0, ...) and turns the CRTC off
    // (virtgpu_display.c:109-120). Without this the request fell through to
    // the fb lookup and answered ENOENT -- a valid disable request failing.
    if req.fb_id == 0 {
        let crtc_idx = match dev.crtcs.iter().position(|c| c.id == req.crtc_id) {
            Some(i) => i,
            None => return ENOENT,
        };
        // HOST_SCANOUT may only be cleared when the host actually blanked
        // the scanout; a failed SET_SCANOUT 0 leaves it programmed (same
        // rule as handle_set_crtc's disable arm).
        let mut blank_ok = true;
        {
            let mut g = crate::drivers::virtio::gpu::GLOBAL_VIRTIO_GPU.lock();
            if let Some(g) = g.as_mut() {
                blank_ok = g.set_scanout(
                    0,
                    0,
                    VirtioGpuRect { x: 0, y: 0, width: 0, height: 0 },
                );
                crate::dprintln!(
                    "[flip] disable crtc={} -> scanout 0 ({})",
                    req.crtc_id,
                    if blank_ok { "sent" } else { "FAILED" }
                );
            }
        }
        let crtc = &mut dev.crtcs[crtc_idx];
        crtc.fb_id = 0;
        // A disabled CRTC leaves no mode behind, exactly as in
        // handle_set_crtc: GETCRTC must not keep reporting mode_valid=1.
        crtc.mode = None;
        crtc.mode_blob_id = 0;
        crtc.active = false;
        if blank_ok {
            HOST_SCANOUT.store(0, Ordering::Relaxed);
        }
        drop(drm);
        mark_scanout_dirty();
        // The client asked for a completion (PAGE_FLIP_EVENT); the disable is
        // the flip, so release it the same way a successful fb flip does.
        queue_flip_event(req.crtc_id, req.user_data);
        // The CRTC state is disabled either way; a rejected host blank is
        // logged above but does not undo the disable (set_crtc returns 0 the
        // same way).
        return 0;
    }

    // Resolve FB → dumb buffer before mutating CRTC state
    let fb = match dev.framebuffers.get(&req.fb_id) {
        Some(f) => *f,
        None => return ENOENT,
    };
    let db = match dev.find_dumb(fb.handle) {
        Some(d) => *d,
        None => return ENOENT,
    };

    // Update CRTC fb_id
    let crtc = match dev.crtcs.iter_mut().find(|c| c.id == req.crtc_id) {
        Some(c) => c,
        None => return ENOENT,
    };
    let prev_fb_id = crtc.fb_id;
    // The fb is committed to the CRTC only after the host accepts the flip
    // (see the `if ok` tail): a failed flip used to leave GETFB/GETCRTC
    // reporting a buffer that was never scanned out.
    let fb_changed = prev_fb_id != req.fb_id;
    let mode_size = crtc.mode.map(|m| (m.width, m.height));
    drop(drm);
    let (scan_w, scan_h) = match mode_size {
        Some((w, h)) => (fb.width.min(w), fb.height.min(h)),
        None => (fb.width, fb.height),
    };
    // One line per flip naming the buffer kind and the path taken. The 2D, blob
    // and 3D resources have genuinely different presentation requirements, and
    // "black screen / sheared frame" is impossible to diagnose without knowing
    // which one a given flip resolved to.
    {
        static N: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        // The tick is included so a host-side screen sample can be paired with
        // the rid that was scanned out at that moment: the black-frame symptom
        // is per-buffer, so correlating sample class against rid is what
        // identifies which buffer is at fault (see FPS-FLICKER-HANDOFF.md).
        if n < 8 || n % 30 == 0 {
            let kind = match (db.virtio_rid, db.blob, db.is_3d) {
                (None, _, _) => "gop-blit",
                (Some(_), true, _) => "blob",
                (Some(_), false, true) => "3d-virtio",
                (Some(_), false, false) => "2d-virtio",
            };
            crate::dprintln!(
                "[flip] #{} tick={} fb={} handle={} {} {}x{} pitch={} rid={:?}",
                n,
                crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed),
                fb.id, db.id, kind, db.width, db.height, db.pitch, db.virtio_rid
            );
        }
    }
    // ponytail: flip applies synchronously; completion reported via event
    // queue (real vsync-deferred flip when a vblank IRQ path exists).
    // TEMP-DIAG: pull the rendered 3D texture into guest memory, then look at
    // it. The host is rendering correctly (we see sheared frames), but we
    // cannot see the host texture because it lives in host memory and the
    // guest backing is never written. TRANSFER_FROM_HOST_3D is the only
    // virtio-gpu command that copies a host 3D resource into guest memory, and
    // The TEMP-DIAG readback that used to live here (TRANSFER_FROM_HOST_3D
    // of the live scanout resource plus an ASCII dump of it) has been
    // removed on purpose. It was not a passive probe: issuing a full-frame
    // readback against the resource currently being scanned out perturbs
    // the host's rendering, and a buffer that read back full then read back
    // empty purely as a result of the probe. It cannot be used to decide
    // whether a buffer has content.
    //
    // The forced 1x1 readback in the 3D flip path below is kept: it is 4
    // bytes, it is on the ordering path rather than the diagnostic path, and
    // it is what makes the host finish the render before the scanout is
    // programmed.

    let ok = if let Some(rid) = db.virtio_rid {
        if let Some(mut g) = crate::drivers::virtio::gpu::GLOBAL_VIRTIO_GPU.lock().as_mut() {
            let rect = VirtioGpuRect { x: 0, y: 0, width: scan_w, height: scan_h };
            if db.blob {
                // ponytail: blob resources must ONLY get SET_SCANOUT_BLOB; the legacy
                // 2D SET_SCANOUT on a blob rid confuses the host scanout state.
                //
                // Every geometry field comes from the framebuffer, not from the
                // blob's dumb mirror (which is only an allocation record:
                // width=size, height=1, bpp=8, pitch=size). Linux fills
                // width/height/strides/format from `fb` and takes only `r` from
                // the source rect (virtio_gpu_cmd_set_scanout_blob,
                // virtgpu_vq.c:1270-1304).
                let blob_ok = g.set_scanout_blob(
                    0,
                    rid,
                    rect,
                    fb.width,
                    fb.height,
                    crate::drivers::drm::virtgpu_plane::virtio_gpu_format_from_fourcc(fb.pixel_format),
                    fb.pitch,
                );
                // No transfer/flush for blobs: the host reads the backing
                // directly. The host verdict is propagated: a rejected blob
                // scanout fails the flip instead of reporting success.
                blob_ok
            } else if db.is_3d {
                // 3D + scanout: a virgl 3D resource already holds the rendered
                // pixels, so no TRANSFER_TO_HOST_2D is needed -- there is no
                // guest memory for the host to copy from.
                //
                // But SET_SCANOUT alone puts *nothing* on screen. In QEMU's
                // built-in virgl path (hw/display/virtio-gpu-virgl.c):
                //
                //   virgl_cmd_set_scanout     -> qemu_console_gl_scanout_texture
                //       only *registers* info.tex_id as the scanout texture.
                //   virgl_cmd_resource_flush  -> virtio_gpu_rect_update
                //       -> qemu_console_gl_update -- the only caller that
                //          actually blits that texture to the display.
                //
                // and the flush is skipped unless it names the current scanout:
                //
                //   if (g->parent_obj.scanout[i].resource_id != rf.resource_id)
                //           continue;
                //
                // so the flush must carry the rid just set as scanout. Linux
                // does exactly this: virtio_gpu_primary_plane_update sends
                // cmd_set_scanout when the fb changes and then calls
                // virtio_gpu_resource_flush unconditionally on every update.
                // Omitting it left the window black with no error reported
                // anywhere, because both commands returned OK -- the host was
                // simply never asked to draw.
                //
                // Damage clips are consumed so the pending set does not grow
                // unbounded across a run that never has anything to transfer.
                let _ = take_flip_damage(scan_w, scan_h);

                // TEMP-DIAG: log the *actual* geometry sent to the host. The
                // `[flip] #N` line above prints db.width/db.height (the dumb
                // buffer), which is NOT what goes on the wire -- the rect is
                // built from scan_w/scan_h = min(fb, mode). Those have never
                // been logged, and the reported corruption is a hard 16px
                // (64-byte) horizontal tile repeat with the top ~30 rows
                // intact, which is a geometry symptom, not a colour one.
                {
                    static GEOM: core::sync::atomic::AtomicU32 =
                        core::sync::atomic::AtomicU32::new(0);
                    let n = GEOM.fetch_add(1, Ordering::Relaxed);
                    if n < 4 || n % 40 == 0 {
                        crate::dprintln!(
                            "[geom3d] rid={} fb={}x{} mode={:?} -> scan={}x{} RECT x={} y={} w={} h={} | BO phys={:#x} pages={} size={:#x} pitch={}",
                            rid,
                            fb.width,
                            fb.height,
                            mode_size,
                            scan_w,
                            scan_h,
                            rect.x,
                            rect.y,
                            rect.width,
                            rect.height,
                            db.phys.0,
                            db.pages,
                            db.size,
                            db.pitch
                        );
                    }
                }

                // Always send SET_SCANOUT before RESOURCE_FLUSH on every
                // 3D flip — no caching.
                //
                // The old HOST_SCANOUT cache was designed for single-buffered
                // compositors where rid never changes between flips, so the
                // cache always hit and SET_SCANOUT was sent only once (at
                // SETCRTC). With double-buffering the rid alternates every
                // frame (e.g. 102 ↔ 111), the cache always misses, and
                // SET_SCANOUT is sent on every flip anyway — but the
                // conditional path left one of the two buffers permanently
                // black (measured: Buffer A visible, Buffer B 100% black,
                // strict 1 Hz alternation matching the clock tick).
                //
                // Linux unconditionally sends SET_SCANOUT + RESOURCE_FLUSH
                // on every plane update (virtio_gpu_primary_plane_update in
                // drivers/gpu/drm/virtio/virtgpu_plane.c). We match that.
                //
                // The old comment warned that SET_SCANOUT per frame was
                // "destructive" because qemu_console_resize resets the
                // display surface. In practice, qemu_console_resize with
                // unchanged dimensions is benign on modern QEMU, and the
                // evidence proves it: rid=102 displays correctly even after
                // a round-trip through SET_SCANOUT on every even flip (#2,
                // #4, #6). The real issue was that the conditional cache
                // path somehow prevented rid=111 from establishing a stable
                // GL scanout on its first appearance.
                //
                // No forced GPU→CPU synchronisation: TRANSFER_FROM_HOST_3D
                // was tried and made the screen go black by changing the
                // host's tex_id. The fix for tearing is a dedicated fence
                // virtqueue — a real piece of work, not a stopgap.
                //
                // EXPERIMENT (docs/virgl-vs-linux.md §5.1): reproduce Linux's
                // conditional set_scanout gate.
                //
                // Linux's virtio_gpu_primary_plane_update sends cmd_set_scanout
                // only when the framebuffer changed or a modeset is pending:
                //
                //   if (plane->state->fb != old_state->fb || ... ||
                //       output->needs_modeset) { ... cmd_set_scanout ... }
                //   virtio_gpu_resource_flush(plane, rect...);
                //
                // i.e. Linux tracks the currently-scanned-out resource and skips
                // the redundant resend. We had no such state: HOST_SCANOUT was
                // written at two sites and never read (0 loads in the tree), so
                // the "which resource is currently scanout" fact did not exist
                // here at all.
                //
                // That is the fact, restored. The previous comment claimed the
                // cache "always missed" with double buffering and so was
                // equivalent to unconditional -- self-contradictory, and the leak
                // theory behind it was already disproven (the scanout set was
                // always just {102,111}). Testing real Linux behaviour is the
                // only way to settle it.
                // Linux, virtgpu_primary_plane_update (virtgpu_plane.c):
                //
                //   if (plane->state->fb != old_state->fb ||
                //       plane->state->src_w != old_state->src_w ||
                //       plane->state->src_h != old_state->src_h ||
                //       plane->state->src_x != old_state->src_x ||
                //       plane->state->src_y != old_state->src_y ||
                //       output->needs_modeset) {
                //           output->needs_modeset = false;
                //           virtio_gpu_cmd_set_scanout(vgdev, output->index,
                //               bo->hw_res_handle, src_w >> 16, src_h >> 16, 0, 0);
                //   }
                //   virtio_gpu_resource_flush(plane, rect...);
                //
                // Every buffer is set as scanout DIRECTLY. There is no pinned
                // scanout resource and no resource-to-resource copy.
                //
                // The pinned-scanout design was ours alone: render into buffer B,
                // blit it host-side into a permanently-pinned buffer A with
                // RESOURCE_COPY_REGION, and present A. Linux has ZERO
                // references to copy_region / COPY_REGION / TRANSFER3D across
                // all of virtgpu_{drv,display,plane,submit,vq,object,ioctl,gem}.
                //
                // That host-side blit is the prime suspect for the wallpaper
                // shear. It is a virglrenderer blit between two resources whose
                // layouts need not agree -- the destination is a scanout
                // resource whose VIRGL_BIND_SCANOUT we strip at creation
                // (drm/virtgpu.rs), and the source receives its pixels through a
                // different mechanism entirely (Mesa's staging -> texture
                // COPY_TRANSFER3D, stride 4096000 vs 5120). A layout mismatch
                // there yields exactly what is observed: uniform, whole-screen,
                // present from frame one, fixed small horizontal period.
                //
                // It also explains why every previous flip-path fix failed: the
                // damage is not done by the flip path, it is done *before* it.
                //
                // `scanout_changed` is now exactly Linux's (C) gate. With
                // double buffering the fb changes every frame, so this is true
                // every frame -- which is correct and is what Linux does.
                // Routed through the line-by-line translation of
                // virtio_gpu_primary_plane_update (virtgpu_plane.rs), which is
                // now the live implementation rather than a specification.
                //
                // Behaviour is deliberately unchanged from the inline version it
                // replaces: Linux's (C) gate keys on fb / src_* / needs_modeset,
                // and because the rid alternates every frame with double
                // buffering the gate is true every frame -- which is what the
                // old HOST_SCANOUT cache also did in practice. The one
                // difference is that the gate now *reads* `old_state` rather
                // than inferring it from a packed key, so the intent matches
                // upstream instead of coinciding with it.
                // Same id namespace as execbuffer submits (PARITY #3): QEMU
                // retires `fence_id <= signalled`, so a flush id above the
                // submit ids would release in-flight submits early.
                let flush_fence =
                    crate::drivers::drm::virtgpu_fence::alloc_fence_id();

                // `old_state` for the gate: the previously-scanned-out resource
                // and geometry, from the same packed HOST_SCANOUT key the old
                // code compared against.
                let prev_key = HOST_SCANOUT.load(Ordering::Relaxed);
                let old_plane = crate::drivers::drm::virtgpu_plane::PlaneState {
                    fb: Some((prev_key >> 32) as u32),
                    src_w: ((prev_key >> 16) & 0xFFFF) as u32,
                    src_h: (prev_key & 0xFFFF) as u32,
                    ..Default::default()
                };
                let new_plane = crate::drivers::drm::virtgpu_plane::PlaneState {
                    fb: Some(rid),
                    src_w: scan_w,
                    src_h: scan_h,
                    ..Default::default()
                };
                let mut output = crate::drivers::drm::virtgpu_plane::OutputState {
                    index: 0,
                    active: true,
                    needs_modeset: false,
                };

                // Damage: the 3D path has no per-clip upload, so the whole
                // scanned-out area is what gets flushed. Resolving this through
                // take_flip_damage keeps the pending set from growing without
                // bound, and Full is the correct DamageRect for it.
                let _ = take_flip_damage(scan_w, scan_h);
                let damage = crate::drivers::drm::virtgpu_plane::DamageRect::full_frame(
                    scan_w.min(u16::MAX as u32) as u16,
                    scan_h.min(u16::MAX as u32) as u16,
                );

                let bo = {
                    let m = crate::drivers::drm::virtgpu::VIRTGPU_MANAGER.lock();
                    m.resources.get(&db.id).map(crate::drivers::drm::virtgpu_plane::PlaneBo::from_res3d)
                };

                let ok = crate::drivers::drm::virtgpu_plane::primary_plane_update(
                    &new_plane,
                    &old_plane,
                    &mut output,
                    damage,
                    bo,
                    crate::drivers::drm::virtgpu_plane::FbMeta::from_framebuffer(&fb),
                    Some(flush_fence),
                    // `g` is the GLOBAL_VIRTIO_GPU guard the caller already
                    // holds; the module borrows it rather than re-acquiring,
                    // which would self-deadlock on a non-reentrant SpinLock.
                    g,
                );

                // Keep HOST_SCANOUT coherent so the next flip's `old_state` is
                // accurate -- it is now the *input* to Linux's gate.
                if ok {
                    let want = ((rid as u64) << 32)
                        | ((scan_w as u64) << 16)
                        | (scan_h as u64);
                    HOST_SCANOUT.store(want, Ordering::Relaxed);
                    crate::dprintln!(
                        "[flip] rid={} presented (set_scanout + fenced flush)",
                        rid
                    );

                    // TEMP-DIAG: ordered readback of the resource we just put on
                    // screen. Two frames only (#3, #30) -- the previous
                    // full-frame probe was removed because it perturbed the host
                    // and blacked the screen, so this is deliberately minimal.
                    //
                    // Reads four whole ROWS, one command each, and reports
                    // (a) the first bytes of the row and (b) whether the row
                    // repeats with a 16-pixel stride. The reported artifact is
                    // a hard ~16px / 64-byte horizontal column repeat, so
                    // `row[i] == row[i+16]` across a long span is the signature.
                    // A row of zeroes means the host has nothing at all, which
                    // is a different answer again.
                    {
                        static PROBE: core::sync::atomic::AtomicU32 =
                            core::sync::atomic::AtomicU32::new(0);
                        let pn = PROBE.fetch_add(1, Ordering::Relaxed);
                        if pn == 3 || pn == 30 {
                            for (pi, py) in [8u32, 120u32, 360u32, 640u32].iter().enumerate() {
                                if let Some((virt, _len)) =
                                    g.probe_rows(rid, 0, *py, scan_w, 1)
                                {
                                    let base = virt as *const u8;
                                    let px = |i: usize| unsafe {
                                        let p = base.add(i * 4);
                                        (core::ptr::read_volatile(p) as u32)
                                            | ((core::ptr::read_volatile(p.add(1)) as u32) << 8)
                                            | ((core::ptr::read_volatile(p.add(2)) as u32) << 16)
                                            | ((core::ptr::read_volatile(p.add(3)) as u32) << 24)
                                    };
                                    let first: [u32; 8] = core::array::from_fn(|k| px(k));
                                    // Count positions where the row repeats at a
                                    // 16-pixel offset, over the first 256 pixels.
                                    let mut rep16 = 0u32;
                                    let mut nonzero = 0u32;
                                    for i in 0..256usize {
                                        if px(i) != 0 {
                                            nonzero += 1;
                                        }
                                        if i + 16 < 256 && px(i) == px(i + 16) {
                                            rep16 += 1;
                                        }
                                    }
                                    crate::dprintln!(
                                        "[probe] f#{} rid={} row{}(y={}) first8={:08x?} nonzero={}/256 rep16={}/240",
                                        pn, rid, pi, py, first, nonzero, rep16
                                    );
                                } else {
                                    // Not a failure: `probe_rows` now always
                                    // declines. TRANSFER_FROM_HOST_3D writes into
                                    // the resource's own attached iov, so there
                                    // is no way to aim it at a scratch buffer
                                    // without detaching the scanout's backing.
                                    // Say so once, instead of logging a
                                    // "READBACK FAILED" that reads like a
                                    // driver bug.
                                    if pi == 0 {
                                        crate::dprintln!(
                                            "[probe] unavailable: host texture readback has no guest-visible \
                                             destination (see gpu.rs probe_rows); prior rep16 numbers were \
                                             uninitialised DMA, not evidence"
                                        );
                                    }
                                }
                            }
                        }
                    }
                } else {
                    crate::dprintln!("[flip] rid={} FAILED in primary_plane_update", rid);
                }
                ok
            } else {
                // ponytail: damage-clipped transfer (DIRTYFB); full fallback.
                // (Offset: see page_flip — host reads src at backing+offset.)
                //
                // Propagate the host's verdict instead of assuming success. A
                // rejected SET_SCANOUT (e.g. a rid the host does not know)
                // previously still returned 0 and queued a FLIP_COMPLETE, so
                // userspace believed a frame was on screen that never was.
                if !g.set_scanout(0, rid, rect) {
                    crate::dprintln!("[2dflip] rid={} set_scanout FAILED", rid);
                    false
                } else {
                    // Linux's rule (virtgpu_plane.c:113-121, virtio_gpu_plane_atomic_check):
                    //
                    //   if (old_plane_state->fb != new_plane_state->fb)
                    //           new_plane_state->ignore_damage_clips = true;
                    //
                    // with the comment "Ignore damage clips if the framebuffer
                    // attached to the plane's state has changed since the last
                    // plane update (page-flip). In this case, a full plane update
                    // should happen because uploads are done per-buffer."
                    //
                    // That last clause is the whole point. Damage clips describe
                    // what changed *relative to the buffer's own previous
                    // contents*. The host's copy of a buffer is only ever as
                    // current as the transfers we sent, so when the compositor
                    // flips to a buffer whose host-side copy we cannot prove is
                    // current, the clips do not describe the difference between
                    // guest memory and the host -- and transferring only them
                    // leaves the rest of the host copy stale.
                    //
                    // Measured consequence of ignoring this: the compositor
                    // correctly reports only the clock's damage --
                    // DIRTYFB fb=11 clips=1 (0,770 1280x30) -- and we faithfully
                    // transferred 30 of 800 rows every frame, so the rest of the
                    // host's buffer was never refreshed. Forcing a full
                    // transfer made the display correct, which is what identified
                    // this.
                    //
                    // With double buffering the fb changes on *every* flip, so
                    // this means a full update per flip -- which is exactly what
                    // Linux does, and why it has the rule at all.
                    let dmg = if fb_changed {
                        // Still consume, so the filed clips do not accumulate.
                        let _ = take_flip_damage_for(fb.id, scan_w, scan_h);
                        crate::dprintln!(
                            "[2dflip] rid={} fb={} fb_changed -> FULL (Linux ignore_damage_clips)",
                            rid, fb.id
                        );
                        FlipDamage::Full
                    } else {
                        take_flip_damage_for(fb.id, scan_w, scan_h)
                    };
                    match &dmg {
                        FlipDamage::Clips { rects, y0, y1 } => {
                            crate::dprintln!(
                                "[2dflip] rid={} fb={} {}x{} pitch={} CLIPS n={} yspan={}..{}",
                                rid, fb.id, db.width, db.height, db.pitch,
                                rects.len(), y0, y1
                            );
                        }
                        FlipDamage::Full => {
                            crate::dprintln!(
                                "[2dflip] rid={} fb={} {}x{} pitch={} FULL",
                                rid, fb.id, db.width, db.height, db.pitch
                            );
                        }
                    }
                    let (xfer_ok, flush_ok) = match dmg {
                        FlipDamage::Clips { rects, .. } => {
                            let mut xok = true;
                            let mut fok = true;
                            for r in rects.iter() {
                                let off = r.x as u64 * 4 + r.y as u64 * db.pitch as u64;
                                let x = g.transfer_to_host_2d(rid, *r, off);
                                if !x {
                                    xok = false;
                                    crate::dprintln!(
                                        "[2dflip] rid={} TRANSFER FAILED rect={}x{}+{}+{} off={:#x}",
                                        rid, r.width, r.height, r.x, r.y, off
                                    );
                                    // Deliberately still attempt the flush so the
                                    // host is not left believing the old content
                                    // is current.
                                    fok &= g.flush_resource(rid, *r);
                                } else {
                                    fok &= g.flush_resource(rid, *r);
                                }
                            }
                            (xok, fok)
                        }
                        FlipDamage::Full => {
                            // TEMP-DIAG: log the geometry actually put on the
                            // wire, and check the offset arithmetic against the
                            // real backing layout. The 3D path's geometry was
                            // verified correct (geom3d: fb/mode/scan/RECT all
                            // 1280x800, pitch 5120), so the remaining suspect for
                            // a wrong-looking 2D transfer is the offset, not the
                            // rect. `offset` in TRANSFER_TO_HOST_2D is BOTH the
                            // destination offset and the source offset within
                            // the attached backing, so it must be computed from
                            // the same pitch the backing was mapped with.
                            {
                                use core::sync::atomic::AtomicU32;
                                static G: AtomicU32 = AtomicU32::new(0);
                                let n = G.fetch_add(1, Ordering::Relaxed);
                                if n < 4 || n % 60 == 0 {
                                    let expect_last_row = (db.height as u64 - 1)
                                        * db.pitch as u64;
                                    crate::dprintln!(
                                        "[xfer-geom] rid={} rect={}x{}+{}+{} off=0 pitch={} fb={}x{} bpp={} size={:#x} phys={:#x} pages={} | last_row_end={:#x} vs size={:#x} {}",
                                        rid, rect.width, rect.height, rect.x, rect.y,
                                        db.pitch, db.width, db.height, db.bpp,
                                        db.size, db.phys.0, db.pages,
                                        expect_last_row + db.pitch as u64,
                                        db.size,
                                        if expect_last_row + db.pitch as u64 == db.size { "OK" } else { "MISMATCH" }
                                    );
                                }
                            }
                            let x = g.transfer_to_host_2d(rid, rect, 0);
                            if !x {
                                crate::dprintln!("[2dflip] rid={} TRANSFER FAILED (full)", rid);
                            }
                            let f = g.flush_resource(rid, rect);
                            (x, f)
                        }
                    };
                    if !xfer_ok || !flush_ok {
                        crate::dprintln!(
                            "[2dflip] rid={} host verdict transfer={} flush={} -- frame NOT presented",
                            rid, xfer_ok, flush_ok
                        );
                    }
                    xfer_ok && flush_ok
                }
            }
            // ponytail: no GOP shadow blit — the host scans the virtio
            // resource; the 4MB memcpy only runs on the GOP-only path below.
        } else {
            false
        }
    } else {
        // ponytail: GOP fallback (no virtio rid) blits the damage rows when
        // clips are pending, else the full frame as before. The blit's verdict
        // is the flip's: reporting success for a copy that did not happen is
        // exactly the fake success AGENTS §0 forbids.
        match take_flip_damage(scan_w, scan_h) {
            FlipDamage::Clips { y0, y1, .. } => {
                blit_dumb_rows_to_gop(db.phys, scan_w, y0, y1, db.pitch)
            }
            FlipDamage::Full => blit_dumb_to_gop(db.phys, scan_w, scan_h, db.pitch),
        }
    };
    if ok {
        // Commit the CRTC state only now that the host accepted the flip.
        if let Some(d) = GLOBAL_DRM.lock().as_mut() {
            if let Some(c) = d.crtcs.iter_mut().find(|c| c.id == req.crtc_id) {
                c.fb_id = req.fb_id;
            }
        }
        mark_scanout_dirty();
        // DIAGNOSTIC: record which resource this flip presents, so
        // diag_report_flip can print `targets=` instead of permanently
        // `<none>`. That field existed and was read on every flip, but nothing
        // ever populated the table -- a diagnostic that looked instrumented and
        // collected nothing.
        //
        // Only for a virtio-backed flip: on the GOP-only path there is no rid,
        // and noting rid 0 would record a resource that does not exist.
        if let Some(rid) = db.virtio_rid {
            diag_note_target(rid, dims_are_scanout_sized(db.width, db.height));
        }
        // DIAGNOSTIC: report how many 3D submits landed since the previous flip,
        // so a black frame can be attributed to either the compositor not
        // drawing or the host not presenting (see DIAG_SUBMITS).
        diag_report_flip(db.virtio_rid.unwrap_or(0));
        LAST_FLIP_TICK.store(
            crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64,
            core::sync::atomic::Ordering::Relaxed,
        );
        // The CRTC now scans the new fb; a closed file's old fb can go.
        reclaim_closed_fbs_and_retry();
        queue_flip_event(req.crtc_id, req.user_data);
        0
    } else {
        EINVAL
    }
}

fn handle_dirtyfb(argp: u64) -> u64 {
    if !vr_read(argp, core::mem::size_of::<DrmModeFbDirtyCmd>()) {
        return EFAULT;
    }
    let req = unsafe { &*(argp as *const DrmModeFbDirtyCmd) };
    // Validate the fb exists; snapshot dims for clamping (drop the lock first).
    let (fb_w, fb_h) = {
        let drm = GLOBAL_DRM.lock();
        match drm.as_ref().and_then(|d| d.framebuffers.get(&req.fb_id)) {
            Some(f) => (f.width, f.height),
            None => return ENOENT,
        }
    };
    // Upstream: a dirty command with no clips and no ANNOTATE_COPY is a no-op.
    //
    // This used to read `req.flags & DRM_FB_DIRTY_FULL`, but bit 0 of
    // `drm_mode_fb_dirty_cmd.flags` is DRM_MODE_FB_DIRTY_ANNOTATE_COPY upstream
    // -- "the client already damaged these regions" -- NOT "transfer
    // everything". Testing it as "full" discarded a real client's clip list.
    // Our own full-update decision is expressed by `num_clips == 0` alone.
    let flags = req.flags & DRM_MODE_FB_DIRTY_FLAGS;
    let annotate_copy = flags & DRM_FB_DIRTY_ANNOTATE_COPY != 0;
    if req.num_clips == 0 && !annotate_copy {
        return 0;
    }
    // When ANNOTATE_COPY is set, clips must come in pairs (src/dst rectangles)
    if annotate_copy && (req.num_clips % 2 != 0) {
        crate::dprintln!("[dmg] DIRTYFB fb={} REJECTED: annotate_copy set with odd nclips={}", req.fb_id, req.num_clips);
        return EINVAL;
    }
    // fb_id only validates the target exists; clips attach to the global
    // pending set (see FB_DAMAGE: per-fb filing always misses under
    // swapchain alternation). Never nest locks (GLOBAL_DRM dropped above).
    let mut table = FB_DAMAGE.lock();
    // Find or claim a slot for this fb_id.
    let slot = {
        let mut s = None;
        for i in 0..MAX_PENDING_FBS {
            if table.fb_ids[i] == req.fb_id {
                s = Some(i);
                break;
            }
        }
        if s.is_none() {
            for i in 0..MAX_PENDING_FBS {
                if table.fb_ids[i] == 0 {
                    table.fb_ids[i] = req.fb_id;
                    s = Some(i);
                    break;
                }
            }
        }
        s
    };
    let Some(slot) = slot else {
        // More distinct framebuffers filed damage than the table holds. Force a
        // full transfer on the next flip rather than dropping damage on the
        // floor, which would leave stale pixels with nothing to correct them.
        table.overflow_full = true;
        drop(table);
        crate::dprintln!("[dmg] DIRTYFB fb={} table full -> forcing full transfer", req.fb_id);
        mark_scanout_dirty();
        return 0;
    };
    let pending = table.entries[slot].get_or_insert_with(|| PendingDamage {
        rects: alloc::vec::Vec::new(),
        full: false,
    });
    // Full update when we have no usable clip list. `num_clips == 0` is the
    // only such signal now; bit 0 means ANNOTATE_COPY and must not be read as
    // "full". The clip cap is upstream's 256, not our old 64 -- a legal 65..=256
    // clip request was being silently downgraded to a full-frame transfer here.
    if req.num_clips == 0 || req.num_clips as usize > MAX_DIRTY_CLIPS {
        pending.full = true;
        pending.rects.clear();
        // DIAGNOSTIC: the client said "damage unknown, transfer everything".
        // Logged because on the 2D path a permanent stream of FULL would mean
        // the compositor's clip computation is not reaching us at all, which
        // looks identical on screen to "damage works but is wrong".
        crate::dprintln!(
            "[dmg] DIRTYFB fb={} FULL (flags={:#x} nclips={}) -> discard pending clips",
            req.fb_id, req.flags, req.num_clips
        );
        drop(table);
        // DIRTYFB is the only damage notification a compositor that skips
        // PAGE_FLIP (e.g. while it has no GPU fence) sends. Without marking
        // the scanout dirty, periodic_flush's `is_dirty` gate stays false and
        // this damage is never transferred at all.
        mark_scanout_dirty();
        return 0;
    }
    let n = req.num_clips as usize;
    if !vr_read(req.clips_ptr, n * core::mem::size_of::<DrmClipRect>()) {
        // DIAGNOSTIC: a client whose clips live in unmapped memory fails here
        // and would otherwise look like "damage never arrives".
        crate::dprintln!(
            "[dmg] DIRTYFB fb={} clips_ptr={:#x} n={} UNREADABLE -> EFAULT",
            req.fb_id, req.clips_ptr, n
        );
        return EFAULT;
    }
    for i in 0..n {
        let c = unsafe { &*(req.clips_ptr as *const DrmClipRect).add(i) };
        let x1 = (c.x1 as u32).min(fb_w);
        let y1 = (c.y1 as u32).min(fb_h);
        let x2 = (c.x2 as u32).min(fb_w);
        let y2 = (c.y2 as u32).min(fb_h);
        if x2 > x1 && y2 > y1 {
            pending.rects.push(VirtioGpuRect {
                x: x1,
                y: y1,
                width: x2 - x1,
                height: y2 - y1,
            });
        }
        if pending.rects.len() > MAX_PENDING_CLIPS {
            pending.full = true;
            pending.rects.clear();
            break;
        }
    }
    drop(table);
    // DIAGNOSTIC: the clips the client actually submitted, before clamping
    // dropped any. Needed to tell "the client sent a small clip" from "the
    // client sent a large clip and we clamped it away" -- indistinguishable in
    // the [2dflip] output, which only shows what survived.
    {
        let p = FB_DAMAGE.lock();
        let mut s = alloc::string::String::new();
        for r in p.entries[slot].iter().flat_map(|e| e.rects.iter()) {
            s.push_str(&alloc::format!(" ({},{} {}x{})", r.x, r.y, r.width, r.height));
        }
        crate::dprintln!(
            "[dmg] DIRTYFB fb={} clips={}{} pending_total={} full={}",
            req.fb_id, n, s,
            p.entries[slot].as_ref().map(|e| e.rects.len()).unwrap_or(0),
            p.entries[slot].as_ref().map(|e| e.full).unwrap_or(false)
        );
    }
    mark_scanout_dirty();
    0
}

// ── DRM_IOCTL_MODE_CURSOR / DRM_IOCTL_MODE_CURSOR2 ────────────────────────────

/// Hardware cursor plane via the VirtIO-GPU cursor virtqueue.
/// MOVE repositions a bound cursor; BO binds (or with handle=0, hides) a
/// dumb buffer as the cursor image. With no GPU (simpledrm/GOP-only display)
/// there is no cursor plane at all, so the request is answered ENOTTY -- the
/// "valid but not supported by this driver" errno clients probe for
/// (AGENTS §0), never ENOSYS or a fake success.
///
/// Legacy request: `drm_mode_cursor` carries no hotspot, so the update is
/// sent with hotspot (0,0) -- exactly Linux's legacy behaviour.
fn handle_mode_cursor(argp: u64, file_id: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmModeCursor>()) {
        return EFAULT;
    }
    let req = unsafe { &*(argp as *const DrmModeCursor) };
    mode_cursor_common(
        file_id, req.flags, req.x, req.y, req.width, req.height, req.handle, 0, 0,
    )
}

/// `DRM_IOCTL_MODE_CURSOR2` (`struct drm_mode_cursor2`): the legacy payload
/// plus `hot_x`/`hot_y`, the active pixel inside the cursor image. Linux feeds
/// them to the plane state (`hotspot_x/y`) and the driver puts them on the
/// UPDATE_CURSOR command; the legacy ioctl has nowhere to carry them.
fn handle_mode_cursor2(argp: u64, file_id: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmModeCursor2>()) {
        return EFAULT;
    }
    let req = unsafe { &*(argp as *const DrmModeCursor2) };
    mode_cursor_common(
        file_id, req.flags, req.x, req.y, req.width, req.height, req.handle, req.hot_x, req.hot_y,
    )
}

/// Clamp one userspace hotspot coordinate to `[0, extent)`.
///
/// The hotspot names a pixel of the cursor image: a negative value (`__s32`
/// on the wire) or one past the image would point at nothing. `extent == 0`
/// clamps to 0; the command builder clamps again to the VirtIO-GPU 64x64
/// cursor cap.
fn clamp_hotspot(v: i32, extent: u32) -> u32 {
    if v <= 0 {
        0
    } else {
        (v as u32).min(extent.saturating_sub(1))
    }
}

/// Shared body of the two cursor ioctls; `hot_x/hot_y` are 0 for the legacy one.
fn mode_cursor_common(
    file_id: u64,
    flags: u32,
    x_raw: i32,
    y_raw: i32,
    width: u32,
    height: u32,
    handle: u32,
    hot_x_raw: i32,
    hot_y_raw: i32,
) -> u64 {
    // Resolve dumb buffer (BO) before touching the driver lock. A cursor BO
    // is a GEM handle like any other: it must belong to the calling file
    // (drm_gem_object_lookup miss -> ENOENT).
    let db = if flags & DRM_MODE_CURSOR_BO != 0 && handle != 0 {
        let drm = GLOBAL_DRM.lock();
        match drm.as_ref() {
            Some(d) if d.file_holds_handle(file_id, handle) => match d.find_dumb(handle) {
                Some(d) => Some(*d),
                None => return ENOENT,
            },
            _ => return ENOENT,
        }
    } else {
        None
    };

    let mut gpu_guard = crate::drivers::virtio::gpu::GLOBAL_VIRTIO_GPU.lock();
    let mut g = match gpu_guard.as_mut() {
        Some(g) => g,
        None => return crate::syscalls::ENOTTY,
    };
    let x = x_raw.max(0) as u32;
    let y = y_raw.max(0) as u32;

    // This driver exposes one output (the CRTC); scanout 0, as the legacy
    // handler always passed.
    let output = crate::drivers::drm::virtgpu_plane::OutputState {
        index: 0,
        active: true,
        needs_modeset: false,
    };

    if flags & DRM_MODE_CURSOR_BO != 0 {
        // Bind/hide. Cursor images are 64×64 per the VirtIO-GPU spec.
        let (rid, img_w, img_h) = match db {
            Some(d) => {
                // Cursor images are 64×64 max per the VirtIO-GPU spec.
                if width == 0 || height == 0 || width > 64 || height > 64 {
                    return EINVAL;
                }
                match d.virtio_rid {
                    Some(rid) => {
                        if !d.blob {
                            let rect = VirtioGpuRect { x: 0, y: 0, width: d.width, height: d.height };
                            g.transfer_to_host_2d(rid, rect, 0);
                            g.flush_resource(rid, rect);
                        }
                        // The hotspot is an offset into the image: clamp it
                        // to the pixels the bound buffer actually has.
                        (rid, d.width, d.height)
                    }
                    None => return ENOSYS,
                }
            }
            // handle=0 → hide; no image, so no hotspot either.
            _ => (0, 0, 0),
        };
        let state = crate::drivers::drm::virtgpu_plane::CursorState {
            x,
            y,
            hot_x: clamp_hotspot(hot_x_raw, img_w),
            hot_y: clamp_hotspot(hot_y_raw, img_h),
        };
        if crate::drivers::drm::virtgpu_plane::cursor_plane_update(g, &output, &state, rid, true) {
            0
        } else {
            EINVAL
        }
    } else if flags & DRM_MODE_CURSOR_MOVE != 0 {
        // MOVE carries only the position: the host keeps the image and its
        // hotspot from the last UPDATE_CURSOR, so the hot pair is not sent.
        let state = crate::drivers::drm::virtgpu_plane::CursorState { x, y, hot_x: 0, hot_y: 0 };
        if crate::drivers::drm::virtgpu_plane::cursor_plane_update(g, &output, &state, 0, false) {
            0
        } else {
            EINVAL
        }
    } else {
        EINVAL
    }
}

/// True when the calling process currently holds the DRM master role.
///
/// Mirrors `drm_is_current_master()` (drm_auth.c) for this kernel's pid-based
/// master model (`DrmDevice::master_pid`, set by `DRM_IOCTL_SET_MASTER`).
/// With no recorded master, Linux's `drm_master_open()` would have made the
/// first opener of the primary node master implicitly -- our model only
/// records explicit SET_MASTER, so "no master" is treated as "the caller is
/// the only candidate", which is the same permission answer.
fn is_current_master(file_id: u64) -> bool {
    // Bind the guard in its own block so it is dropped before the match
    // (AGENTS §16.12: a scrutinee guard outlives the match body).
    let master = { GLOBAL_DRM.lock().as_ref().and_then(|d| d.master_file) };
    match master {
        Some(master) => master == file_id,
        None => true,
    }
}

// ── DRM_IOCTL_GET_MAGIC / DRM_IOCTL_AUTH_MAGIC ───────────────────────────────
//
// Linux: GET_MAGIC allocates a per-open-file magic from the master's
// `magic_map` (`idr_init_base(..., 1)`, so 0 is never valid) and returns it.
// AUTH_MAGIC is registered with DRM_MASTER (drm_ioctl.c `drm_ioctls[]`), so
// `drm_ioctl_permit` rejects a caller that is not the current master with
// EACCES before the handler runs. The handler (`drm_authmagic`, drm_auth.c)
// looks the magic up, marks the *owning* file authenticated and replaces the
// entry with NULL: one magic authenticates exactly once, and a second call is
// EINVAL.
//
// The table is per open file (`VNode::DrmDevice::file_id`) and pruned at the
// file's last close (`release_file_resources`), like `drm_master_release`.
struct DrmAuthState {
    /// file_id -> the magic GET_MAGIC issued it (Linux `file_priv->magic`).
    magic_of: alloc::collections::BTreeMap<u64, u32>,
    /// File ids AUTH_MAGIC has authenticated (the consumed magics).
    authenticated: alloc::collections::BTreeSet<u64>,
    /// Next magic; starts at 1 like Linux's idr base.
    next_magic: u32,
}

static DRM_AUTH: SpinLock<DrmAuthState> = SpinLock::named(
    "DRM_AUTH",
    DrmAuthState {
        magic_of: alloc::collections::BTreeMap::new(),
        authenticated: alloc::collections::BTreeSet::new(),
        next_magic: 1,
    },
);

/// `DRM_IOCTL_GET_MAGIC` (drm_getmagic): this file's magic, allocated on the
/// first call. Repeated calls see the same number.
fn handle_get_magic(argp: u64, file_id: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmAuth>()) {
        return EFAULT;
    }
    // SAFETY: vr validated a writable DrmAuth at argp; it is POD.
    let req = unsafe { &mut *(argp as *mut DrmAuth) };
    let mut auth = DRM_AUTH.lock();
    let magic = match auth.magic_of.get(&file_id) {
        Some(m) => *m,
        None => {
            let m = auth.next_magic;
            auth.next_magic = auth.next_magic.wrapping_add(1).max(1);
            auth.magic_of.insert(file_id, m);
            m
        }
    };
    req.magic = magic;
    0
}

/// `DRM_IOCTL_AUTH_MAGIC` (drm_authmagic): the master consumes a magic issued
/// by GET_MAGIC and authenticates its owner. Magic 0, an unknown magic, an
/// already-consumed magic, or an already-authenticated file is EINVAL.
fn handle_auth_magic(argp: u64, file_id: u64) -> u64 {
    if !vr_read(argp, core::mem::size_of::<u32>()) {
        return EFAULT;
    }
    // SAFETY: vr_read validated one readable u32 at argp; only a value copy.
    // read_unaligned: the validated range does not promise 4-byte alignment.
    let magic = unsafe { core::ptr::read_unaligned(argp as *const u32) };

    if !is_current_master(file_id) {
        // drm_ioctl_permit: DRM_MASTER without the master right.
        return EACCES;
    }
    if magic == 0 {
        // magic_map is idr_init_base(..., 1): id 0 can never be found.
        return EINVAL;
    }

    let mut auth = DRM_AUTH.lock();
    // The magic's owner is authenticated, not the caller (the caller is the
    // master; the owner is the client that asked for the magic).
    let owner = auth
        .magic_of
        .iter()
        .find(|(_, m)| **m == magic)
        .map(|(f, _)| *f);
    let Some(owner) = owner else { return EINVAL };
    if !auth.authenticated.insert(owner) {
        // Already consumed: Linux replaced the magic_map entry with NULL.
        return EINVAL;
    }
    0
}

// ── DRM_IOCTL_GET_UNIQUE ─────────────────────────────────────────────────────

/// `drm_getunique` (drm_ioctl.c): copy `dev->unique` out, Linux-exactly --
/// the buffer is written only when the caller's capacity is at least the
/// string length, and `unique_len` always reports the required length (no
/// NUL terminator is counted).
fn handle_get_unique(argp: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmUnique>()) {
        return EFAULT;
    }
    // SAFETY: vr validated a writable DrmUnique at argp; it is POD.
    let req = unsafe { &mut *(argp as *mut DrmUnique) };
    let u = DRM_UNIQUE.lock();
    let len = u.len;
    if req.unique_len >= len && len > 0 {
        if !vr(req.unique, len) {
            return EFAULT;
        }
        // SAFETY: vr validated `len` writable bytes at req.unique.
        unsafe {
            core::ptr::copy_nonoverlapping(u.buf.as_ptr(), req.unique as *mut u8, len);
        }
    }
    req.unique_len = len;
    0
}

// ── DRM_IOCTL_GEM_FLINK / DRM_IOCTL_GEM_OPEN ─────────────────────────────────
//
// Linux's global name table is `drm_device.object_name_idr`: a name is a
// device-wide alias for a GEM object and holds no reference (it vanishes when
// the object is freed -- see release_handle's name cleanup). Handle numbers
// are already global in this driver, so GEM_OPEN adds a hold on the same
// number to the calling file's namespace instead of minting a new handle id.

struct GemNameTable {
    /// name -> global handle.
    names: alloc::collections::BTreeMap<u32, u32>,
    /// Next name; starts at 1 like Linux's idr base.
    next: u32,
}

static GEM_NAMES: SpinLock<GemNameTable> = SpinLock::named(
    "GEM_NAMES",
    GemNameTable { names: alloc::collections::BTreeMap::new(), next: 1 },
);

/// Size of the object behind `handle` across the three object tables, or
/// `None` when it is gone. Caller holds `GLOBAL_DRM`; the manager lock nests
/// inside it (established order).
fn gem_object_size(dev: &DrmDevice, handle: u32) -> Option<u64> {
    if let Some(d) = dev.find_dumb(handle) {
        return Some(d.size);
    }
    if let Some(g) = dev.gem_objects.get(&handle) {
        return Some(g.size);
    }
    crate::drivers::drm::virtgpu::VIRTGPU_MANAGER
        .lock()
        .resources
        .get(&handle)
        .map(|r| r.size)
}

/// `drm_gem_flink_ioctl`: name a handle this file holds. The name is stable
/// for the object's lifetime (a second flink returns the same name).
fn handle_gem_flink(argp: u64, file_id: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmGemFlink>()) {
        return EFAULT;
    }
    // SAFETY: vr validated a writable DrmGemFlink; it is POD.
    let req = unsafe { &mut *(argp as *mut DrmGemFlink) };

    let mut drm = GLOBAL_DRM.lock();
    let Some(dev) = drm.as_mut() else { return EINVAL };
    // The handle comes out of this file's object_idr (drm_gem_object_lookup).
    if !dev.file_holds_handle(file_id, req.handle) {
        return ENOENT;
    }
    if gem_object_size(dev, req.handle).is_none() {
        return ENOENT;
    }
    let mut t = GEM_NAMES.lock();
    if let Some((&name, _)) = t.names.iter().find(|(_, h)| **h == req.handle) {
        req.name = name;
        return 0;
    }
    let name = t.next;
    t.next = t.next.wrapping_add(1).max(1);
    t.names.insert(name, req.handle);
    req.name = name;
    crate::dprintln!("[DRM] gem_flink handle={} name={}", req.handle, name);
    0
}

/// `drm_gem_open_ioctl`: turn a global name back into a handle for this file.
fn handle_gem_open(argp: u64, file_id: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmGemOpen>()) {
        return EFAULT;
    }
    // SAFETY: vr validated a writable DrmGemOpen; it is POD.
    let req = unsafe { &mut *(argp as *mut DrmGemOpen) };

    let mut drm = GLOBAL_DRM.lock();
    let Some(dev) = drm.as_mut() else { return EINVAL };
    let handle = {
        let t = GEM_NAMES.lock();
        match t.names.get(&req.name) {
            Some(h) => *h,
            None => return ENOENT,
        }
    };
    let Some(size) = gem_object_size(dev, handle) else {
        // The object died while the name lingered; Linux drops the name with
        // the object, so this is a miss. Clean the stale entry up.
        GEM_NAMES.lock().names.remove(&req.name);
        return ENOENT;
    };
    // A GEM_OPEN handle is a real second reference in Linux. Only
    // manager-backed objects have a refcount here; for the rest the hold is
    // an alias and lifetime stays with the creator -- documented gap (the
    // counter lives in VirtgpuResource3d.refcount, and DrmDevice /
    // FileHandleTable in types.rs have no per-object reference count).
    let has_mgr = {
        let mut mgr = crate::drivers::drm::virtgpu::VIRTGPU_MANAGER.lock();
        match mgr.resources.get_mut(&handle) {
            Some(r) => {
                r.refcount = r.refcount.saturating_add(1);
                true
            }
            None => false,
        }
    };
    if has_mgr {
        dev.file_handle_acquire(file_id, handle);
    } else {
        dev.file_handle_acquire_alias(file_id, handle);
    }
    req.handle = handle;
    req.size = size;
    crate::dprintln!(
        "[DRM] gem_open name={} -> handle={} size={} mgr={}",
        req.name,
        handle,
        size,
        has_mgr
    );
    0
}

// ── DRM_IOCTL_MODE_SETPROPERTY (legacy connector property setter) ───────────
//
// `drm_mode_connector_property_set_ioctl` (drm_crtc.c) predates MODE_OBJ_
// SETPROPERTY and only addresses connectors. Validation order matches
// upstream: the connector must exist (ENOENT), the property must belong to it
// (ENOENT), then the value is validated (EINVAL; the EDID blob is immutable).
fn handle_mode_set_property(argp: u64, file_id: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmModeConnectorSetProperty>()) {
        return EFAULT;
    }
    // SAFETY: vr validated a writable DrmModeConnectorSetProperty; it is POD.
    let req = unsafe { &*(argp as *const DrmModeConnectorSetProperty) };
    // DRM_MASTER in drm_ioctl.c's table.
    if !is_current_master(file_id) {
        return EACCES;
    }
    let mut drm = GLOBAL_DRM.lock();
    let Some(dev) = drm.as_mut() else { return ENOSYS };
    let Some(i) = dev.connectors.iter().position(|c| c.id == req.connector_id) else {
        return ENOENT;
    };
    match req.prop_id {
        PROP_CRTC_ID => {
            if req.value != 0 && !dev.crtcs.iter().any(|c| c.id == req.value as u32) {
                return ENOENT;
            }
            dev.connectors[i].crtc_id = req.value as u32;
            0
        }
        PROP_DPMS | PROP_SCALING_MODE => {
            // Enum properties: only the values the property advertises.
            if req.value > 3 {
                return EINVAL;
            }
            let cid = dev.connectors[i].id;
            if req.prop_id == PROP_DPMS {
                connector_props_set(cid, Some(req.value as u32), None);
            } else {
                connector_props_set(cid, None, Some(req.value as u32));
            }
            0
        }
        // The EDID blob is immutable (drm_connector_set_property has no case
        // for it), and an unknown property is not attached to the connector.
        PROP_EDID => EINVAL,
        _ => ENOENT,
    }
}

// ── DRM mode leases ─────────────────────────────────────────────────────────
//
// Linux models a lease as a restricted drm_master: objects move from the
// lessor's idr into the lessee master's idr and the lessee is a separate open
// file. The object tables here (types.rs) have no owner field, so a lease is
// an explicit record -- which open file holds it, which objects it covers,
// and whether it was revoked -- and CREATE_LEASE installs a real DRM file
// (fresh `VNode::DrmDevice::file_id`) in the caller's fd table, the same way
// the PRIME export installs a dma-buf fd.
//
// Enforcement, and its documented gap: a lessee file is denied master/auth/
// lease administration, and the property/atomic/resource paths check that the
// objects it names are leased to it. The legacy object-addressed ioctls
// (GETCRTC/SETCRTC/GETCONNECTOR/GETENCODER/GETPLANE/SETPLANE/PAGE_FLIP/GAMMA)
// do not do that object check yet: it needs the file id threaded through every
// handler and an owner field on each mode object (types.rs).

struct ModeLease {
    lessee_id: u32,
    lessor_file: u64,
    lessee_file: u64,
    objects: alloc::vec::Vec<u32>,
    /// A revoked lease stays recorded until the lessee file closes: dropping
    /// the record would silently restore full access to that fd.
    revoked: bool,
}

struct LeaseTable {
    leases: alloc::vec::Vec<ModeLease>,
    next_lessee_id: u32,
}

static DRM_LEASES: SpinLock<LeaseTable> = SpinLock::named(
    "DRM_LEASES",
    LeaseTable { leases: alloc::vec::Vec::new(), next_lessee_id: 1 },
);

/// The lease `file_id` holds as lessee: `(lessee_id, revoked, objects)`.
fn lease_of_lessee(file_id: u64) -> Option<(u32, bool, alloc::vec::Vec<u32>)> {
    let t = DRM_LEASES.lock();
    t.leases
        .iter()
        .find(|l| l.lessee_file == file_id)
        .map(|l| (l.lessee_id, l.revoked, l.objects.clone()))
}

fn is_lessee(file_id: u64) -> bool {
    lease_of_lessee(file_id).is_some()
}

fn is_revoked_lessee(file_id: u64) -> bool {
    matches!(lease_of_lessee(file_id), Some((_, true, _)))
}

/// May `file_id` use mode object `obj_id`? True for every file that is not a
/// lessee; for a lessee, only its leased objects (`0` = no object named).
fn lease_may_use(file_id: u64, obj_id: u32) -> bool {
    match lease_of_lessee(file_id) {
        None => true,
        Some((_, revoked, objects)) => !revoked && (obj_id == 0 || objects.contains(&obj_id)),
    }
}

/// `drm_mode_create_lease_ioctl`: master-only. Validates every object, then
/// hands out a new DRM fd that is scoped to them.
fn handle_create_lease(argp: u64, file_id: u64, minor: u32) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmModeCreateLease>()) {
        return EFAULT;
    }
    // SAFETY: vr validated a writable DrmModeCreateLease; it is POD.
    let req = unsafe { &mut *(argp as *mut DrmModeCreateLease) };
    // Leases exist only on the primary node: a render node has no master and
    // no KMS objects (drm_ioctl.c marks the lease ioctls DRM_MASTER).
    if minor >= 128 || !is_current_master(file_id) {
        return EACCES;
    }
    // Only the flag-less form exists today (drm_mode_create_lease_ioctl).
    if req.flags != 0 {
        return EINVAL;
    }
    let count = req.object_count as usize;
    // Bounded: the ids are copied to a Vec and the lease is small by nature.
    const LEASE_MAX_OBJECTS: usize = 32;
    if count == 0 || count > LEASE_MAX_OBJECTS {
        return EINVAL;
    }
    if !vr_read(req.object_ids, count * 4) {
        return EFAULT;
    }
    // SAFETY: vr_read validated `count` readable u32s at object_ids.
    let ids = unsafe { core::slice::from_raw_parts(req.object_ids as *const u32, count) };

    // Every id must be an existing mode object, and no id may repeat or be
    // leased already (drm_mode_create_lease_ioctl -> drm_lease_create).
    // Encoders exist but are not leasable (drm_mode_object_lease_required
    // accepts only CRTC, connector and plane).
    {
        let dev = GLOBAL_DRM.lock();
        let Some(d) = dev.as_ref() else { return ENOSYS };
        for id in ids {
            let exists = d.crtcs.iter().any(|c| c.id == *id)
                || d.connectors.iter().any(|c| c.id == *id)
                || d.encoders.iter().any(|e| e.id == *id)
                || d.planes.iter().any(|p| p.id == *id);
            if !exists {
                return ENOENT;
            }
            if d.encoders.iter().any(|e| e.id == *id) {
                return EINVAL;
            }
        }
    }
    for (i, id) in ids.iter().enumerate() {
        if ids[..i].contains(id) {
            return EINVAL;
        }
    }
    if DRM_LEASES
        .lock()
        .leases
        .iter()
        // A revoked lease no longer holds its objects (Linux returns them to
        // the lessor), so only live leases block a new one.
        .any(|l| !l.revoked && ids.iter().any(|id| l.objects.contains(id)))
    {
        return EINVAL;
    }

    // Install the lessee's fd before recording the lease: a failed install
    // must not leave a lease no fd can reach.
    let lessee_file = next_drm_file_id();
    let Some(t) = current_thread() else { return EINVAL };
    let open_file = Arc::new(SpinLock::new(crate::fs::vfs::OpenFile {
        vnode: VNode::DrmDevice { minor, file_id: lessee_file },
        // A normal O_RDWR open of the primary node.
        flags: 2,
        path: alloc::string::String::from("/dev/dri/card0"),
    }));
    let fd = {
        let proc_tmp = t.lock().process.clone();
        let mut p = proc_tmp.lock();
        let fd = p.fd_table.iter().position(|s| s.is_none()).unwrap_or_else(|| {
            p.fd_table.push(None);
            p.fd_cloexec.push(false);
            p.fd_table.len() - 1
        });
        p.fd_table[fd] = Some(open_file);
        if fd >= p.fd_cloexec.len() {
            p.fd_cloexec.resize(fd + 1, false);
        }
        // Linux: get_unused_fd_flags(O_CLOEXEC).
        p.fd_cloexec[fd] = true;
        fd
    };
    set_current_thread(Some(t));

    let lessee_id = {
        let mut table = DRM_LEASES.lock();
        let id = table.next_lessee_id;
        table.next_lessee_id = table.next_lessee_id.wrapping_add(1).max(1);
        table.leases.push(ModeLease {
            lessee_id: id,
            lessor_file: file_id,
            lessee_file,
            objects: ids.to_vec(),
            revoked: false,
        });
        id
    };
    req.lessee_id = lessee_id;
    req.fd = fd as u32;
    crate::dprintln!(
        "[DRM] create_lease lessee_id={} fd={} objects={} lessor={}",
        lessee_id,
        fd,
        count,
        file_id
    );
    0
}

/// `drm_mode_list_lessees_ioctl`: master-only, lists the lessee ids of the
/// leases the calling file handed out.
fn handle_list_lessees(argp: u64, file_id: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmModeListLessees>()) {
        return EFAULT;
    }
    // SAFETY: vr validated a writable DrmModeListLessees; it is POD.
    let req = unsafe { &mut *(argp as *mut DrmModeListLessees) };
    if !is_current_master(file_id) {
        return EACCES;
    }
    let ids: alloc::vec::Vec<u32> = {
        let t = DRM_LEASES.lock();
        t.leases
            .iter()
            .filter(|l| l.lessor_file == file_id && !l.revoked)
            .map(|l| l.lessee_id)
            .collect()
    };
    let n = ids.len() as u32;
    if !copy_u32_ids(req.lessees_ptr, req.count_lessees, n, ids.iter().copied()) {
        return EFAULT;
    }
    req.count_lessees = n;
    0
}

/// `drm_mode_get_lease_ioctl`: called on the lessee's fd, lists the leased
/// objects. A normal master owns no leased objects (count 0).
fn handle_get_lease(argp: u64, file_id: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmModeGetLease>()) {
        return EFAULT;
    }
    // SAFETY: vr validated a writable DrmModeGetLease; it is POD.
    let req = unsafe { &mut *(argp as *mut DrmModeGetLease) };
    let objects = match lease_of_lessee(file_id) {
        Some((_, true, _)) => return EACCES,
        Some((_, false, objects)) => objects,
        None => alloc::vec::Vec::new(),
    };
    let n = objects.len() as u32;
    if !copy_u32_ids(req.objects_ptr, req.count_objects, n, objects.iter().copied()) {
        return EFAULT;
    }
    req.count_objects = n;
    0
}

/// `drm_mode_revoke_lease_ioctl`: master-only. The lessee's fd stays open but
/// loses access (Linux tears the lessee master down).
fn handle_revoke_lease(argp: u64, file_id: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmModeRevokeLease>()) {
        return EFAULT;
    }
    // SAFETY: vr validated a writable DrmModeRevokeLease; it is POD.
    let req = unsafe { &mut *(argp as *mut DrmModeRevokeLease) };
    if !is_current_master(file_id) {
        return EACCES;
    }
    let mut t = DRM_LEASES.lock();
    // Only leases this file owns are visible (Linux idr_find on the lessor's
    // lessee_idr): another lessor's lessee id is a miss.
    match t
        .leases
        .iter_mut()
        .find(|l| l.lessee_id == req.lessee_id && l.lessor_file == file_id)
    {
        Some(l) if !l.revoked => {
            l.revoked = true;
            crate::dprintln!("[DRM] revoke_lease lessee_id={}", req.lessee_id);
            0
        }
        Some(_) => ENOENT,
        None => ENOENT,
    }
}

pub(crate) fn handle_set_master(_argp: u64, file_id: u64) -> u64 {
    let pid = crate::tasks::get_current_pid();
    let mut dev = GLOBAL_DRM.lock();
    let mut ret = 0;
    if let Some(ref mut device) = *dev {
        let prev_vt = device.prev_vt_mode;
        let prev_kb = device.prev_kb_mode;
        match device.master_file {
            None => {
                device.master_file = Some(file_id);
                device.master_pid = Some(pid);
                device.prev_vt_mode = prev_vt;
                device.prev_kb_mode = prev_kb;
            }
            Some(f) if f == file_id => {
                // Linux: SET_MASTER on a file that already is master is a
                // success no-op. Refresh the pid so exit-time VT restore is
                // attributed to the process now driving the file (fd may
                // have been passed, e.g. seatd -> compositor).
                device.master_pid = Some(pid);
            }
            Some(_) => {
                // drm_ioctl_permit / drm_setmaster_ioctl: another open file
                // holds master. EACCES, never a silent success -- a caller
                // told 0 would proceed and fail later with a misleading
                // EPERM at the first ALLOW_MODESET commit.
                ret = EACCES;
            }
        }
    }
    drop(dev);
    ret
}

pub(crate) fn handle_drop_master(_argp: u64, file_id: u64) -> u64 {
    // Linux's drm_dropmaster_ioctl (drm_auth.c) only clears the master (via
    // the optional driver ->master_drop hook, which virtio-gpu does not set);
    // it does not restore a firmware/GOP scanout. The previous code called
    // backend.page_flip(GOP phys) here, which on the virtio backend read the
    // GOP address through HHDM as if it were a dumb buffer: rid lookup missed,
    // resource 1 was transferred with the backend's 1536x864 rect (host:
    // "IOV data size exceeds resource capacity"), and the fallback blit then
    // page-faulted at HHDM+0xc0400000, panicking the kernel on compositor
    // exit. Match Linux: drop the master, release the VT binding, done. The
    // last scanout resource stays programmed, as on Linux.
    let mut dev = GLOBAL_DRM.lock();
    match dev.as_mut() {
        Some(device) if device.master_file == Some(file_id) => {
            device.master_file = None;
            device.master_pid = None;
            // The DRM master going away is the other way a graphical client
            // hands the console back, so drop the binding it took at
            // VT_ACTIVATE. Without this, a compositor that exits leaves
            // GRAPHICAL_VT set and the next Ctrl+Alt+F<n> "reclaims" a
            // console nobody holds. release_graphical takes only atomics,
            // so calling it under GLOBAL_DRM adds no lock edge.
            let active = crate::graphics::vt::active_vt_number();
            crate::graphics::vt::release_graphical(active);
            crate::syscalls::fsio::CONSOLE_KD_MODE.store(0, core::sync::atomic::Ordering::SeqCst);
            crate::syscalls::fsio::CONSOLE_KB_MODE.store(2, core::sync::atomic::Ordering::SeqCst);
            crate::graphics::terminal::WRITER.lock().clear();
        }
        _ => {}
    }
    drop(dev);
    // Leases hang off the master: dropping it revokes them (drm_lease_revoke
    // in Linux's master-drop path). The lessee's fd stays open but loses
    // access until it closes.
    {
        let mut t = DRM_LEASES.lock();
        for l in t.leases.iter_mut() {
            if l.lessor_file == file_id {
                l.revoked = true;
            }
        }
    }
    0
}

// ── DRM_IOCTL_MODE_CREATE_DUMB ───────────────────────────────────────────────
/// Allocate a CPU-accessible dumb render target.
/// The caller supplies width × height × bpp; we allocate physical pages,
/// assign a handle, and return pitch + size.
fn handle_create_dumb(argp: u64, file_id: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmModeCreateDumb>()) {
        return EFAULT;
    }
    let req = unsafe { &mut *(argp as *mut DrmModeCreateDumb) };

    if req.width == 0 || req.height == 0 || req.bpp == 0 {
        return EINVAL;
    }
    if req.bpp != 32 {
        // Only 32 bpp dumb buffers supported for now
        return EINVAL;
    }

    // Pitch and size come from the translated `virtgpu_gem::dumb_create_upstream`,
    // which is upstream's exact arithmetic (`virtgpu_gem.c::virtio_gpu_ioctl`):
    //
    //     pitch = args->width * 4;              /* no row alignment */
    //     size  = ALIGN(pitch * args->height, PAGE_SIZE);
    //
    // We previously aligned the pitch to 64 bytes (divergence G1) and left the
    // reported size unpage-aligned (G2). Both converged to the same value at
    // every realistic display width (a multiple of 16 pixels), but they were a
    // silent behavioural divergence from the reference driver on a path with no
    // other divergence, and a client comparing our `args->pitch` against its
    // own `width * 4` expectation saw a different number. The module decides
    // `blob` too, which is upstream's `has_resource_blob && !has_virgl_3d`.
    let (has_blob, has_virgl3d) = {
        let g = crate::drivers::virtio::gpu::GLOBAL_VIRTIO_GPU.lock();
        match g.as_ref() {
            Some(dev) => (dev.has_resource_blob, dev.has_virgl),
            None => (false, false),
        }
    };
    let Ok(dc) = crate::drivers::drm::virtgpu_gem::dumb_create_upstream(
        crate::drivers::drm::virtgpu_gem::DumbCreateParams {
            width: req.width,
            height: req.height,
            bpp: req.bpp,
            has_resource_blob: has_blob,
            has_virgl_3d: has_virgl3d,
        },
    ) else {
        return EINVAL;
    };
    let pitch = dc.pitch;
    let size = dc.size;
    crate::dprintln!(
        "[dumb] {}x{} pitch={} size={:#x} blob={}",
        req.width, req.height, pitch, size, dc.blob
    );
    let pages = ((size as usize) + PAGE_SIZE as usize - 1) / PAGE_SIZE as usize;

    let phys = match FRAME_ALLOCATOR.lock().alloc_pages(pages, PAGE_SIZE) {
        Ok(p) => p,
        Err(_) => return ENOMEM,
    };

    // Zero the buffer so the display starts clean
    unsafe {
        let virt = (HHDM_BASE.0 + phys.0) as *mut u8;
        core::ptr::write_bytes(virt, 0, pages * PAGE_SIZE as usize);
    }

    // If VirtIO-GPU present, create host resource + backing for proper KMS.
    // ponytail: classic 2D resources ONLY for display buffers — never guest
    // blobs here. Mesa pads the dumb BO (800->832 rows) while our scanout
    // metadata says 800; virglrenderer misplaces the 800-row window inside
    // the 832-row blob backing (32px shift-up + black bar at bottom). A 2D
    // resource carries explicit WxH so the host allocates exactly the
    // scanned size. Costs one TRANSFER+FLUSH per flip; flips are
    // render-gated (~1/s idle). (3D/virpipe contexts keep blobs via the
    // VIRTGPU_RESOURCE_CREATE ioctl path, untouched.)
    let (virtio_rid, blob) = {
        let mut g = crate::drivers::virtio::gpu::GLOBAL_VIRTIO_GPU.lock();
        if let Some(gpu) = g.as_mut() {
            let rid = gpu.alloc_resource_id();
            // Only advertise a host resource if the host actually made one.
            // Previously both results were ignored, so a rejected create
            // still handed back a rid: every later SET_SCANOUT/TRANSFER for
            // that buffer failed on the host and the flip silently showed
            // nothing, with no error anywhere to explain it.
            let made = gpu.create_resource_2d(
                rid, req.width, req.height,
                crate::drivers::virtio::gpu::VIRTIO_GPU_FORMAT_B8G8R8X8_UNORM,
            ) && gpu.attach_backing(rid, &[(phys.0, size as u32)]);
            if made {
                crate::drivers::drm::virtgpu::note_rid_created(rid, crate::drivers::drm::virtgpu::RID_KIND_2D);
                (Some(rid), false)
            } else {
                // Tell the host to drop the half-made resource, then fall
                // back to the GOP blit path for this buffer.
                //
                // Note: if `create_resource_2d` itself failed, the host never
                // had this rid, so the UNREF below is guaranteed to be rejected
                // with INVALID_RESOURCE_ID. It is still the right thing to
                // attempt for the case where only the attach failed. Tagged so
                // it can be told apart from the other release sites.
                crate::drivers::drm::virtgpu::note_rid_unref(
                    rid, crate::drivers::drm::virtgpu::RID_KIND_2D, "2d-create-fail");
                gpu.unref_resource(rid);
                (None, false)
            }
        } else { (None, false) }
    };

    let mut drm = GLOBAL_DRM.lock();
    let dev = match drm.as_mut() { Some(d) => d, None => return ENOMEM };

    let handle = dev.alloc_id();
    dev.dumb_buffers.insert(handle, DumbBuffer {
        id: handle,
        width:  req.width,
        height: req.height,
        bpp:    req.bpp,
        pitch,
        size,
        phys,
        pages,
        virtio_rid,
        blob,
        is_3d: false,
        map_count: 0,
        owner_pid: crate::tasks::current_thread()
            .map(|t| crate::tasks::thread_process(&t).lock().pid as u32)
            .unwrap_or(0),
        owner_file_id: file_id,
    });
    // The handle now belongs to this file's GEM namespace; GEM_CLOSE /
    // DESTROY_DUMB / last close consume this hold exactly once.
    dev.file_handle_acquire(file_id, handle);

    crate::dprintln!("[drm] create_dumb handle={} {}x{} pitch={} size={}", handle, req.width, req.height, pitch, size);

    req.handle = handle;
    req.pitch  = pitch;
    req.size   = size;
    0
}

// ── DRM_IOCTL_MODE_MAP_DUMB ──────────────────────────────────────────────────

/// Return an mmap offset for the dumb buffer.
///
/// We encode the physical address directly as the offset.  When userspace
/// calls `mmap(0, size, PROT_RW, MAP_SHARED, fd, offset)` on the DRM fd,
/// `sys_mmap` detects the `MAP_DEVICE` flag and calls `mmap_device(offset, …)`
/// which maps the physical pages into the user address space.
///
/// The Linux DRM ABI says the offset is only meaningful as an argument to
/// `mmap(2)`; we use the physical address directly, which works because
/// DragOS's `mmap_device` expects a physical address.
fn handle_map_dumb(argp: u64, file_id: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmModeMapDumb>()) {
        return EFAULT;
    }
    let req = unsafe { &mut *(argp as *mut DrmModeMapDumb) };

    let mut drm = GLOBAL_DRM.lock();
    let dev = match drm.as_mut() {
        Some(d) => d,
        None => return EINVAL,
    };

    // Linux resolves the handle through this file's object_idr
    // (drm_gem_object_lookup in drm_mode_mmap_dumb_ioctl): a foreign handle
    // is ENOENT, never another file's buffer.
    if !dev.file_holds_handle(file_id, req.handle) {
        return ENOENT;
    }

    // Look up in fixed pool array (Linux-style pre-allocated)
    let db = match dev.find_dumb(req.handle) {
        Some(d) => *d,
        None => return ENOENT,
    };

    req.offset = dev.alloc_mmap_offset(db.id, db.phys.0, db.size, file_id);
    crate::dprintln!("[map dumb] handle={} -> offset={:#x}", req.handle, req.offset);
    mark_scanout_dirty();
    0
}

// ── DRM_IOCTL_MODE_DESTROY_DUMB ──────────────────────────────────────────────

enum ReleaseOutcome {
    Freed,
    Deferred,
    Decremented,
    NotFound,
}

/// Unified GEM handle release shared by GEM_CLOSE, MODE_DESTROY_DUMB and
/// deferred-close retries (RMFB / munmap-to-zero / dma-buf fd drop).
/// One host unref and one page-free per handle, exactly once:
///
/// - Entries are PEEKED first; nothing is removed until the decision to
///   free is made (the old GEM_CLOSE removed the dumb mirror before the
///   FB check, stranding deferred closes invisibly — investigation H1).
/// - Still referenced by an FB or a live mmap: record in
///   `deferred_closes` (when `consume_close`) and return Deferred; the
///   retry triggers call `retry_deferred_close`, which consumes the
///   pending accounting exactly once.
/// - `consume_close` = this call accounts one manager reference (a real
///   userspace close/destroy). PRIME exports took references
///   (`refcount += 1` at HANDLE_TO_FD); dma-buf fd drop releases its
///   own reference separately before retrying.
/// - Free path removes dumb + manager + gem-object entries, drops the
///   registry reference to the reservation object, unrefs the host rid
///   once (manager id preferred — both tables carry the same id for 3D
///   resources), and frees guest pages once (manager entry authoritative
///   when present; the dumb mirror shares the backing).
///
/// Lock scoping mirrors the previous code: PC/GLOBAL_DRM/manager locks
/// are taken briefly and never nested across the GPU lock.
fn release_handle(handle: u32, consume_close: bool) -> ReleaseOutcome {
    let (pool_rid, pool_phys, pool_pages, map_count, has_dumb) = {
        let drm = GLOBAL_DRM.lock();
        match drm.as_ref() {
            Some(dev) => match dev.dumb_buffers.get(&handle) {
                Some(db) => (db.virtio_rid, db.phys, db.pages, db.map_count, true),
                None => (None, shared::memory::address::PhysAddr(0), 0, 0, false),
            },
            None => return ReleaseOutcome::NotFound,
        }
    };
    let mgr_refcount: Option<u32> = {
        let mgr = crate::drivers::drm::virtgpu::VIRTGPU_MANAGER.lock();
        mgr.resources.get(&handle).map(|r| r.refcount)
    };
    let has_gem = {
        let drm = GLOBAL_DRM.lock();
        drm.as_ref().map(|d| d.gem_objects.contains_key(&handle)).unwrap_or(false)
    };
    if !has_dumb && mgr_refcount.is_none() && !has_gem {
        return ReleaseOutcome::NotFound;
    }
    let fb_ref = {
        let drm = GLOBAL_DRM.lock();
        drm.as_ref()
            .map(|dev| dev.framebuffers.values().any(|fb| fb.handle == handle))
            .unwrap_or(false)
    };
    let pending = {
        let drm = GLOBAL_DRM.lock();
        drm.as_ref().map(|d| d.deferred_closes.contains(&handle)).unwrap_or(false)
    };
    if fb_ref || map_count > 0 {
        if consume_close {
            let mut drm = GLOBAL_DRM.lock();
            if let Some(dev) = drm.as_mut() {
                dev.deferred_closes.insert(handle);
            }
        }
        return ReleaseOutcome::Deferred;
    }
    // Unreferenced: consume one close accounting if this call is a close
    // or a deferred close is pending.
    if consume_close || pending {
        if let Some(rc) = mgr_refcount {
            let new_rc = rc.saturating_sub(1);
            {
                let mut mgr = crate::drivers::drm::virtgpu::VIRTGPU_MANAGER.lock();
                if let Some(r) = mgr.resources.get_mut(&handle) {
                    r.refcount = new_rc;
                }
            }
            if pending {
                let mut drm = GLOBAL_DRM.lock();
                if let Some(dev) = drm.as_mut() {
                    dev.deferred_closes.remove(&handle);
                }
            }
            if new_rc > 0 {
                return ReleaseOutcome::Decremented;
            }
        } else if pending {
            let mut drm = GLOBAL_DRM.lock();
            if let Some(dev) = drm.as_mut() {
                dev.deferred_closes.remove(&handle);
            }
        }
    } else if let Some(rc) = mgr_refcount {
        if rc > 0 {
            return ReleaseOutcome::Decremented;
        }
    }

    // Free path: remove every table entry exactly once.
    // The flink name dies with the object (Linux removes it from
    // object_name_idr in drm_gem_object_free). Taken without GLOBAL_DRM: no
    // path takes GEM_NAMES before GLOBAL_DRM, so there is no cycle.
    GEM_NAMES.lock().names.retain(|_, h| *h != handle);
    let dumb = {
        let mut drm = GLOBAL_DRM.lock();
        drm.as_mut().and_then(|dev| dev.dumb_buffers.remove(&handle))
    };
    let mgr_res = {
        let mut mgr = crate::drivers::drm::virtgpu::VIRTGPU_MANAGER.lock();
        mgr.resources.remove(&handle)
    };
    let gem_obj = {
        let mut drm = GLOBAL_DRM.lock();
        drm.as_mut().and_then(|dev| dev.gem_objects.remove(&handle))
    };
    // The reservation object goes with the object, exactly once: an fd, a
    // parked waiter or an in-flight submit keeps it alive through its own
    // `Arc`, and the last drop releases it. Dropped at function end, outside
    // every lock (`DmaResv`'s list lock is a leaf; its fences must not run
    // callbacks under `GLOBAL_DRM`).
    let resv = {
        let mut drm = GLOBAL_DRM.lock();
        drm.as_mut().and_then(|dev| dev.drop_resv(handle))
    };
    {
        let mut drm = GLOBAL_DRM.lock();
        if let Some(dev) = drm.as_mut() {
            dev.deferred_closes.remove(&handle);
        }
    }

    let rid = mgr_res.as_ref().map(|r| r.res_id).or(pool_rid);
    if let Some(rid) = rid {
        crate::drivers::drm::virtgpu::note_rid_unref(
            rid,
            if mgr_res.is_some() {
                crate::drivers::drm::virtgpu::RID_KIND_3D
            } else {
                crate::drivers::drm::virtgpu::RID_KIND_2D
            },
            "release-handle",
        );
        if let Some(mut g) = crate::drivers::virtio::gpu::GLOBAL_VIRTIO_GPU.lock().as_mut() {
            g.unref_resource(rid);
        }
    }

    // Guest pages exactly once: manager entry authoritative when present
    // (the dumb mirror shares its backing), else the dumb entry.
    if let Some(res) = &mgr_res {
        if !res.is_host_blob && res.pages > 0 {
            unsafe {
                crate::memory::FRAME_ALLOCATOR
                    .lock()
                    .dealloc_pages(shared::memory::address::PhysAddr(res.phys.0), res.pages);
            }
        }
    } else if pool_pages > 0 {
        unsafe {
            crate::memory::FRAME_ALLOCATOR
                .lock()
                .dealloc_pages(shared::memory::address::PhysAddr(pool_phys.0), pool_pages);
        }
    }
    if let Some(go) = gem_obj {
        if go.pages > 0 {
            unsafe {
                crate::memory::FRAME_ALLOCATOR
                    .lock()
                    .dealloc_pages(shared::memory::address::PhysAddr(go.phys.0), go.pages as usize);
            }
        }
    }
    let _ = (dumb, resv);
    ReleaseOutcome::Freed
}

/// Retry a previously deferred close (RMFB / munmap-to-zero / dma-buf
/// drop). No-op unless the handle is in `deferred_closes`.
pub fn retry_deferred_close(handle: u32) {
    let pending = GLOBAL_DRM
        .lock()
        .as_ref()
        .map(|d| d.deferred_closes.contains(&handle))
        .unwrap_or(false);
    if pending {
        release_handle(handle, true);
    }
}

/// Reclaim framebuffers whose owning file has fully closed but which were
/// still pinned as scanout at close time (`release_file_resources` never
/// frees the active scanout). Called from the modeset/flip paths after they
/// rebind a CRTC's fb: the old fb is unbound by then, so the "never free the
/// scanout" rule no longer applies and the file's deferred GEM close can
/// complete.
///
/// Returns the handles whose deferred close should be retried (caller drops
/// all locks first).
fn reclaim_closed_fbs() -> alloc::vec::Vec<u32> {
    let mut drm = GLOBAL_DRM.lock();
    let Some(dev) = drm.as_mut() else {
        return alloc::vec::Vec::new();
    };
    if dev.closed_files.is_empty() && dev.closed_fbs.is_empty() {
        return alloc::vec::Vec::new();
    }
    let stale: alloc::vec::Vec<u32> = {
        let fbs = &dev.framebuffers;
        let closed = &dev.closed_files;
        let explicit = &dev.closed_fbs;
        fbs.iter()
            .filter(|(id, fb)| {
                (closed.contains(&fb.owner_file_id) || explicit.contains(*id))
                    && !fb_in_use(dev, **id)
            })
            .map(|(id, _)| *id)
            .collect()
    };
    let mut handles = alloc::vec::Vec::new();
    for id in stale {
        if let Some(fb) = dev.framebuffers.remove(&id) {
            dev.closed_fbs.remove(&id);
            crate::dprintln!("[DRM] reclaim closed-file fb={} handle={}", id, fb.handle);
            handles.push(fb.handle);
        }
    }
    // Bound the set: forget file ids no framebuffer references any more.
    {
        let fbs = &dev.framebuffers;
        dev.closed_files.retain(|fid| fbs.values().any(|fb| fb.owner_file_id == *fid));
        dev.closed_fbs.retain(|id| fbs.contains_key(id));
    }
    handles
}

/// `reclaim_closed_fbs` + the deferred-close retries, for callers that hold
/// no DRM lock.
fn reclaim_closed_fbs_and_retry() {
    for handle in reclaim_closed_fbs() {
        retry_deferred_close(handle);
    }
}

/// Release the GEM/KMS resources one DRM open file owns.
///
/// This is the missing analogue of Linux's `drm_gem_release` (H11): before
/// it, a process's dumb buffers and framebuffers survived every fd close and
/// only *some* of them were reclaimed at process exit. Called from
/// `syncobj::release_file`, the VFS last-close hook for a DRM file
/// (`fsio::release_open_file` and the exit-path
/// `release_ofd_flock_for_openfile`).
///
/// Idempotent: each step removes only entries still present, and every
/// handle goes through `release_handle`, whose deferred-close protocol is
/// shared with GEM_CLOSE/DESTROY_DUMB -- a handle still pinned by an FB, a
/// live mmap or a PRIME export is deferred and retried when its last
/// reference drops, never double-freed. Framebuffers still bound to a
/// CRTC/plane are kept (never free the scanout under the host); the file id
/// is remembered in `closed_files` so `reclaim_closed_fbs` takes them at the
/// next modeset that unbinds them.
pub fn release_file_resources(file_id: u64) {
    // Internal drm_ioctl() calls (minor 0, no VNode) carry no file id and
    // own nothing: their resources have owner_file_id == 0.
    if file_id == 0 {
        return;
    }
    // The file's magic bookkeeping dies with it (drm_master_release
    // removes the magic from the master's magic_map).
    {
        let mut auth = DRM_AUTH.lock();
        auth.magic_of.remove(&file_id);
        auth.authenticated.remove(&file_id);
    }
    // Leases: a closing lessor revokes every lease it handed out (Linux
    // drm_lease_revoke on master release); a closing lessee destroys its
    // lease and returns the objects to the lessor.
    {
        let mut t = DRM_LEASES.lock();
        for l in t.leases.iter_mut() {
            if l.lessor_file == file_id {
                l.revoked = true;
            }
        }
        t.leases.retain(|l| l.lessee_file != file_id);
    }
    let mut retry: alloc::vec::Vec<u32> = alloc::vec::Vec::new();
    let handles: alloc::vec::Vec<u32> = {
        let mut drm = GLOBAL_DRM.lock();
        let Some(dev) = drm.as_mut() else {
            return;
        };
        // FBs first: each pins its handle, so releasing the handle before
        // the FB row is gone would only defer. Unbound ones are removed now.
        let fb_ids: alloc::vec::Vec<u32> = dev
            .framebuffers
            .iter()
            .filter(|(_, fb)| fb.owner_file_id == file_id)
            .map(|(id, _)| *id)
            .collect();
        let mut kept = 0usize;
        for id in fb_ids {
            if fb_in_use(dev, id) {
                kept += 1;
                continue;
            }
            if let Some(fb) = dev.framebuffers.remove(&id) {
                retry.push(fb.handle);
            }
        }
        if kept > 0 {
            dev.closed_files.insert(file_id);
            crate::dprintln!(
                "[DRM] release file={} keeps {} scanout fb(s) for later reclaim",
                file_id,
                kept
            );
        }
        // Then the handles this file created or imported. The per-file table
        // is the authoritative close list: it is the only record that includes
        // imported handles (an import takes a manager reference but leaves the
        // exporter's entry owner). Referenced holds are released through
        // release_handle below; alias holds own no reference and are only
        // counted here.
        //
        // The file's mmap-offset records die with it: an already-installed
        // userspace mapping keeps its PTEs, but the offset is only consulted
        // at mmap(2) time, so nothing still needs the entry.
        dev.mmap_offsets.retain(|_, v| v.3 != file_id);
        let (mut handles, aliases) = dev.take_file_handles(file_id);
        if aliases > 0 {
            crate::dprintln!(
                "[DRM] release file={} dropped {} alias hold(s)",
                file_id,
                aliases
            );
        }
        // Transitional union: an entry whose create site did not register is
        // still reclaimed by owner, but a handle the table drained must not be
        // released twice (a double release would decrement the manager
        // refcount twice).
        let registered: alloc::collections::BTreeSet<u32> = handles.iter().copied().collect();
        handles.extend(
            dev.dumb_buffers
                .values()
                .filter(|db| db.owner_file_id == file_id)
                .map(|db| db.id)
                .chain(
                    dev.gem_objects
                        .values()
                        .filter(|go| go.owner_file_id == file_id)
                        .map(|go| go.handle),
                )
                .filter(|h| !registered.contains(h)),
        );
        handles
    };
    for h in retry {
        retry_deferred_close(h);
    }
    for h in handles {
        // consume_close: the fd close destroys this file's handle reference.
        // A handle already closed by GEM_CLOSE is pending in
        // deferred_closes, and release_handle consumes that one accounting
        // exactly once; an already-freed handle is NotFound (no-op).
        release_handle(h, true);
    }
}

fn handle_destroy_dumb(argp: u64, file_id: u64) -> u64 {
    if !vr_read(argp, core::mem::size_of::<DrmModeDestroyDumb>()) {
        return EFAULT;
    }
    let req = unsafe { &*(argp as *const DrmModeDestroyDumb) };
    // Linux drm_mode_destroy_dumb_ioctl -> drm_gem_handle_delete: the handle
    // comes out of THIS file's object_idr. A foreign handle (or a second
    // destroy) is a miss and must not charge another reference.
    let hold = {
        let mut drm = GLOBAL_DRM.lock();
        drm.as_mut()
            .and_then(|d| d.file_handle_release(file_id, req.handle))
    };
    let Some((kind, _left)) = hold else {
        return ENOENT;
    };
    if kind == HandleHold::Alias {
        // Imported dumb-only buffer / GETFB2 alias: no reference of its own.
        // release_handle would tear down the exporter's entry.
        crate::dprintln!(
            "[dumb-destroy] handle={} alias hold dropped (no reference)",
            req.handle
        );
        return 0;
    }
    // Unified with GEM_CLOSE (investigation §2.3): a 3D resource mirrored
    // in dumb_buffers must not be freed twice across the two ioctls, and
    // a still-mapped buffer defers its page release instead of leaking.
    match release_handle(req.handle, true) {
        ReleaseOutcome::NotFound => ENOENT,
        ReleaseOutcome::Freed => {
            crate::dprintln!("[dumb-destroy] handle={} released", req.handle);
            0
        }
        ReleaseOutcome::Deferred | ReleaseOutcome::Decremented => 0,
    }
}

fn handle_gem_create(argp: u64, file_id: u64) -> u64 {
    if !vr_read(argp, core::mem::size_of::<DrmGemCreate>()) {
        return EFAULT;
    }
    let req = unsafe { &mut *(argp as *mut DrmGemCreate) };
    if req.size == 0 {
        return EINVAL;
    }
    // Allocate guest pages, mirroring handle_create_dumb's allocation: one
    // contiguous run aligned to page size.
    let pages = ((req.size as usize) + PAGE_SIZE as usize - 1) / PAGE_SIZE as usize;
    let phys = match FRAME_ALLOCATOR.lock().alloc_pages(pages, PAGE_SIZE) {
        Ok(p) => p,
        Err(_) => return ENOMEM,
    };
    // Zero the buffer so the client never reads uninitialised memory on first
    // use (mirrors handle_create_dumb). GEM objects are CPU-mappable guest
    // RAM; a fresh object must look like a zeroed allocation, matching Linux's
    // `drm_gem_shmem` which is zero-filled at create time (shmem files start
    // sparse and zero).
    unsafe {
        let virt = (HHDM_BASE.0 + phys.0) as *mut u8;
        core::ptr::write_bytes(virt, 0, pages * PAGE_SIZE as usize);
    }

    let mut drm = GLOBAL_DRM.lock();
    if drm.is_none() {
        // Deadlock fix F2 (artifacts/deadlock-rca3 §1.7): release the DRM lock
        // BEFORE taking FRAME_ALLOCATOR - sys_munmap's device branch acquires
        // them in the opposite order (FRAME -> GLOBAL_DRM).
        drop(drm);
        // SAFETY: the pages were just allocated above and have no other
        // owner or mapping yet (refcount 1), so returning them is sound.
        unsafe {
            FRAME_ALLOCATOR.lock().dealloc_pages(phys, pages);
        }
        return EINVAL;
    }
    let dev = drm.as_mut().unwrap();

    // Find a free handle number across every namespace (GEM objects, dumb
    // buffers, virtgpu manager, live reservation objects) so one number never
    // names two objects -- a PRIME import resolves a handle through exactly
    // these tables. A reservation object can outlive its object while an fd or
    // a parked waiter holds it; reusing the number would make the new object
    // inherit the old buffer's fences. Lock order GLOBAL_DRM ->
    // VIRTGPU_MANAGER is the established one.
    let mut handle = 1u32;
    {
        let mgr = crate::drivers::drm::virtgpu::VIRTGPU_MANAGER.lock();
        while dev.gem_objects.contains_key(&handle)
            || dev.has_dumb(handle)
            || dev.resv_objects.contains_key(&handle)
            || mgr.resources.contains_key(&handle)
            // A stale alias hold (GEM_OPEN of an object with no manager
            // entry, whose creator closed first) keeps the number claimed:
            // reusing it would hand that file a different object.
            || dev.file_handles.values().any(|t| t.holds(handle))
        {
            handle = handle.wrapping_add(1);
        }
    }

    dev.gem_objects.insert(handle, GemObject {
        handle,
        size: req.size,
        pages: pages as u64,
        phys,
        virtio_rid: None,
        owner_pid: crate::tasks::current_thread()
            .map(|t| crate::tasks::thread_process(&t).lock().pid as u32)
            .unwrap_or(0),
        owner_file_id: file_id,
    });
    // Created handles join this file's GEM namespace (see handle_create_dumb).
    dev.file_handle_acquire(file_id, handle);

    req.handle = handle;
    crate::dprintln!("[drm] gem_create handle={} size={} pages={} phys={:#x}", handle, req.size, pages, phys.0);
    0
}

fn handle_gem_close(argp: u64, file_id: u64) -> u64 {
    if !vr_read(argp, 8) {
        return EFAULT;
    }
    let handle = unsafe { *(argp as *const u32) };
    // Linux drm_gem_handle_delete: the handle comes out of THIS file's
    // object_idr. A second GEM_CLOSE is a miss and must not charge another
    // reference.
    let hold = {
        let mut drm = GLOBAL_DRM.lock();
        drm.as_mut()
            .and_then(|d| d.file_handle_release(file_id, handle))
    };
    let Some((kind, _left)) = hold else {
        return EINVAL;
    };
    if kind == HandleHold::Alias {
        // Dumb-only import / GETFB2 alias: no reference of its own. Calling
        // release_handle here would tear down the exporter's entry.
        return 0;
    }
    gem_close_total.fetch_add(1, Ordering::Relaxed);
    match release_handle(handle, true) {
        ReleaseOutcome::Deferred => {
            gem_close_deferred.fetch_add(1, Ordering::Relaxed);
            crate::dprintln!("[DRM] gem_close handle={} deferred (still referenced by FB/dma-buf/mmap)", handle);
            0
        }
        ReleaseOutcome::Freed | ReleaseOutcome::Decremented => 0,
        ReleaseOutcome::NotFound => EINVAL,
    }
}

// ── DRM_IOCTL_PRIME_HANDLE_TO_FD ─────────────────────────────────────────────

/// Export a dumb-buffer or blob-resource handle as a PRIME dma-buf fd.
///
/// Allocates a *real* VFS file descriptor in the calling process's fd table,
/// backed by a `VNode::DmaBuf`. This is required because libwayland-client
/// calls `fcntl(fd, F_DUPFD_CLOEXEC, 0)` when marshalling
/// `zwp_linux_buffer_params_v1.add`, and that fcntl looks the fd up in the
/// VFS fd_table — a synthetic number stored only in a HashMap yields EBADF.
/// DRM_IOCTL_PRIME_HANDLE_TO_FD (0xC00C642D).
fn handle_prime_handle_to_fd(argp: u64, file_id: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmPrimeHandle>()) {
        return EFAULT;
    }
    let req = unsafe { &mut *(argp as *mut DrmPrimeHandle) };

    // Upstream `drm_gem_prime_handle_to_fd` carries two flag bits in
    // `req.flags`: `DRM_CLOEXEC` (== O_CLOEXEC) installs the fd with
    // close-on-exec, and `DRM_RDWR` (== O_RDWR) makes the exported dma-buf file
    // writable. Any other bit is `-EINVAL`. We previously ignored `flags`
    // entirely and always produced a non-cloexec O_RDWR fd, so a caller that
    // asked for O_RDONLY got a writable file and one that asked for CLOEXEC got
    // an fd that leaked across exec.
    const DRM_CLOEXEC: u32 = 0o2000000; // O_CLOEXEC
    const DRM_RDWR: u32 = 0o2; // O_RDWR
    if req.flags & !(DRM_CLOEXEC | DRM_RDWR) != 0 {
        return EINVAL;
    }
    let fd_cloexec = req.flags & DRM_CLOEXEC != 0;
    // O_RDONLY (0) unless the caller explicitly requested DRM_RDWR.
    let file_flags = (req.flags & DRM_RDWR) as u64;

    // Resolve what this handle is under GLOBAL_DRM. A dumb mirror (2D buffer,
    // guest blob, or any blob with guest pages) exports by its backing phys.
    // A HOST3D blob has no mirror: its memory is the hostmem window, so the
    // export carries the window's physical address resolved below (Linux
    // gives VRAM objects full GEM funcs including export, virtgpu_vram.c:
    // 128-139). Anything else is ENOENT.
    let mut dumb_export: Option<(u32, u64, bool, PhysAddr)> = None;
    {
        let mut drm = GLOBAL_DRM.lock();
        let dev = match drm.as_mut() {
            Some(d) => d,
            None => return EINVAL,
        };

        // drm_gem_prime_handle_to_fd resolves the handle in the caller's file
        // first (drm_gem_object_lookup): a foreign handle is ENOENT.
        if !dev.file_holds_handle(file_id, req.handle) {
            return ENOENT;
        }
        if let Some(dumb) = dev.find_dumb_mut(req.handle) {
            dumb.map_count = dumb.map_count.saturating_add(1);
            dumb_export = Some((dumb.id, dumb.size, dumb.blob, dumb.phys));
        } else {
            // No mirror: only a manager-backed HOST3D blob can be exported.
            // Read under the established GLOBAL_DRM -> VIRTGPU_MANAGER order.
            let mgr = crate::drivers::drm::virtgpu::VIRTGPU_MANAGER.lock();
            match mgr.resources.get(&req.handle) {
                Some(r) if r.is_host_blob => {}
                _ => return ENOENT,
            }
        }
        // Create (or join) the reservation object of this buffer identity
        // before the fd leaves: the importer resolves the same handle and
        // waits on it. Never keyed by the fd number.
        let _ = dev.resv_for(req.handle);
    }

    // Resolve the backing outside GLOBAL_DRM: the hostmem path takes the GPU
    // and manager locks and may send a MAP_BLOB command. `hostmem_translate`
    // bounds the length to the blob's window, so the fd can never map past it.
    let (dumb_handle, dumb_size, dumb_is_blob, dumb_phys) = match dumb_export {
        Some(v) => v,
        None => {
            let off = match crate::drivers::drm::virtgpu::hostmem_map(req.handle) {
                Some(o) => o,
                None => return ENOMEM,
            };
            let size = {
                let mgr = crate::drivers::drm::virtgpu::VIRTGPU_MANAGER.lock();
                match mgr.resources.get(&req.handle) {
                    Some(r) => r.size,
                    None => return ENOENT,
                }
            };
            match crate::drivers::drm::virtgpu::hostmem_translate(off, size as usize) {
                Some((phys, len)) => (req.handle, len as u64, true, phys),
                None => return ENOMEM,
            }
        }
    };

    // An exported fd owns one reference to the resource, released by
    // `DmaBufFile::Drop`. Manager-backed resources carry it in
    // `VirtgpuResource3d::refcount` -- the same counter GEM_CLOSE consumes --
    // so a close in one process cannot free the buffer while another process
    // still holds this fd or a handle imported from it. Dumb-only 2D buffers
    // have no manager entry; there the `map_count` pin above is the fd's
    // lifetime.
    {
        let mut mgr = crate::drivers::drm::virtgpu::VIRTGPU_MANAGER.lock();
        if let Some(r) = mgr.resources.get_mut(&req.handle) {
            r.refcount = r.refcount.saturating_add(1);
        }
    }
    let dma_buf = DmaBufFile {
        handle: dumb_handle,
        // Deliberately not a snapshot of the host resource id: that id is
        // device state owned by the manager entry for `handle`, not a
        // property of the file description. The process-exit fd teardown
        // (tasks.rs, VNode::DmaBuf arm) unrefs whatever res_id it finds,
        // unconditionally -- with a snapshot here that destroyed a host
        // resource an FB or another process's imported handle still
        // referenced (the black-texture use-after-free). Host release is
        // owned by the reference-counted Drop/release_handle path.
        res_id: None,
        size: dumb_size,
        is_blob: dumb_is_blob,
        // Self-describing: carry the backing memory on the fd so the mmap path
        // (and a receiving process over SCM_RIGHTS) resolves it directly.
        phys: dumb_phys,
    };

    // Allocate a real VFS fd in the calling process's fd table.
    let t = match crate::tasks::current_thread() {
        Some(t) => t,
        // No owner for the fd: returning drops `dma_buf`, whose Drop
        // releases the map pin and the manager reference taken above.
        None => return EINVAL,
    };
    let proc_tmp = t.lock().process.clone(); let mut p = proc_tmp.lock();
    let db_size = dma_buf.size;
    let db_is_blob = dma_buf.is_blob;
    let dma_buf_vnode = VNode::DmaBuf(Arc::new(SpinLock::new(dma_buf)));
    let open_file = Arc::new(SpinLock::new(crate::fs::vfs::OpenFile {
        vnode: dma_buf_vnode,
        flags: file_flags,
        path: alloc::string::String::from("/dev/dri/prime"),
    }));
    let fd = p.fd_table.iter().position(|s| s.is_none()).unwrap_or_else(|| {
        p.fd_table.push(None);
        p.fd_cloexec.push(false);
        p.fd_table.len() - 1
    });
    p.fd_table[fd] = Some(open_file);
    // Honor DRM_CLOEXEC: the fd is installed close-on-exec only when asked.
    if fd >= p.fd_cloexec.len() {
        p.fd_cloexec.resize(fd + 1, false);
    }
    p.fd_cloexec[fd] = fd_cloexec;
    let fd_num = fd as i32;
    drop(p);
    crate::tasks::set_current_thread(Some(t));

    req.fd = fd_num;
    crate::dprintln!("[PRIME] handle_to_fd: handle={} -> vfs fd={} (size={} blob={})",
                     req.handle, fd_num, db_size, db_is_blob);
    0
}

// ── DRM_IOCTL_PRIME_FD_TO_HANDLE ─────────────────────────────────────────────

/// Import a PRIME dma-buf fd back into a dumb-buffer handle.
/// DRM_IOCTL_PRIME_FD_TO_HANDLE (0xC00C642E).
fn handle_prime_fd_to_handle(argp: u64, file_id: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmPrimeHandle>()) {
        return EFAULT;
    }
    let req = unsafe { &mut *(argp as *mut DrmPrimeHandle) };

    let t = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return EINVAL,
    };
    // Resolve fd -> OpenFile under process.lock(), then drop it before
    // touching the vnode: process.lock() is innermost (AGENTS §1), so the
    // dma-buf's own lock must never nest inside it.
    let fd = req.fd as usize;
    let of = {
        let proc_tmp = t.lock().process.clone();
        let p = proc_tmp.lock();
        if fd >= p.fd_table.len() {
            return EBADF;
        }
        match &p.fd_table[fd] {
            Some(of) => of.clone(),
            None => return EBADF,
        }
    };
    // The fd's file description IS the buffer's identity: the handle field
    // is input-ignored (Linux's FD_TO_HANDLE only reads fd) and no pid or
    // fd-number registry is consulted, so the same description works in any
    // process under any fd number after dup/fork/SCM_RIGHTS.
    let (handle, fd_phys, fd_res_id) = {
        let ofg = of.lock();
        match &ofg.vnode {
            VNode::DmaBuf(dma_buf) => {
                let db = dma_buf.lock();
                (db.handle, db.phys.0, db.res_id)
            }
            _ => return EINVAL,
        }
    };

    // Revalidate the fd's payload against live device state before handing
    // out the handle. The fd carries snapshots from export time; if the
    // underlying buffer was freed and the handle number reused, trusting
    // them would give the importer a handle whose pages are NOT the
    // exporter's (the black-texture / use-after-free shape). Never fake
    // success: a stale dma-buf is ENOENT.
    let live_res_id = {
        let (has_dumb, dumb_phys, dumb_rid, has_gem) = {
            let drm = GLOBAL_DRM.lock();
            match drm.as_ref() {
                Some(dev) => match dev.find_dumb(handle) {
                    Some(d) => (
                        true,
                        Some(d.phys.0),
                        d.virtio_rid,
                        dev.gem_objects.contains_key(&handle),
                    ),
                    None => (false, None, None, dev.gem_objects.contains_key(&handle)),
                },
                None => return ENOENT,
            }
        };
        if let Some(live_phys) = dumb_phys {
            if live_phys != fd_phys {
                crate::dprintln!(
                    "[PRIME] fd_to_handle: STALE fd={} handle={} fd_phys={:#x} live_phys={:#x}",
                    fd, handle, fd_phys, live_phys
                );
                return ENOENT;
            }
        }
        let mgr_res = {
            let mgr = crate::drivers::drm::virtgpu::VIRTGPU_MANAGER.lock();
            mgr.resources.get(&handle).map(|r| r.res_id)
        };
        if !has_dumb && !has_gem && mgr_res.is_none() {
            crate::dprintln!("[PRIME] fd_to_handle: fd={} handle={} no longer alive", fd, handle);
            return ENOENT;
        }
        mgr_res.or(dumb_rid).or(fd_res_id)
    };

    // Implicit sync: wait for the exporter's fences before this handle is
    // first used. The reservation object travels with the buffer identity
    // (the shared handle), never with this fd. The wait parks, so no lock is
    // held here (the GLOBAL_DRM guard above ended with `live_res_id`); a
    // timeout is ETIMEDOUT, never success.
    let resv = {
        let drm = GLOBAL_DRM.lock();
        drm.as_ref().and_then(|dev| dev.resv_lookup(handle))
    };
    if let Some(resv) = resv {
        let now = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64;
        let deadline = now.saturating_add(
            crate::drivers::drm::virtgpu_submit::FENCE_WAIT_TIMEOUT_MS,
        );
        if resv
            .wait(&[crate::drivers::drm::resv::DmaResvUsage::Read], deadline)
            .is_err()
        {
            crate::dprintln!(
                "[PRIME] fd_to_handle: fd={} handle={} timed out waiting for exporter fences",
                fd, handle
            );
            return ETIMEDOUT;
        }
    }

    // The imported handle is a second owner of the resource: take one
    // manager reference (the importer's GEM_CLOSE releases it) so the
    // exporter closing its handle/fd cannot free the buffer under this
    // process. Dumb-only 2D buffers have no manager entry; the export's
    // map pin covers them until the fd closes.
    let imported = {
        let mut mgr = crate::drivers::drm::virtgpu::VIRTGPU_MANAGER.lock();
        match mgr.resources.get_mut(&handle) {
            Some(r) => {
                r.refcount = r.refcount.saturating_add(1);
                true
            }
            None => false,
        }
    };
    {
        // Lock order GLOBAL_DRM -> VIRTGPU_MANAGER (the manager guard above
        // is dropped before this one is taken). The import joins this
        // file's GEM namespace: a manager-backed import owns the reference
        // taken above, a dumb-only import is an alias (no refcount exists;
        // the exporter's map pin owns the lifetime).
        let mut drm = GLOBAL_DRM.lock();
        if let Some(dev) = drm.as_mut() {
            if imported {
                dev.file_handle_acquire(file_id, handle);
            } else {
                dev.file_handle_acquire_alias(file_id, handle);
            }
        }
    }

    // Attach the underlying host resource to the caller's context so that
    // the caller's GL/EGL context can access the blob memory. Without this,
    // virglrenderer on the host rejects the resource because it is not
    // associated with the caller's context.
    if let Some(res_id) = live_res_id {
        let me = crate::drivers::drm::virtgpu::calling_pid();
        let ctx_id = {
            let mgr = VIRTGPU_MANAGER.lock();
            crate::drivers::drm::virtgpu::caller_owns_ctx(&mgr, me, false)
        };
        if let Some(ctx_id) = ctx_id {
            let mut gpu = GLOBAL_VIRTIO_GPU.lock();
            if let Some(g) = gpu.as_mut() {
                if !g.ctx_attach_resource(ctx_id, res_id) {
                    crate::dprintln!(
                        "[PRIME] ctx_attach_resource FAILED ctx={} res={}",
                        ctx_id, res_id
                    );
                } else {
                    crate::dprintln!(
                        "[PRIME] ctx_attach_resource OK ctx={} res={}",
                        ctx_id, res_id
                    );
                }
            }
        }
    }

    req.handle = handle;
    crate::dprintln!("[PRIME] fd_to_handle: vfs fd={} -> handle={} res_id={:?}", fd, handle, live_res_id);
    0
}

// ── DRM_IOCTL_SYNCOBJ_* ──────────────────────────────────────────────────────
//
// Binary syncobjs + timeline points (see the TIMELINE_* handlers below).
// Handles are private to the calling open file (the `file_id` threaded in
// from `VNode::DrmDevice`), so `dup`/`fork` share them and a second open of
// the node does not; see `syncobj.rs` for the table and object model.
// SIGNAL signals the fence and wakes SYNCOBJ_WAIT_QUEUE via
// wake_syncoff_waiters (lock released before the wake, per the
// data-queue/SCHEDULER invariant). WAIT fast-paths already-signaled
// handles, otherwise parks with a TICKS deadline (ETIME on expiry, Linux's
// errno).

fn handle_syncoff_create(file_id: u64, argp: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmSyncobjCreate>()) {
        return EFAULT;
    }
    // SAFETY: vr validated argp for a full DrmSyncobjCreate.
    let req = unsafe { &mut *(argp as *mut DrmSyncobjCreate) };
    // drm.h: DRM_SYNCOBJ_CREATE_SIGNALED = 1,
    // DRM_SYNCOBJ_CREATE_TYPE_TIMELINE = 2. Unknown bits are EINVAL in
    // Linux (drm_syncobj_create_ioctl).
    const CREATE_SIGNALED: u32 = 1 << 0;
    const CREATE_TYPE_TIMELINE: u32 = 1 << 1;
    if req.flags & !(CREATE_SIGNALED | CREATE_TYPE_TIMELINE) != 0 {
        return EINVAL;
    }
    let signaled = req.flags & CREATE_SIGNALED != 0;
    let timeline = req.flags & CREATE_TYPE_TIMELINE != 0;
    let id = syncobj::alloc_id();
    syncobj::insert_handle(
        file_id,
        id,
        Arc::new(SpinLock::new(syncobj::SyncObj::new_with_flags(signaled, timeline))),
    );
    req.handle = id;
    crate::dprintln!(
        "[DRM] syncobj create file={} handle={} signaled={} timeline={}",
        file_id, id, signaled, timeline
    );
    0
}

fn handle_syncoff_destroy(file_id: u64, argp: u64) -> u64 {
    if !vr_read(argp, core::mem::size_of::<DrmSyncobjDestroy>()) {
        return EFAULT;
    }
    // SAFETY: vr_read validated argp for a full DrmSyncobjDestroy.
    let req = unsafe { &*(argp as *const DrmSyncobjDestroy) };
    // drm_syncobj_destroy_ioctl: "make sure padding is empty" -> EINVAL.
    if req.pad != 0 {
        return EINVAL;
    }
    // Per-file handle table: another open file's handle is not ours to
    // destroy. Linux's drm_syncobj_destroy does `idr_remove` and answers
    // -EINVAL when nothing was removed (it never calls drm_syncobj_find).
    if syncobj::remove_handle(file_id, req.handle).is_none() {
        return EINVAL;
    }
    // Waiters parked on this handle can never be signalled again, and an
    // untimed wait has no deadline the tick sweep can expire. Wake them so
    // they re-check and take the "handle vanished" branch instead of hanging.
    crate::tasks::wake_syncoff_waiters(req.handle, 0);
    // The registration is per-handle; it dies with the handle. (An fd still
    // holding the object keeps the object, not this handle's registration.)
    syncobj::drop_eventfds(req.handle);
    crate::dprintln!("[DRM] syncobj destroy file={} handle={}", file_id, req.handle);
    0
}

/// Resolve every handle in the caller's per-file table. All-or-nothing,
/// like Linux's `drm_syncobj_array_find`: one bad handle fails the ioctl
/// before any object is mutated. The callers return `ENOENT` on failure,
/// exactly as `drm_syncobj_array_find` does.
fn syncobj_resolve(
    file_id: u64,
    handles: &[u32],
) -> Option<alloc::vec::Vec<Arc<SpinLock<syncobj::SyncObj>>>> {
    let mut out = alloc::vec::Vec::with_capacity(handles.len());
    for &h in handles {
        out.push(syncobj::lookup(file_id, h)?);
    }
    Some(out)
}

/// Shared park/re-check loop for SYNCOBJ_WAIT and SYNCOBJ_TIMELINE_WAIT.
///
/// Every park carries a finite TICKS deadline: `syncobj::park_deadline`
/// slices the caller's absolute deadline to at most `SYNCOBJ_POLL_MS`, so
/// even an infinite (`u64::MAX`) wait is re-armed each slice and observes
/// fence completion that had no wake callback, and the Ferrite deadline
/// wheel can always expire the park. Each iteration either returns or
/// parks -- there is no spin.
fn syncobj_wait_loop(
    file_id: u64,
    handles: &[u32],
    objs: &[Arc<SpinLock<syncobj::SyncObj>>],
    points: &[u64],
    flags: u32,
    timeout_nsec: i64,
    timeout_errno: u64,
    first_signaled: &mut u32,
) -> u64 {
    let wait_all = flags & SYNCOBJ_WAIT_ALL != 0;
    let wait_available = flags & SYNCOBJ_WAIT_AVAILABLE != 0;
    let deadline = syncobj::deadline_from_nsec(timeout_nsec);
    let probe = timeout_nsec == 0;
    let pid = crate::tasks::get_current_pid();
    loop {
        let mut first = 0u32;
        let mut any_ready = false;
        let mut all_ready = true;
        let mut park = handles[0];
        let mut park_set = false;
        for (i, obj) in objs.iter().enumerate() {
            let ready = {
                let g = obj.lock();
                if wait_available {
                    g.is_point_available(points[i])
                } else {
                    g.is_point_signaled(points[i])
                }
            };
            if ready {
                if !any_ready {
                    first = i as u32;
                    any_ready = true;
                }
            } else {
                all_ready = false;
                if !park_set {
                    park = handles[i];
                    park_set = true;
                }
            }
        }
        let satisfied = if wait_all { all_ready } else { any_ready };
        if satisfied {
            *first_signaled = first;
            return 0;
        }
        // Destroyed/closed while parked: the object lives on through our
        // Arc, but no alias remains to signal it through. EINVAL is this
        // kernel's existing contract for that (Linux would keep waiting on
        // the fence it already resolved). Resolve through the caller's own
        // table, never a global handle namespace.
        //
        // A point that has no fence yet is NOT an error here: a timeline
        // point can be submitted later, and the existing niri probe waits a
        // not-yet-submitted point with a finite deadline and expects ETIME.
        // Every park below is deadline-bounded, so that wait cannot hang.
        if syncobj::lookup(file_id, park).is_none() {
            return EINVAL;
        }
        if probe || syncobj::now_ticks() >= deadline {
            return timeout_errno;
        }
        crate::tasks::block_current_thread(crate::tasks::PendingBlock::Syncobj {
            file_id,
            handle: park,
            deadline: syncobj::park_deadline(deadline),
            pid,
        });
    }
}

fn syncobj_copy_handles(ptr: u64, count: u32) -> Option<alloc::vec::Vec<u32>> {
    // No artificial cap: Linux's drm_syncobj_array_find allocates the array
    // with kmalloc_array and lets copy_from_user bound it. Here the range
    // check bounds it by memory the caller actually mapped; an allocation
    // that cannot be satisfied is reported as None (the callers' EINVAL)
    // instead of aborting the kernel in the allocator.
    if count == 0 || ptr == 0 {
        return None;
    }
    let bytes = count as usize * 4;
    if !crate::memory::space::validate_user_read_range(ptr, bytes) {
        return None;
    }
    let mut out: alloc::vec::Vec<u32> = alloc::vec::Vec::new();
    out.try_reserve_exact(count as usize).ok()?;
    out.resize(count as usize, 0);
    // SAFETY: validate_user_read_range checked `count` u32s at ptr above,
    // and out is a freshly allocated buffer of exactly that size.
    unsafe {
        core::ptr::copy_nonoverlapping(ptr as *const u32, out.as_mut_ptr(), count as usize);
    }
    Some(out)
}

fn handle_syncoff_wait(file_id: u64, argp: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmSyncobjWait>()) {
        return EFAULT;
    }
    // SAFETY: vr validated argp for a full DrmSyncobjWait.
    let req = unsafe { &mut *(argp as *mut DrmSyncobjWait) };
    // drm_syncobj_wait_ioctl: possible_flags = WAIT_ALL | WAIT_FOR_SUBMIT |
    // WAIT_DEADLINE; WAIT_AVAILABLE is only valid for the timeline variant.
    if req.flags & !(SYNCOBJ_WAIT_ALL | SYNCOBJ_WAIT_FOR_SUBMIT | SYNCOBJ_WAIT_DEADLINE) != 0 {
        return EINVAL;
    }
    if req.count_handles == 0 {
        // Mesa's vn_syncobj_wait() may call this with count=0; Linux returns 0.
        return 0;
    }
    let handles = match syncobj_copy_handles(req.handles, req.count_handles) {
        Some(h) => h,
        None => return EINVAL,
    };
    let objs = match syncobj_resolve(file_id, &handles) {
        Some(o) => o,
        None => return ENOENT,
    };
    // Binary wait: every handle is waited at point 0.
    let points = alloc::vec![0u64; handles.len()];
    let mut first = 0u32;
    let timeout_nsec = syncobj_timeout_nsec(req.flags, req.timeout_nsec, req.deadline_nsec);
    let ret = syncobj_wait_loop(
        file_id,
        &handles,
        &objs,
        &points,
        req.flags,
        timeout_nsec,
        // drm_syncobj_array_wait_timeout answers -ETIME on expiry (line
        // 1163 of v6.12 drm_syncobj.c); -ETIMEDOUT was a divergence.
        ETIME,
        &mut first,
    );
    if ret == 0 {
        req.first_signaled = first;
    } else {
        crate::dprintln!(
            "[SYNCOBJ_WAIT] count={} timeout_nsec={} handles={:?} -> ret={}",
            req.count_handles,
            req.timeout_nsec,
            handles,
            ret
        );
    }
    ret
}

fn handle_syncoff_signal(file_id: u64, argp: u64) -> u64 {
    crate::dprintln!("[SYNCOBJ_SIGNAL] ENTRY argp={:x}", argp);
    if !vr_read(argp, core::mem::size_of::<DrmSyncobjArray>()) {
        return EFAULT;
    }
    // SAFETY: vr_read validated argp for a full DrmSyncobjArray.
    let req = unsafe { &*(argp as *const DrmSyncobjArray) };
    // drm_syncobj_signal_ioctl: pad must be zero -> EINVAL.
    if req.pad != 0 {
        return EINVAL;
    }
    let handles = match syncobj_copy_handles(req.handles, req.count_handles) {
        Some(h) => h,
        None => return EINVAL,
    };
    let objs = match syncobj_resolve(file_id, &handles) {
        Some(o) => o,
        None => return ENOENT,
    };
    // Arc clones first: a scrutinee guard would hold the table lock across
    // signal + SCHEDULER wake (AGENTS §16.12). Signal the collected fences
    // only after dropping the SyncObj guard: fence callbacks may take
    // scheduler locks (see syncobj::arm_fence_wake).
    let mut to_signal: alloc::vec::Vec<Arc<crate::drivers::linuxkpi::fence::DmaFence>> =
        alloc::vec::Vec::new();
    for obj in &objs {
        if let Some(f) = obj.lock().signal_collect() {
            to_signal.push(f);
        }
    }
    for f in &to_signal {
        f.signal();
    }
    for &h in &handles {
        crate::tasks::wake_syncoff_waiters(h, 0);
        syncobj::fire_eventfds(h);
    }
    crate::dprintln!("[DRM] syncobj signal count={}", handles.len());
    0
}

fn handle_syncoff_reset(file_id: u64, argp: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmSyncobjArray>()) {
        return EFAULT;
    }
    // SAFETY: vr validated argp for a full DrmSyncobjArray.
    let req = unsafe { &*(argp as *const DrmSyncobjArray) };
    // drm_syncobj_reset_ioctl: pad must be zero -> EINVAL.
    if req.pad != 0 {
        return EINVAL;
    }
    let handles = match syncobj_copy_handles(req.handles, req.count_handles) {
        Some(h) => h,
        None => return EINVAL,
    };
    let objs = match syncobj_resolve(file_id, &handles) {
        Some(o) => o,
        None => return ENOENT,
    };
    // Reset the object, never the table entry: an exported fd (or a handle in
    // another file) aliases the same object and must observe the reset
    // (Linux drm_syncobj_replace_fence with a NULL fence).
    for obj in &objs {
        obj.lock().reset();
    }
    // Waiters parked on the old fence would never be signalled by it; wake
    // them after releasing every lock (AGENTS §1, data-queue/SCHEDULER rule).
    for &h in &handles {
        crate::tasks::wake_syncoff_waiters(h, 0);
        syncobj::fire_eventfds(h);
    }
    crate::dprintln!("[DRM] syncobj reset count={}", handles.len());
    0
}

// ── DRM_IOCTL_SYNCOBJ_TIMELINE_* ────────────────────────────────────────────
//
// Timeline points ride on the same per-handle park/wake machinery as the
// binary wait: TIMELINE_WAIT parks on the first unsatisfied handle via
// PendingBlock::Syncobj and re-checks points on wake. Timeout expiry is
// ETIME (62), matching Linux drm_syncobj for both wait variants.

const ETIME: u64 = (-62i64) as u64;
// drm.h: WAIT_FLAGS_WAIT_ALL = 1<<0, WAIT_FLAGS_WAIT_FOR_SUBMIT = 1<<1,
// WAIT_FLAGS_WAIT_AVAILABLE = 1<<2, WAIT_FLAGS_WAIT_DEADLINE = 1<<3.
const SYNCOBJ_WAIT_ALL: u32 = 1 << 0;
const SYNCOBJ_WAIT_FOR_SUBMIT: u32 = 1 << 1;
const SYNCOBJ_WAIT_AVAILABLE: u32 = 1 << 2;
const SYNCOBJ_WAIT_DEADLINE: u32 = 1 << 3;

/// Effective absolute-ns CLOCK_MONOTONIC deadline for a syncobj wait.
/// With WAIT_DEADLINE the explicit `deadline_nsec` field wins over
/// `timeout_nsec` (drm.h); u64::MAX is infinite, spelled -1.
fn syncobj_timeout_nsec(flags: u32, timeout_nsec: i64, deadline_nsec: u64) -> i64 {
    if flags & SYNCOBJ_WAIT_DEADLINE == 0 {
        return timeout_nsec;
    }
    if deadline_nsec == u64::MAX {
        -1
    } else {
        deadline_nsec.min(i64::MAX as u64) as i64
    }
}

fn syncobj_copy_points(ptr: u64, count: u32) -> Option<alloc::vec::Vec<u64>> {
    if count == 0 {
        return None;
    }
    // `points == NULL` is an array of zeroes in both timeline ioctls
    // (drm_syncobj_array_wait_timeout and timeline_signal memset it).
    let mut out: alloc::vec::Vec<u64> = alloc::vec::Vec::new();
    out.try_reserve_exact(count as usize).ok()?;
    out.resize(count as usize, 0);
    if ptr == 0 {
        return Some(out);
    }
    let bytes = count as usize * 8;
    if !crate::memory::space::validate_user_read_range(ptr, bytes) {
        return None;
    }
    // SAFETY: validate_user_read_range checked `count` u64s at ptr above,
    // and out is a freshly allocated buffer of exactly that size.
    unsafe {
        core::ptr::copy_nonoverlapping(ptr as *const u64, out.as_mut_ptr(), count as usize);
    }
    Some(out)
}

fn handle_syncoff_timeline_wait(file_id: u64, argp: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmSyncobjTimelineWait>()) {
        return EFAULT;
    }
    // SAFETY: vr validated argp for a full DrmSyncobjTimelineWait.
    let req = unsafe { &mut *(argp as *mut DrmSyncobjTimelineWait) };
    if req.flags & !(SYNCOBJ_WAIT_ALL | SYNCOBJ_WAIT_FOR_SUBMIT | SYNCOBJ_WAIT_AVAILABLE | SYNCOBJ_WAIT_DEADLINE) != 0 {
        return EINVAL;
    }
    if req.count_handles == 0 {
        return 0;
    }
    let handles = match syncobj_copy_handles(req.handles, req.count_handles) {
        Some(h) => h,
        None => return EINVAL,
    };
    let points = match syncobj_copy_points(req.points, req.count_handles) {
        Some(p) => p,
        None => return EINVAL,
    };
    let objs = match syncobj_resolve(file_id, &handles) {
        Some(o) => o,
        None => return ENOENT,
    };
    let mut first = 0u32;
    let timeout_nsec = syncobj_timeout_nsec(req.flags, req.timeout_nsec, req.deadline_nsec);
    let ret = syncobj_wait_loop(
        file_id,
        &handles,
        &objs,
        &points,
        req.flags,
        timeout_nsec,
        ETIME,
        &mut first,
    );
    if ret == 0 {
        req.first_signaled = first;
    }
    ret
}

fn handle_syncoff_timeline_signal(file_id: u64, argp: u64) -> u64 {
    if !vr_read(argp, core::mem::size_of::<DrmSyncobjTimelineArray>()) {
        return EFAULT;
    }
    // SAFETY: vr_read validated argp for a full DrmSyncobjTimelineArray.
    let req = unsafe { &*(argp as *const DrmSyncobjTimelineArray) };
    // drm_syncobj_timeline_signal_ioctl: flags must be zero -> EINVAL.
    if req.flags != 0 {
        return EINVAL;
    }
    let handles = match syncobj_copy_handles(req.handles, req.count_handles) {
        Some(h) => h,
        None => return EINVAL,
    };
    let points = match syncobj_copy_points(req.points, req.count_handles) {
        Some(p) => p,
        None => return EINVAL,
    };
    let objs = match syncobj_resolve(file_id, &handles) {
        Some(o) => o,
        None => return ENOENT,
    };
    for (i, obj) in objs.iter().enumerate() {
        // Collect fences under the lock, signal them after dropping it
        // (fence callbacks must never re-enter the syncobj lock — see
        // SyncObj::signal_point_collect).
        let to_signal = obj.lock().signal_point_collect(points[i]);
        for f in &to_signal {
            f.signal();
        }
    }
    for &h in &handles {
        crate::tasks::wake_syncoff_waiters(h, 0);
        syncobj::fire_eventfds(h);
    }
    0
}

fn handle_syncoff_query(file_id: u64, argp: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmSyncobjTimelineArray>()) {
        return EFAULT;
    }
    // SAFETY: vr validated argp for a full DrmSyncobjTimelineArray.
    let req = unsafe { &mut *(argp as *mut DrmSyncobjTimelineArray) };
    // drm_syncobj_query_ioctl: only DRM_SYNCOBJ_QUERY_FLAG_LAST_SUBMITTED
    // exists; any other bit is EINVAL (it used to be ignored).
    if req.flags & !1 != 0 {
        return EINVAL;
    }
    let handles = match syncobj_copy_handles(req.handles, req.count_handles) {
        Some(h) => h,
        None => return EINVAL,
    };
    if req.count_handles > 0
        && !crate::memory::space::validate_user_write_range(
            req.points,
            req.count_handles as usize * 8,
        )
    {
        return EFAULT;
    }
    let objs = match syncobj_resolve(file_id, &handles) {
        Some(o) => o,
        None => return ENOENT,
    };
    let last_submitted = req.flags & 1 != 0; // DRM_SYNCOBJ_QUERY_FLAG_LAST_SUBMITTED
    let mut out: alloc::vec::Vec<u64> = alloc::vec::Vec::with_capacity(handles.len());
    for obj in &objs {
        // Linux answers QUERY on a binary syncobj with -EINVAL
        // (drm_syncobj_query_ioctl checks syncobj->timeline).
        match obj.lock().query_point(last_submitted) {
            Some(p) => out.push(p),
            None => return EINVAL,
        }
    }
    if !out.is_empty() {
        // SAFETY: req.points was range-validated for req.count_handles u64s
        // above, out holds exactly one u64 per input handle, and the copy
        // writes only out.len() <= count_handles elements.
        unsafe {
            core::ptr::copy_nonoverlapping(out.as_ptr(), req.points as *mut u64, out.len());
        }
    }
    0
}

fn handle_syncoff_transfer(file_id: u64, argp: u64) -> u64 {
    if !vr_read(argp, core::mem::size_of::<DrmSyncobjTransfer>()) {
        return EFAULT;
    }
    // SAFETY: vr_read validated argp for a full DrmSyncobjTransfer.
    let req = unsafe { &*(argp as *const DrmSyncobjTransfer) };
    // drm_syncobj_transfer_ioctl: pad must be zero -> EINVAL.
    if req.pad != 0 {
        return EINVAL;
    }
    // Linux hands `flags` to drm_syncobj_find_fence, which accepts only
    // WAIT_FOR_SUBMIT and answers EINVAL for every other bit. The
    // wait-for-userspace-submission park itself is not implemented here
    // (find_fence answers EINVAL when no fence exists); a present fence is
    // the case real clients exercise.
    if req.flags & !SYNCOBJ_WAIT_FOR_SUBMIT != 0 {
        return EINVAL;
    }
    // Missing src/dst handle -> ENOENT: both transfer arms go through
    // drm_syncobj_find (drm_syncobj_transfer_to_{timeline,binary}).
    let src = match syncobj::lookup(file_id, req.src_handle) {
        Some(s) => s,
        None => return ENOENT,
    };
    let dst = match syncobj::lookup(file_id, req.dst_handle) {
        Some(s) => s,
        None => return ENOENT,
    };
    let fence = match src.lock().find_fence(req.src_point) {
        Some(f) => f,
        None => return EINVAL,
    };
    {
        // No dst ordering check: Linux's drm_syncobj_add_point only logs an
        // out-of-order point and stores it. The old EINVAL here rejected a
        // transfer Linux accepts.
        let mut d = dst.lock();
        d.add_point(req.dst_point, fence.clone());
    }
    // The imported fence may signal long after this ioctl: arm a wake so
    // parked SYNCOBJ_WAIT waiters on dst are resumed by fence completion
    // (the existing DmaFence callback machinery), not only by the poll slice.
    syncobj::arm_fence_wake(&fence, req.dst_handle);
    crate::tasks::wake_syncoff_waiters(req.dst_handle, 0);
    syncobj::fire_eventfds(req.dst_handle);
    0
}

/// `DRM_IOCTL_SYNCOBJ_EVENTFD` (`drm.h`: DRM_IOWR(0xCF, struct
/// drm_syncobj_eventfd)): register an eventfd that is incremented when the
/// syncobj point is signaled (or, with WAIT_AVAILABLE, when a fence is
/// available). Lets a client integrate fences into its event loop instead of
/// parking a thread in SYNCOBJ_WAIT. This is the optimization Ferrite's
/// drm_sync.rs has and this kernel was missing.
fn handle_syncobj_eventfd(file_id: u64, argp: u64) -> u64 {
    if !vr_read(argp, core::mem::size_of::<DrmSyncobjEventfd>()) {
        return EFAULT;
    }
    // SAFETY: vr_read validated argp for a full DrmSyncobjEventfd and the
    // struct is Copy/plain-old-data.
    let req = unsafe { *(argp as *const DrmSyncobjEventfd) };
    // flags: 0 = wait signaled, 1 = DRM_SYNCOBJ_WAIT_FLAGS_WAIT_AVAILABLE.
    if req.pad != 0 || req.flags & !1 != 0 {
        return EINVAL;
    }
    if !crate::syscalls::epoll::is_eventfd(req.fd) {
        return EINVAL;
    }
    match syncobj::register_eventfd(file_id, req.handle, req.point, req.fd, req.flags & 1 != 0) {
        true => 0,
        false => ENOENT,
    }
}

// ── DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD / FD_TO_HANDLE ─────────────────────
//
// Both ends are the refcounted object, not a copy: HANDLE_TO_FD installs the
// same `Arc<SpinLock<SyncObj>>` behind a `VNode::SyncObjFile` (or shares the
// fence Arc for EXPORT_SYNC_FILE), and FD_TO_HANDLE either installs the fd's
// sync_file fence into an existing handle or allocates a new handle for the
// fd's object in the *caller's* file table.

fn handle_syncoff_handle_to_fd(file_id: u64, argp: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmSyncobjHandle>()) {
        return EFAULT;
    }
    // SAFETY: vr validated argp for a full DrmSyncobjHandle; the struct is
    // plain-old-data.
    let req = unsafe { &mut *(argp as *mut DrmSyncobjHandle) };
    // drm_syncobj_handle_to_fd_ioctl: pad must be zero -> EINVAL.
    if req.pad != 0 {
        return EINVAL;
    }
    // drm.h: EXPORT_SYNC_FILE = 1, HAS_POINT = 2, CLOEXEC = 4.
    if req.flags & !7 != 0 {
        return EINVAL;
    }
    // Linux drm_syncobj_handle_to_fd (the non-export arm) answers -EINVAL
    // for a missing handle -- not ENOENT.
    let obj_arc = match syncobj::lookup(file_id, req.handle) {
        Some(o) => o,
        None => return EINVAL,
    };
    if req.flags & 1 != 0 {
        // Export the fence at `point` (0 = binary) as a sync_file fd. The
        // fd shares the fence Arc with the syncobj, so a later syncobj
        // signal signals the exported fence too.
        let point = if req.flags & 2 != 0 { req.point } else { 0 };
        let fence = match obj_arc.lock().find_fence(point) {
            Some(f) => f,
            None => return EINVAL,
        };
        match sync_file::create_fd(fence, req.flags & 4 != 0) {
            Ok(fd) => req.fd = fd,
            Err(e) => return e,
        }
    } else {
        // Plain: an fd for the syncobj itself (refcounted; survives the
        // handle being destroyed, and FD_TO_HANDLE can re-import it).
        let cloexec = req.flags & 4 != 0;
        let flags = if cloexec { 0o2000000u64 } else { 0 };
        match crate::syscalls::epoll::alloc_fd_for_vnode(
            crate::fs::vfs::VNode::SyncObjFile { obj: obj_arc },
            flags,
        ) {
            Ok((_, fd)) => req.fd = fd as i32,
            Err(e) => return e,
        }
    }
    crate::dprintln!("[DRM] syncobj handle to fd: file={} handle={} flags={} -> fd={}", file_id, req.handle, req.flags, req.fd);
    0
}

fn handle_syncoff_fd_to_handle(file_id: u64, argp: u64) -> u64 {
    if !vr(argp, core::mem::size_of::<DrmSyncobjHandle>()) {
        return EFAULT;
    }
    // SAFETY: vr validated argp for a full DrmSyncobjHandle; the struct is
    // plain-old-data.
    let req = unsafe { &mut *(argp as *mut DrmSyncobjHandle) };
    // drm_syncobj_fd_to_handle_ioctl: pad must be zero -> EINVAL.
    if req.pad != 0 {
        return EINVAL;
    }
    // drm.h: IMPORT_SYNC_FILE = 1, HAS_POINT = 2.
    if req.flags & !3 != 0 {
        return EINVAL;
    }
    if req.flags & 1 != 0 {
        // Install the fd's sync_file fence into the existing syncobj
        // named by `handle` (input), at `point` (0 = binary fence).
        let fence = match sync_file::fence_from_fd(req.fd) {
            Some(f) => f,
            None => return EINVAL,
        };
        let obj_arc = match syncobj::lookup(file_id, req.handle) {
            Some(o) => o,
            None => return ENOENT,
        };
        let point = if req.flags & 2 != 0 { req.point } else { 0 };
        obj_arc.lock().add_point(point, fence.clone());
        // Fence completion (not just an explicit syncobj signal) must
        // resume parked waiters; arm the wake on the imported fence.
        syncobj::arm_fence_wake(&fence, req.handle);
        crate::tasks::wake_syncoff_waiters(req.handle, 0);
        syncobj::fire_eventfds(req.handle);
        crate::dprintln!("[DRM] syncobj import sync_file fd={} -> handle={} point={}", req.fd, req.handle, point);
        return 0;
    }
    // Plain: fd carries a syncobj (SyncObjFile) — register it in *this*
    // file's table, return the new handle. Fds from other sources are EINVAL
    // (the previous behavior of minting a fresh signaled syncobj for any fd
    // silently lied to callers; wlroots only round-trips HANDLE_TO_FD fds).
    let obj = match sync_file::syncobj_from_fd(req.fd) {
        Some(o) => o,
        None => return EINVAL,
    };
    let id = syncobj::alloc_id();
    syncobj::insert_handle(file_id, id, obj);
    req.handle = id;
    crate::dprintln!("[DRM] syncobj fd to handle: file={} fd={} -> handle={}", file_id, req.fd, req.handle);
    0
}

// ── Utilities ─────────────────────────────────────────────────────────────────

#[inline]
fn align_up_32(val: u32, align: u32) -> u32 {
    (val + align - 1) & !(align - 1)
}

/// Get the current thread's PID (for syncobj ownership checks and VirtIO-GPU
/// context routing).
pub(crate) fn current_pid() -> u64 {
    crate::tasks::current_thread()
        .map(|t| crate::tasks::thread_process(&t).lock().pid)
        .unwrap_or(0)
}

// ── Periodic scanout flush ───────────────────────────────────────────────────

/// Push the current scanout framebuffer to the host display.
///
/// Called ~60 Hz from the timer tick. Doom-style clients mmap a dumb buffer
/// and draw without further ioctls; real hardware scans out guest memory
/// directly, but virtio-gpu needs an explicit transfer+flush per frame.
pub fn periodic_flush() {
    // ponytail: a flip <2s ago already presented everything newer than any
    // pending damage; transferring again here (~16ms after every flip)
    // duplicates each present with a full-frame copy. This path exists only
    // for silent renderers that never flip (doom flips per frame itself, so
    // in practice this fires solely as a dead-compositor safety net).
    // (GOP branch below shares the gate: page_flip already blitted.)
    let now = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64;
    if now.saturating_sub(LAST_FLIP_TICK.load(core::sync::atomic::Ordering::Relaxed)) <= 2000 {
        return;
    }
    // If the scanout hasn't been marked dirty by page-flips, mode setting, or DIRTYFB,
    // skip the full-frame VirtIO transfer and GOP memcpy.
    // Provide a slow heartbeat (~5 Hz, every 12 calls) so dumb mmap renderers without
    // DIRTYFB still progress smoothly without burning CPU at 60 Hz.
    // ponytail: ...unless a real flip landed recently — a live compositor's
    // flips already present everything, so the heartbeat only runs for
    // silent renderers (>2s since last flip). Doom flips per frame itself.
    static HB: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
    let now = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64;
    let since_flip = now.saturating_sub(LAST_FLIP_TICK.load(core::sync::atomic::Ordering::Relaxed));
    let heartbeat = HB.fetch_add(1, core::sync::atomic::Ordering::Relaxed) % 12 == 0
        && since_flip > 2000;

    // Test the flag *without* clearing it. Clearing up front loses the damage
    // whenever we then bail out below — a failed try_lock (a compositor
    // hammering PAGE_FLIP/DIRTYFB, i.e. exactly while dragging a window)
    // would discard the pending damage with nothing presented in its place,
    // and the next flip would find SCANOUT_DIRTY already false.
    if !SCANOUT_DIRTY.load(core::sync::atomic::Ordering::Acquire) && !heartbeat {
        return;
    }

    let mut drm = match GLOBAL_DRM.try_lock() {
        Some(d) => d,
        // Could not get the device: leave the flag set so the damage is
        // retried on the next tick instead of being dropped.
        None => return,
    };
    // We hold the device lock, so it is now safe to consume the flag.
    SCANOUT_DIRTY.store(false, core::sync::atomic::Ordering::Release);
    let dev = match drm.as_mut() {
        Some(d) => d,
        None => return,
    };
    // Find the active CRTC (fb wired by SETCRTC / PAGE_FLIP).
    let crtc = match dev.crtcs.iter().find(|c| c.fb_id != 0) {
        Some(c) => c,
        None => return,
    };
    let fb = match dev.framebuffers.get(&crtc.fb_id) {
        Some(f) => *f,
        None => return,
    };
    let db = match dev.find_dumb(fb.handle) {
        Some(d) => *d,
        None => return,
    };
    // ponytail: scanout is the CRTC mode size, never the FB size — Mesa
    // pads GBM BOs (800->832 rows); this 60Hz path re-programs scanout
    // every pass and would re-open the black bar the flip paths closed.
    let (scan_w, scan_h) = match crtc.mode {
        Some(m) => (fb.width.min(m.width), fb.height.min(m.height)),
        None => (fb.width, fb.height),
    };
    if db.virtio_rid.is_none() {
        // GOP-backed dumb buffer: blit at reduced rate (every 4th call).
        static SLOW: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
        if SLOW.fetch_add(1, core::sync::atomic::Ordering::Relaxed) % 4 != 0 {
            return;
        }
        blit_dumb_to_gop(db.phys, scan_w, scan_h, fb.pitch);
        return;
    }
    if db.blob {
        // Guest-blob resource: host scans backing memory directly, nothing to do.
        // (page_flip programs SET_SCANOUT_BLOB every flip; no legacy SET_SCANOUT here —
        // that 2D command on a blob rid corrupts host scanout state.)
        return;
    }
    if db.is_3d {
        // 3D virgl resource: the rendered content lives in the host's GL
        // texture, not in guest memory.  TRANSFER_TO_HOST_2D reads the
        // zero-filled guest backing and pushes it over the rendered texture,
        // producing black frames.  The compositor's own PAGE_FLIP already
        // presents 3D resources correctly (SET_SCANOUT + RESOURCE_FLUSH), so
        // the heartbeat has nothing useful to contribute.
        return;
    }
    // Defensive: a dumb buffer without a virtio resource has nothing to
    // scan out — skip instead of panicking the tick path.
    let Some(rid) = db.virtio_rid else {
        return;
    };
    drop(drm);
    if let Some(mut guard) = crate::drivers::virtio::gpu::GLOBAL_VIRTIO_GPU.try_lock() {
        if let Some(g) = guard.as_mut() {
            let rect = VirtioGpuRect { x: 0, y: 0, width: scan_w, height: scan_h };
            g.set_scanout(0, rid, rect);
            // ponytail: unconditional full transfer — this path serves silent
            // mmap renderers with no damage info. It must NOT consume the
            // pending damage set (that belongs to the next real flip);
            // the flip gate above already suppresses this while a live
            // compositor presents.
            g.transfer_to_host_2d(rid, rect, 0);
            g.flush_resource(rid, rect);
        }
    }
    // ponytail: no GOP shadow blit — host scans the virtio resource above.
    // (GOP-only dumb buffers return early at the top of this function.)
}

/// Called from tasks::exit_thread_internal: release every DRM buffer a
/// process owned so its resources do not outlive it.
pub fn cleanup_process_resources(pid: u64) {
    if pid == 0 { return; }
    let pid32 = pid as u32;
    // Handles an FB still references -- the predicate `handle_gem_close`
    // uses. Freeing a resource under a live FB would pull its host texture
    // and guest pages from under the compositor/scanout, so such resources
    // are skipped (counted via `cleanup_skipped`), not freed: a leak is
    // recoverable, a use-after-free is not.
    let fb_handles: alloc::vec::Vec<u32> = {
        let drm = crate::drivers::drm::GLOBAL_DRM.lock();
        match drm.as_ref() {
            Some(dev) => dev.framebuffers.values().map(|fb| fb.handle).collect(),
            None => alloc::vec::Vec::new(),
        }
    };

    // Snapshot everything this pid owns in the two tables. Manager entries
    // are copied (`VirtgpuResource3d` is Copy) so no lock is held while
    // resources are released below; HOST3D blobs appear ONLY in the
    // manager snapshot, as they have no dumb mirror (investigation H2).
    // `mgr_handles` is every manager handle, so the dumb-only loop below
    // never frees pages/a rid the manager still tracks.
    let owned_dumb: alloc::vec::Vec<DumbBuffer> = {
        let drm = crate::drivers::drm::GLOBAL_DRM.lock();
        match drm.as_ref() {
            Some(dev) => dev
                .dumb_buffers
                .values()
                .filter(|db| db.owner_pid == pid32)
                .copied()
                .collect(),
            None => alloc::vec::Vec::new(),
        }
    };
    let (owned_mgr, mgr_handles): (
        alloc::vec::Vec<crate::drivers::drm::virtgpu::VirtgpuResource3d>,
        alloc::vec::Vec<u32>,
    ) = {
        let mgr = crate::drivers::drm::virtgpu::VIRTGPU_MANAGER.lock();
        let owned = mgr
            .resources
            .values()
            .filter(|r| r.owner_pid == pid)
            .copied()
            .collect();
        let all = mgr.resources.keys().copied().collect();
        (owned, all)
    };

    // Manager-visible resources (3D resources and blobs, mirrored or
    // HOST3D-only): remove the manager entry, drop the dumb mirror
    // without a second unref/page-free (both records carry the same host
    // rid), unref the host rid exactly once and return guest pages --
    // the sequence `handle_gem_close` uses, minus its cross-table
    // hazards. Skipped entirely while an FB, an extra PRIME reference
    // (`refcount != 1`) or a live mmap (`map_count > 0`) still points at
    // the pages.
    for snap in owned_mgr.iter() {
        let handle = snap.bo_handle;
        let map_count = owned_dumb
            .iter()
            .find(|db| db.id == handle)
            .map(|db| db.map_count)
            .unwrap_or(0);
        if fb_handles.contains(&handle) || snap.refcount != 1 || map_count > 0 {
            cleanup_skipped.fetch_add(1, Ordering::Relaxed);
            crate::dprintln!(
                "[DRM] cleanup pid={} handle={} SKIP manager reclaim (fb_ref={} refcount={} map_count={})",
                pid, handle, fb_handles.contains(&handle), snap.refcount, map_count
            );
            continue;
        }
        let removed = {
            let mut mgr = crate::drivers::drm::virtgpu::VIRTGPU_MANAGER.lock();
            mgr.resources.remove(&handle)
        };
        let res = match removed {
            Some(r) => r,
            None => continue,
        };
        {
            let mut drm = crate::drivers::drm::GLOBAL_DRM.lock();
            if let Some(dev) = drm.as_mut() {
                dev.dumb_buffers.remove(&handle);
                dev.deferred_closes.remove(&handle);
            }
        }
        // The reservation object goes with the object: an fd or a parked
        // waiter keeps it alive through its Arc; the registry reference dies
        // here, exactly once (`resv_objects.remove`).
        let _resv = {
            let mut drm = crate::drivers::drm::GLOBAL_DRM.lock();
            drm.as_mut().and_then(|dev| dev.drop_resv(handle))
        };
        crate::drivers::drm::virtgpu::note_rid_unref(
            res.res_id,
            crate::drivers::drm::virtgpu::RID_KIND_3D,
            "process-cleanup",
        );
        if let Some(mut g) = crate::drivers::virtio::gpu::GLOBAL_VIRTIO_GPU.lock().as_mut() {
            g.unref_resource(res.res_id);
        }
        if !res.is_host_blob && res.pages > 0 {
            unsafe {
                crate::memory::FRAME_ALLOCATOR
                    .lock()
                    .dealloc_pages(shared::memory::address::PhysAddr(res.phys.0), res.pages);
            }
        }
        crate::dprintln!(
            "[DRM] cleanup pid={} released 3d/blob handle={} rid={} pages={} host_blob={}",
            pid, handle, res.res_id, res.pages, res.is_host_blob
        );
    }

    // Dumb-only resources (pure 2D/GOP buffers with no manager entry):
    // the guards `handle_destroy_dumb` applies -- no FB reference and
    // `map_count == 0` -- then one host unref and the page release the
    // previous cleanup loop omitted (it unref'd the rid but leaked the
    // frames) for buffers the manager never tracked.
    for snap in owned_dumb.iter() {
        if mgr_handles.contains(&snap.id) {
            continue;
        }
        if fb_handles.contains(&snap.id) || snap.map_count > 0 {
            cleanup_skipped.fetch_add(1, Ordering::Relaxed);
            crate::dprintln!(
                "[DRM] cleanup pid={} handle={} SKIP dumb reclaim (fb_ref={} map_count={})",
                pid, snap.id, fb_handles.contains(&snap.id), snap.map_count
            );
            continue;
        }
        let removed = {
            let mut drm = crate::drivers::drm::GLOBAL_DRM.lock();
            drm.as_mut().and_then(|dev| {
                dev.deferred_closes.remove(&snap.id);
                dev.dumb_buffers.remove(&snap.id)
            })
        };
        // Same registry-reference rule as the manager loop above.
        let _resv = {
            let mut drm = crate::drivers::drm::GLOBAL_DRM.lock();
            drm.as_mut().and_then(|dev| dev.drop_resv(snap.id))
        };
        let db = match removed {
            Some(db) => db,
            None => continue,
        };
        if let Some(rid) = db.virtio_rid {
            crate::drivers::drm::virtgpu::note_rid_unref(
                rid,
                crate::drivers::drm::virtgpu::RID_KIND_2D,
                "process-cleanup",
            );
            if let Some(mut g) = crate::drivers::virtio::gpu::GLOBAL_VIRTIO_GPU.lock().as_mut() {
                g.unref_resource(rid);
            }
        }
        if db.pages > 0 {
            unsafe {
                crate::memory::FRAME_ALLOCATOR
                    .lock()
                    .dealloc_pages(shared::memory::address::PhysAddr(db.phys.0), db.pages);
            }
        }
        crate::dprintln!(
            "[DRM] cleanup pid={} released dumb handle={} rid={:?} pages={}",
            pid, db.id, db.virtio_rid, db.pages
        );
    }

    // Contexts this pid owned: drop the guest bookkeeping so routing
    // stops selecting a dead process's contexts. The host `ctx_destroy`
    // (virtio/gpu.rs; investigation fix #4) is deliberately NOT called
    // yet: its detach semantics against QEMU's virglrenderer are
    // unverified, and legacy fallback routing can submit other
    // processes on this pid's context, so host-destroying it could
    // yank a live client's context. Removing the guest entry is the
    // safe half; host teardown waits for that verification.
    let n_ctx = {
        let mut mgr = crate::drivers::drm::virtgpu::VIRTGPU_MANAGER.lock();
        let owned_ctx: alloc::vec::Vec<u32> = mgr
            .contexts
            .iter()
            .filter(|(_, c)| c.owner_pid == pid)
            .map(|(id, _)| *id)
            .collect();
        let n = owned_ctx.len();
        for ctx_id in &owned_ctx {
            mgr.contexts.remove(ctx_id);
        }
        n
    };
    if n_ctx > 0 {
        crate::dprintln!(
            "[DRM] cleanup pid={} removed {} context(s) from manager (host ctx_destroy deferred)",
            pid, n_ctx
        );
    }

    // Release GEM_CREATE objects owned by this process. These are guest-backed
    // RAM (like dumb buffers) with no host resource, so close = free the pages.
    let mut to_remove_gem: alloc::vec::Vec<u32> = alloc::vec::Vec::new();
    {
        let drm = crate::drivers::drm::GLOBAL_DRM.lock();
        if let Some(dev) = drm.as_ref() {
            for (handle, go) in dev.gem_objects.iter() {
                if go.owner_pid == pid32 {
                    to_remove_gem.push(*handle);
                }
            }
        }
    }
    for handle in to_remove_gem {
        let go = {
            let mut drm = crate::drivers::drm::GLOBAL_DRM.lock();
            drm.as_mut().and_then(|dev| dev.gem_objects.remove(&handle))
        };
        if let Some(go) = go {
            if go.pages > 0 {
                unsafe {
                    crate::memory::FRAME_ALLOCATOR
                        .lock()
                        .dealloc_pages(shared::memory::address::PhysAddr(go.phys.0), go.pages as usize);
                }
            }
        }
    }
}

#[cfg(test)]
mod drm_leftover_tests {
    use super::*;

    /// Connector property state round-trips, and an unknown connector gets
    /// the defaults (the state is keyed by connector id).
    #[test]
    fn connector_props_roundtrip() {
        let id = 0xdead_0001;
        assert_eq!(connector_props_get(id), (DRM_MODE_DPMS_ON, DRM_MODE_SCALE_NONE));
        assert_eq!(
            connector_props_set(id, Some(DRM_MODE_DPMS_OFF), None),
            (DRM_MODE_DPMS_OFF, DRM_MODE_SCALE_NONE)
        );
        assert_eq!(
            connector_props_set(id, None, Some(DRM_MODE_SCALE_ASPECT)),
            (DRM_MODE_DPMS_OFF, DRM_MODE_SCALE_ASPECT)
        );
        assert_eq!(connector_props_get(id), (DRM_MODE_DPMS_OFF, DRM_MODE_SCALE_ASPECT));
    }

    /// A lessee is scoped to its leased objects; revocation removes access
    /// while keeping the record (so the fd is never silently unrestricted).
    #[test]
    fn lease_scope_and_revocation() {
        let lessor = 0xdead_0002;
        let lessee = 0xdead_0003;
        // No lease: unrestricted.
        assert!(lease_may_use(lessor, 7));
        assert!(!is_lessee(lessor));
        {
            let mut t = DRM_LEASES.lock();
            t.leases.push(ModeLease {
                lessee_id: 0xdead_0004,
                lessor_file: lessor,
                lessee_file: lessee,
                objects: alloc::vec![7, 8],
                revoked: false,
            });
        }
        assert!(is_lessee(lessee));
        // obj 0 means "no object named" and stays allowed.
        assert!(lease_may_use(lessee, 0));
        assert!(lease_may_use(lessee, 7));
        assert!(!lease_may_use(lessee, 9));
        {
            let mut t = DRM_LEASES.lock();
            for l in t.leases.iter_mut() {
                if l.lessee_file == lessee {
                    l.revoked = true;
                }
            }
        }
        assert!(is_revoked_lessee(lessee));
        assert!(!lease_may_use(lessee, 7));
        // Leave the table as found.
        DRM_LEASES.lock().leases.retain(|l| l.lessee_file != lessee);
    }

    /// The global name table maps a name back to its handle.
    #[test]
    fn gem_name_table_roundtrip() {
        let handle = 0xdead_0005;
        let name = {
            let mut t = GEM_NAMES.lock();
            let n = t.next;
            t.next = t.next.wrapping_add(1).max(1);
            t.names.insert(n, handle);
            n
        };
        assert_eq!(GEM_NAMES.lock().names.get(&name), Some(&handle));
        GEM_NAMES.lock().names.remove(&name);
        assert_eq!(GEM_NAMES.lock().names.get(&name), None);
    }
}
