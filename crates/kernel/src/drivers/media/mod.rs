//! Media subsystem: the V4L2 core (`/dev/video*`).
//!
//! This is the camera deviance from Ferrite (which bundles its own V4L2 layer
//! in `usb/uvc.rs`): DragOS had no V4L2 at all. The split mirrors the sound
//! core's:
//!
//!   * this file is the *core* -- the registry camera drivers (a UVC driver)
//!     register into, and the `VideoSource` contract they implement;
//!   * [`v4l2`] is the userspace ABI (ioctl numbers, payload structs, pins);
//!   * [`videodev`] is the character-device layer -- per-open state, the
//!     ioctl dispatch, `read(2)` capture.
//!
//! Wiring (done by the coordinator, not in this worker's globs) is listed in
//! `artifacts/v4l2-core/REPORT.md`: `drivers/mod.rs` needs `pub mod media;`,
//! `fs/vfs.rs` a `VNode::VideoDevice` variant with read/ioctl arms, and
//! `fs/mod.rs` the `/dev/video<N>` lookup arm.

pub mod testcam;
pub mod v4l2;
pub mod videodev;

use alloc::sync::Arc;

use crate::arch::sync::spinlock::SpinLock;
use crate::errno::*;

/// Fixed registry capacity. Like the input-device and sound-card tables, the
/// set of cameras is discovered at boot/hotplug; a small fixed array keeps
/// lookup allocation-free on the hot path (`Arc::clone` only).
pub const MAX_VIDEO_SOURCES: usize = 8;

/// One capture format a source supports.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct VideoFormat {
    pub width: u32,
    pub height: u32,
    /// V4L2 FOURCC (`v4l2::fourcc`).
    pub pixelformat: u32,
}

/// A camera (or any frame-producing device) behind a video node.
///
/// Implemented by drivers; called by [`videodev`]. `Send + Sync` because the
/// source is shared by every open of the node.
///
/// Errors are negated errno values (`u64`), the syscall convention used
/// throughout this kernel (see `drivers::sound::sys_result` for the same
/// mapping on the ALSA side).
pub trait VideoSource: Send + Sync {
    /// Supported capture formats, most preferred first. Static per driver, so
    /// enumeration is allocation-free.
    fn formats(&self) -> &[VideoFormat];
    /// Negotiate a format; returns what the device actually programmed.
    fn set_format(&self, f: VideoFormat) -> Result<VideoFormat, u64>;
    /// Capture one frame into `buf`; returns the bytes written.
    fn read_frame(&self, buf: &mut [u8]) -> Result<usize, u64>;
}

struct VideoSourceEntry {
    name: &'static str,
    source: Arc<dyn VideoSource>,
}

/// The live camera registry, indexed by video minor (`/dev/video<N>`).
///
/// Lock order (AGENTS.md §1): taken alone, for a get/insert only. Never held
/// while calling a `VideoSource` method, and never nested with a per-open
/// `videodev::VideoDeviceFile` lock -- callers clone the `Arc` out and drop
/// the guard first (the same discipline as `fs::vfs::FIFO_PIPES`).
static VIDEO_SOURCES: SpinLock<[Option<VideoSourceEntry>; MAX_VIDEO_SOURCES]> =
    SpinLock::named("VIDEO_SOURCES", [const { None }; MAX_VIDEO_SOURCES]);

/// The syscall return convention for an errno: `Err` carries the negated
/// errno as `u64` (DragOS-wide; identical to `drivers::sound::sys_result`).
pub fn sys_err(e: Errno) -> u64 {
    (-(e.0 as i64)) as u64
}

/// Register a video source under `name`. Returns its assigned `/dev/video<N>`
/// index (the first free slot). `ENOSPC` when the registry is full.
///
/// The stored label is `name` followed by the assigned index (`uvc0`, `uvc1`,
/// ...): the index is the identity of a node, and the label is only the
/// `VIDIOC_QUERYCAP` card string. Numbering instead of rejecting duplicates is
/// deliberate -- a fixed label made the *second* camera of a kind fail with
/// `EEXIST` and silently disappear (the UVC driver registered the literal
/// `"uvc"`). The label is leaked once per registration; registrations are
/// bounded by [`MAX_VIDEO_SOURCES`], so the kernel leaks at most eight short
/// strings over its lifetime.
///
/// The source `Arc` is stored as given; the caller keeps ownership of the
/// device (the registry only makes it visible to `/dev/video<N>` lookups).
pub fn register_video_source(
    name: &'static str,
    source: Arc<dyn VideoSource>,
) -> Result<usize, u64> {
    loop {
        let index = {
            let slots = VIDEO_SOURCES.lock();
            match slots.iter().position(|slot| slot.is_none()) {
                Some(index) => index,
                None => return Err(sys_err(ENOSPC)),
            }
        };
        // Build the label with the registry lock released: a `SpinLock`
        // disables interrupts, and the heap allocator must not be entered
        // with VIDEO_SOURCES held (the registry stays a leaf lock, §1).
        let label: &'static str =
            alloc::boxed::Box::leak(alloc::format!("{name}{index}").into_boxed_str());
        let mut slots = VIDEO_SOURCES.lock();
        if slots[index].is_none() {
            slots[index] = Some(VideoSourceEntry { name: label, source });
            return Ok(index);
        }
        // Lost the slot to a concurrent registration: retry. The loser's
        // label leaks too; the count is bounded by racing registrations.
    }
}

/// The source at `/dev/video<index>`, if registered. Clones the `Arc` (no
/// allocation); the registry guard is released before returning.
pub fn video_source(index: usize) -> Option<Arc<dyn VideoSource>> {
    testcam::ensure_registered();
    VIDEO_SOURCES
        .lock()
        .get(index)
        .and_then(|slot| slot.as_ref())
        .map(|entry| entry.source.clone())
}

/// The card name registered at `index` (for `VIDIOC_QUERYCAP`).
pub fn video_source_name(index: usize) -> Option<&'static str> {
    testcam::ensure_registered();
    VIDEO_SOURCES
        .lock()
        .get(index)
        .and_then(|slot| slot.as_ref())
        .map(|entry| entry.name)
}

/// Number of registered sources.
pub fn video_source_count() -> usize {
    testcam::ensure_registered();
    VIDEO_SOURCES.lock().iter().flatten().count()
}

/// Registry index of the source whose label is exactly `name`.
pub fn find_video_source(name: &str) -> Option<usize> {
    testcam::ensure_registered();
    VIDEO_SOURCES
        .lock()
        .iter()
        .position(|slot| slot.as_ref().is_some_and(|entry| entry.name == name))
}
