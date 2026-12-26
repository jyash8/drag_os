//! V4L2 userspace ABI: ioctl numbers, payload structs, and the pins that keep
//! them honest.
//!
//! A userspace program (v4l-utils, libcamera, GStreamer's v4l2src, any UVC
//! app) compiles against `<linux/videodev2.h>` and passes the resulting macro
//! to `ioctl(2)` verbatim. There is no negotiation. If this kernel's number
//! differs, the call is either unservable or serviced by the *wrong* handler
//! (AGENTS.md §0) -- so, exactly like `crates/drm-uapi/src/lib.rs`:
//!
//!   * every number is computed from the `_IOC` encoding of
//!     (direction, `'V'`, request number, `size_of` of the payload struct this
//!     kernel actually reads), never a hand-written hex literal;
//!   * every number is pinned to the value the real header expands to by the
//!     `abi_pin!` block below, so a drifted struct layout is a compile error;
//!   * the pin values were produced by an independent oracle,
//!     `artifacts/v4l2-core/pin_check.c`, which includes the host's real
//!     `<linux/videodev2.h>` and prints the macros -- not by the same
//!     reasoning that produced the computation (the SYNCOBJ_WAIT lesson).
//!
//! Only the ioctls this kernel dispatches are declared here. Anything else a
//! client probes falls through to `ENOTTY` in `videodev::video_ioctl`, which
//! is what libv4l2 and Mesa-style probing expect.
//!
//! The second half of the file (from the `mmap(2) capture buffers` section
//! down) is not ABI surface: it is the frame-backed storage and lifetime
//! management for MMAP capture buffers, which the character-device layer
//! drives and the syscall dispatcher maps. See `artifacts/ports/V4L2-IMPL.md`.

use alloc::sync::Arc;

use shared::boot::boot_info::HHDM_BASE;
use shared::memory::address::{PhysAddr, PAGE_SIZE};
use shared::memory::allocator::FrameAllocator;

use crate::sync::spinlock::SpinLock;
use crate::errno::*;
use crate::memory::LockedFrameAllocator;

use super::{sys_err, VideoFormat};

// ── _IOC encoding (asm-generic/ioctl.h) ─────────────────────────────────────
const IOC_NRBITS: u32 = 8;
const IOC_TYPEBITS: u32 = 8;
const IOC_SIZEBITS: u32 = 14;
const IOC_NRSHIFT: u32 = 0;
const IOC_TYPESHIFT: u32 = IOC_NRSHIFT + IOC_NRBITS;
const IOC_SIZESHIFT: u32 = IOC_TYPESHIFT + IOC_TYPEBITS;
const IOC_DIRSHIFT: u32 = IOC_SIZESHIFT + IOC_SIZEBITS;
const IOC_WRITE: u32 = 1;
const IOC_READ: u32 = 2;
const IOC_RW: u32 = IOC_READ | IOC_WRITE;
const V4L2_TYPE: u32 = b'V' as u32;

const fn ioc(dir: u32, typ: u32, nr: u32, size: u32) -> u64 {
    ((dir << IOC_DIRSHIFT) | (typ << IOC_TYPESHIFT) | (nr << IOC_NRSHIFT) | (size << IOC_SIZESHIFT))
        as u64
}

/// Encode a V4L2 ioctl for a payload of `size` bytes.
const fn v4l2_ioctl(dir: u32, nr: u32, size: u32) -> u64 {
    ioc(dir, V4L2_TYPE, nr, size)
}

/// Encode a V4L2 ioctl whose payload is exactly `T`, so the encoded size can
/// never disagree with the struct the handler dereferences.
const fn v4l2_ioctl_t<T>(dir: u32, nr: u32) -> u64 {
    v4l2_ioctl(dir, nr, core::mem::size_of::<T>() as u32)
}

// ── FOURCC ─────────────────────────────────────────────────────────────────
/// `v4l2_fourcc(a, b, c, d)` from videodev2.h.
pub const fn fourcc(a: u8, b: u8, c: u8, d: u8) -> u32 {
    (a as u32) | ((b as u32) << 8) | ((c as u32) << 16) | ((d as u32) << 24)
}

// Common capture formats (a UVC camera's YUYV/MJPEG, and the two every
/// converter understands). Values are pinned below.
pub const V4L2_PIX_FMT_YUYV: u32 = fourcc(b'Y', b'U', b'Y', b'V');
pub const V4L2_PIX_FMT_MJPEG: u32 = fourcc(b'M', b'J', b'P', b'G');
pub const V4L2_PIX_FMT_NV12: u32 = fourcc(b'N', b'V', b'1', b'2');
pub const V4L2_PIX_FMT_RGB24: u32 = fourcc(b'R', b'G', b'B', b'3');

// ── enum values and flags ──────────────────────────────────────────────────
/// `enum v4l2_buf_type`: the only type this device serves.
pub const V4L2_BUF_TYPE_VIDEO_CAPTURE: u32 = 1;
/// `enum v4l2_memory`.
pub const V4L2_MEMORY_MMAP: u32 = 1;
pub const V4L2_MEMORY_USERPTR: u32 = 2;
/// `enum v4l2_field`.
pub const V4L2_FIELD_NONE: u32 = 1;
/// `enum v4l2_colorspace`.
pub const V4L2_COLORSPACE_SRGB: u32 = 8;

/// Capability bits (`capabilities` / `device_caps`).
pub const V4L2_CAP_VIDEO_CAPTURE: u32 = 0x0000_0001;
pub const V4L2_CAP_READWRITE: u32 = 0x0100_0000;
pub const V4L2_CAP_STREAMING: u32 = 0x0400_0000;
pub const V4L2_CAP_DEVICE_CAPS: u32 = 0x8000_0000;

/// `struct v4l2_buffer` flag bits.
pub const V4L2_BUF_FLAG_MAPPED: u32 = 0x0000_0001;
pub const V4L2_BUF_FLAG_QUEUED: u32 = 0x0000_0002;
pub const V4L2_BUF_FLAG_DONE: u32 = 0x0000_0004;
pub const V4L2_BUF_FLAG_ERROR: u32 = 0x0000_0040;
pub const V4L2_BUF_FLAG_TIMESTAMP_MONOTONIC: u32 = 0x0000_2000;

// ── payload structs ────────────────────────────────────────────────────────
//
// Every struct is `#[repr(C)]` and field-for-field the uapi layout. Where C
// has implicit padding it is spelled as an explicit field (`_pad*`): a
// `write_unaligned` of a struct with uninitialised padding bytes copies
// uninitialised memory to userspace, which is exactly the kind of "works today"
// UB this kernel does not want. Sizes are asserted at the bottom.

/// `struct v4l2_capability` (VIDIOC_QUERYCAP), 104 bytes.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct V4l2Capability {
    pub driver: [u8; 16],
    pub card: [u8; 32],
    pub bus_info: [u8; 32],
    pub version: u32,
    pub capabilities: u32,
    pub device_caps: u32,
    pub reserved: [u32; 3],
}

/// `struct v4l2_pix_format`: the capture member of `v4l2_format`'s union.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct V4l2PixFormat {
    pub width: u32,
    pub height: u32,
    pub pixelformat: u32,
    pub field: u32,
    pub bytesperline: u32,
    pub sizeimage: u32,
    pub colorspace: u32,
    pub priv_: u32,
    pub flags: u32,
    /// C: union { ycbcr_enc; hsv_enc; }
    pub ycbcr_enc: u32,
    pub quantization: u32,
    pub xfer_func: u32,
}

/// `v4l2_format`'s union. The real union also carries `struct v4l2_window`,
/// which contains pointers, so its C alignment is 8. `_align8` reproduces
/// that: without it the union is 4-aligned, `v4l2_format` is 204 bytes instead
/// of 208, and the encoded ioctl size no longer matches userspace's.
#[repr(C)]
#[derive(Clone, Copy)]
pub union V4l2FormatPayload {
    pub pix: V4l2PixFormat,
    pub raw_data: [u8; 200],
    pub _align8: u64,
}

/// `struct v4l2_format` (G_FMT/S_FMT), 208 bytes.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct V4l2Format {
    pub type_: u32,
    /// C: the union is 8-aligned, so it starts at offset 8 (see above).
    pub _pad: u32,
    pub fmt: V4l2FormatPayload,
}

impl V4l2Format {
    /// A zeroed payload of `type`. The union is initialised through its
    /// byte array so every byte is written; a union initialised through a
    /// smaller member leaves the tail uninitialised.
    pub fn new(type_: u32) -> Self {
        V4l2Format {
            type_,
            _pad: 0,
            fmt: V4l2FormatPayload { raw_data: [0u8; 200] },
        }
    }

    /// Read the pix view of the payload. Always sound for *this* union: the
    /// pix struct is plain-old-data and the union is larger than it; the
    /// unsafe is only Rust's union-read rule (see the SAFETY comment).
    pub fn pix(&self) -> V4l2PixFormat {
        // SAFETY: `V4l2PixFormat` is plain-old-data (all `u32` fields), every
        // bit pattern is a valid value, and the union is 200 bytes -- larger
        // than the 48-byte struct, so the read stays in bounds. Reading a
        // union field is the only reason this is unsafe.
        unsafe { self.fmt.pix }
    }

    /// Overwrite the payload with `pix`, zeroing the rest.
    pub fn set_pix(&mut self, pix: V4l2PixFormat) {
        self.fmt = V4l2FormatPayload { raw_data: [0u8; 200] };
        self.fmt.pix = pix;
    }
}

/// `struct v4l2_fmtdesc` (ENUM_FMT), 64 bytes.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct V4l2Fmtdesc {
    pub index: u32,
    pub type_: u32,
    pub flags: u32,
    pub description: [u8; 32],
    pub pixelformat: u32,
    pub mbus_code: u32,
    pub reserved: [u32; 3],
}

/// `struct v4l2_requestbuffers` (REQBUFS), 20 bytes.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct V4l2Requestbuffers {
    pub count: u32,
    pub type_: u32,
    pub memory: u32,
    pub capabilities: u32,
    pub flags: u8,
    pub reserved: [u8; 3],
}

/// `struct timeval` as the uapi uses it on x86-64: two 64-bit words.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct V4l2Timeval {
    pub tv_sec: i64,
    pub tv_usec: i64,
}

/// `struct v4l2_timecode`, 16 bytes.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct V4l2Timecode {
    pub type_: u32,
    pub flags: u32,
    pub frames: u8,
    pub seconds: u8,
    pub minutes: u8,
    pub hours: u8,
    pub userbits: [u8; 4],
}

/// `v4l2_buffer`'s `m` union. Always initialise through `userptr` (8 bytes) so
/// no byte of the union is left uninitialised when the struct is copied out.
#[repr(C)]
#[derive(Clone, Copy)]
pub union V4l2BufferM {
    pub offset: u32,
    pub userptr: u64,
    pub fd: i32,
}

/// `struct v4l2_buffer` (QUERYBUF/QBUF/DQBUF), 88 bytes.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct V4l2Buffer {
    pub index: u32,
    pub type_: u32,
    pub bytesused: u32,
    pub flags: u32,
    pub field: u32,
    /// C: `struct timeval` is 8-aligned, so 4 padding bytes follow `field`.
    pub _pad0: u32,
    pub timestamp: V4l2Timeval,
    pub timecode: V4l2Timecode,
    pub sequence: u32,
    pub memory: u32,
    pub m: V4l2BufferM,
    pub length: u32,
    pub reserved2: u32,
    /// C: union { __s32 request_fd; __u32 reserved; }
    pub request_fd: i32,
    /// Trailing padding to the struct's 8-byte alignment.
    pub _pad1: u32,
}

impl Default for V4l2Buffer {
    fn default() -> Self {
        V4l2Buffer {
            index: 0,
            type_: 0,
            bytesused: 0,
            flags: 0,
            field: 0,
            _pad0: 0,
            timestamp: V4l2Timeval::default(),
            timecode: V4l2Timecode::default(),
            sequence: 0,
            memory: 0,
            // All 8 bytes written: never leave part of the union uninitialised.
            m: V4l2BufferM { userptr: 0 },
            length: 0,
            reserved2: 0,
            request_fd: 0,
            _pad1: 0,
        }
    }
}

impl V4l2Timeval {
    /// Split a monotonic nanosecond value into the `timeval` the uapi
    /// carries. `V4L2_BUF_FLAG_TIMESTAMP_MONOTONIC` timestamps are
    /// boot-relative nanoseconds.
    pub const fn from_ns(ns: u64) -> Self {
        V4l2Timeval {
            tv_sec: (ns / 1_000_000_000) as i64,
            tv_usec: ((ns % 1_000_000_000) / 1_000) as i64,
        }
    }
}

impl V4l2Buffer {
    /// Stamp a just-dequeued buffer with a monotonic nanosecond value: the
    /// xHCI completion tick when the driver knows it, else
    /// [`monotonic_now_ns`]. DQBUF calls one of these before copying out;
    /// the flags must carry [`V4L2_BUF_FLAG_TIMESTAMP_MONOTONIC`] (they
    /// already do).
    pub fn stamp_at_ns(&mut self, ns: u64) {
        self.timestamp = V4l2Timeval::from_ns(ns);
    }

    /// [`stamp_at_ns`](Self::stamp_at_ns) with the current monotonic clock.
    pub fn stamp_monotonic(&mut self) {
        self.stamp_at_ns(monotonic_now_ns());
    }
}

// ── ioctl numbers ──────────────────────────────────────────────────────────
pub const VIDIOC_QUERYCAP: u64 = v4l2_ioctl_t::<V4l2Capability>(IOC_READ, 0);
pub const VIDIOC_ENUM_FMT: u64 = v4l2_ioctl_t::<V4l2Fmtdesc>(IOC_RW, 2);
pub const VIDIOC_G_FMT: u64 = v4l2_ioctl_t::<V4l2Format>(IOC_RW, 4);
pub const VIDIOC_S_FMT: u64 = v4l2_ioctl_t::<V4l2Format>(IOC_RW, 5);
pub const VIDIOC_REQBUFS: u64 = v4l2_ioctl_t::<V4l2Requestbuffers>(IOC_RW, 8);
pub const VIDIOC_QUERYBUF: u64 = v4l2_ioctl_t::<V4l2Buffer>(IOC_RW, 9);
pub const VIDIOC_QBUF: u64 = v4l2_ioctl_t::<V4l2Buffer>(IOC_RW, 15);
pub const VIDIOC_DQBUF: u64 = v4l2_ioctl_t::<V4l2Buffer>(IOC_RW, 17);
pub const VIDIOC_STREAMON: u64 = v4l2_ioctl_t::<u32>(IOC_WRITE, 18);
pub const VIDIOC_STREAMOFF: u64 = v4l2_ioctl_t::<u32>(IOC_WRITE, 19);

// ── pins ──────────────────────────────────────────────────────────────────
//
// Pin each number to the value a userspace build gets from
// <linux/videodev2.h>. The reference values below come from
// artifacts/v4l2-core/pin_check.c compiled against the host's header (see
// artifacts/v4l2-core/pin_check.out), NOT from this file's own arithmetic --
// an assert can only prove the code agrees with the pinned value.
//
// If a struct layout or a direction/request number is ever edited, this fails
// to compile naming the offender, instead of shipping an ioctl userspace
// cannot reach (or one that aliases another).
macro_rules! abi_pin {
    ($($name:ident = $value:expr;)*) => {
        $(
            const _: () = assert!(
                $name == $value,
                concat!(
                    "V4L2 ABI drift: ", stringify!($name),
                    " no longer matches the number userspace sends \
                     (v4l-utils <linux/videodev2.h>). Either the struct layout \
                     drifted or the request number/direction is wrong; both \
                     are wire-visible. Re-run artifacts/v4l2-core/pin_check.c.",
                )
            );
        )*
    };
}

abi_pin! {
    VIDIOC_QUERYCAP = 0x80685600;
    VIDIOC_ENUM_FMT = 0xC0405602;
    VIDIOC_G_FMT = 0xC0D05604;
    VIDIOC_S_FMT = 0xC0D05605;
    VIDIOC_REQBUFS = 0xC0145608;
    VIDIOC_QUERYBUF = 0xC0585609;
    VIDIOC_QBUF = 0xC058560F;
    VIDIOC_DQBUF = 0xC0585611;
    VIDIOC_STREAMON = 0x40045612;
    VIDIOC_STREAMOFF = 0x40045613;
}

// Payload sizes the ioctl encodings above depend on. These duplicate what the
// pins already imply, but fail with a clearer message when a field is added
// or removed.
const _: () = assert!(core::mem::size_of::<V4l2Capability>() == 104);
const _: () = assert!(core::mem::size_of::<V4l2PixFormat>() == 48);
const _: () = assert!(core::mem::size_of::<V4l2Format>() == 208);
const _: () = assert!(core::mem::size_of::<V4l2Fmtdesc>() == 64);
const _: () = assert!(core::mem::size_of::<V4l2Requestbuffers>() == 20);
const _: () = assert!(core::mem::size_of::<V4l2Buffer>() == 88);
const _: () = assert!(core::mem::size_of::<V4l2Timecode>() == 16);

// FOURCC and flag values, pinned to the same header (pin_check.out).
abi_pin! {
    V4L2_PIX_FMT_YUYV = 0x56595559;
    V4L2_PIX_FMT_MJPEG = 0x47504A4D;
    V4L2_PIX_FMT_NV12 = 0x3231564E;
    V4L2_PIX_FMT_RGB24 = 0x33424752;
    V4L2_BUF_FLAG_MAPPED = 0x00000001;
    V4L2_BUF_FLAG_QUEUED = 0x00000002;
    V4L2_BUF_FLAG_DONE = 0x00000004;
    V4L2_BUF_FLAG_ERROR = 0x00000040;
    V4L2_BUF_FLAG_TIMESTAMP_MONOTONIC = 0x00002000;
}

// ── format geometry, buffer sizing and timestamps ─────────────────────────
//
// `VideoSource` reports only `(width, height, FOURCC)`, so stride and image
// size are derived from the format here instead of assuming a packed 2-byte
// pixel for every format. The G_FMT/S_FMT/REQBUFS/DQBUF handlers in
// `videodev` should call these (their local `pix_for`/`frame_bytes` copies
// predate this section and size every format as `w*h*4`); the exact call
// sites and the remaining cross-file wiring are in
// `artifacts/ports/UVC-HARDEN-IMPL.md`.

/// Floor for one capture buffer, before page rounding.
pub const MIN_CAPTURE_BUFFER_BYTES: usize = 64 * 1024;
/// Ceiling for one capture buffer: a buffer is a single buddy block.
pub const MAX_CAPTURE_BUFFER_BYTES: usize = 8 * 1024 * 1024;

/// Bytes per line for `f`.
///
/// YUYV packs two pixels into four bytes (`2 * width`), NV12 is one luma byte
/// per pixel, RGB24 is three. MJPEG is compressed and has no line stride --
/// Linux's uvcvideo reports 0, and so do we. Unknown formats keep the old
/// conservative 2-byte-pixel assumption.
pub fn format_bytesperline(f: VideoFormat) -> u32 {
    let w = f.width;
    match f.pixelformat {
        V4L2_PIX_FMT_YUYV => w.saturating_mul(2),
        V4L2_PIX_FMT_MJPEG => 0,
        V4L2_PIX_FMT_NV12 => w,
        V4L2_PIX_FMT_RGB24 => w.saturating_mul(3),
        _ => w.saturating_mul(2),
    }
}

/// Upper bound on one image of `f`, in bytes.
///
/// YUYV/NV12/RGB24 are exact (uncompressed). MJPEG is a bound: the real
/// compressed maximum is the UVC frame descriptor's
/// `dwMaxVideoFrameBufferSize` (kept in `UvcFormat::max_frame_bytes`), which
/// `VideoFormat` does not carry yet; 2 bytes per pixel is the usual MJPEG
/// worst case and the buffer ceiling clamps it. Unknown formats keep the
/// conservative 4-byte-pixel bound.
pub fn format_sizeimage(f: VideoFormat) -> u32 {
    let px = f.width.saturating_mul(f.height);
    match f.pixelformat {
        V4L2_PIX_FMT_YUYV => px.saturating_mul(2),
        V4L2_PIX_FMT_MJPEG => px.saturating_mul(2),
        V4L2_PIX_FMT_NV12 => px.saturating_add(px / 2),
        V4L2_PIX_FMT_RGB24 => px.saturating_mul(3),
        _ => px.saturating_mul(4),
    }
}

/// Bytes to allocate per MMAP buffer for `f` (REQBUFS): the image bound,
/// clamped to the capture range.
pub fn capture_buffer_bytes(f: VideoFormat) -> usize {
    (format_sizeimage(f) as usize).clamp(MIN_CAPTURE_BUFFER_BYTES, MAX_CAPTURE_BUFFER_BYTES)
}

/// The pix payload G_FMT/S_FMT report for `f`.
pub fn pix_for(f: VideoFormat) -> V4l2PixFormat {
    V4l2PixFormat {
        width: f.width,
        height: f.height,
        pixelformat: f.pixelformat,
        field: V4L2_FIELD_NONE,
        bytesperline: format_bytesperline(f),
        sizeimage: format_sizeimage(f),
        colorspace: V4L2_COLORSPACE_SRGB,
        ..Default::default()
    }
}

/// The monotonic clock in nanoseconds -- the in-kernel `clock_gettime(
/// CLOCK_MONOTONIC)` equivalent that `v4l2_buffer` timestamps are defined
/// against (`V4L2_BUF_FLAG_TIMESTAMP_MONOTONIC`).
pub fn monotonic_now_ns() -> u64 {
    crate::syscalls::epoll::monotonic_now_ns()
}

/// [`monotonic_now_ns`] as the `struct timeval` a `v4l2_buffer` carries.
pub fn monotonic_timeval() -> V4l2Timeval {
    V4l2Timeval::from_ns(monotonic_now_ns())
}

// ── mmap(2) capture buffers ───────────────────────────────────────────────
//
// A V4L2 MMAP client gets a buffer `offset` from QUERYBUF and calls
// `mmap(fd, offset, length)`. The frames it sees must be the frames the
// driver captures into, and they must outlive both the fd and the mapping,
// in either close order:
//
//   fd close first -> the mapping still points at the frames;
//   munmap first   -> the fd's buffer set still captures into them.
//
// This section owns that storage and its lifetime:
//
//   * [`FrameBacking`] is one contiguous buddy block holding a buffer's
//     bytes. It is freed exactly once, when the last `Arc` to it drops
//     (`LockedFrameAllocator`: the huge-PCP fast path for order-9 requests,
//     the buddy otherwise).
//   * [`CaptureBufferSet`] is the per-open buffer/queue state the character
//     device embeds: REQBUFS allocates, QUERYBUF reads, QBUF/DQBUF move
//     buffers through the queue, STREAMOFF clears it.
//   * [`VIDEO_MMAPS`] is a fixed-capacity registry of live mappings. A VMA
//     can only carry a physical address (`VmaKind::Device`), not an `Arc`,
//     so the registry is what keeps a mapped buffer alive after the fd's own
//     reference is gone; `munmap`'s device branch calls
//     [`release_mapping`] with the VMA's physical base.
//
// The address-space half (VMA insert + PTE install) stays in the syscall
// dispatcher exactly like DRM dumb buffers; the exact wiring is in
// `artifacts/ports/V4L2-IMPL.md`.

/// Buffers per open video file. V4L2's `VIDEO_MAX_FRAME` is 32; a capture
/// client needs two to four. The character device's own array is the same
/// size (`videodev::MAX_BUFFERS`) and should use this constant once the set
/// replaces it.
pub const VIDEO_MAX_BUFFERS: usize = 4;

/// Live mmap registrations across the system: one per mapping (a buffer
/// mapped twice occupies two slots). Sixteen covers four open clients with
/// four mappings each; a full registry fails the mmap with ENOMEM instead of
/// creating a mapping whose owner nothing tracks.
const MAX_MMAP_ENTRIES: usize = 16;

/// Page-round `v` up, or `None` when it would overflow.
fn page_up(v: usize) -> Option<usize> {
    let page = PAGE_SIZE as usize;
    v.checked_add(page - 1).map(|n| n & !(page - 1))
}

/// The frames behind one capture buffer: a single contiguous buddy block of
/// `pages` pages, of which `length` bytes are usable.
///
/// The block is always a power-of-two number of pages so the whole buddy
/// order block is returned on free: `alloc_pages` marks only the requested
/// count, and the unmarked tail of a partially used order block could never
/// be freed again.
pub struct FrameBacking {
    phys: PhysAddr,
    pages: usize,
    length: usize,
}

impl FrameBacking {
    /// Allocate and zero a backing for `length` bytes (page-rounded up).
    /// Allocation failure is an honest `ENOMEM`.
    fn alloc(length: usize) -> Result<Self, u64> {
        if length == 0 {
            return Err(sys_err(EINVAL));
        }
        let page_len = page_up(length).ok_or_else(|| sys_err(EINVAL))?;
        let want = page_len / PAGE_SIZE as usize;
        if want == 0 || want > (1usize << crate::memory::frame::MAX_ORDER) {
            return Err(sys_err(ENOMEM));
        }
        let pages = want.next_power_of_two();
        let mut alloc = LockedFrameAllocator;
        let phys = alloc
            .alloc_pages(pages, PAGE_SIZE)
            .map_err(|_| sys_err(ENOMEM))?;
        let backing = FrameBacking { phys, pages, length };
        // Fresh frames can still hold another process's freed bytes, and a
        // client may map a buffer before the first capture: zero the usable
        // region now so mmap never exposes stale kernel memory. A capture
        // overwrites it later; this is an information-leak barrier, not a
        // feature.
        //
        // SAFETY: the block is exclusively ours, `length <= pages * PAGE_SIZE`
        // (checked above), and HHDM maps all of RAM, so the range is valid
        // writable memory.
        unsafe { core::ptr::write_bytes(backing.hhdm_ptr(), 0, length) };
        Ok(backing)
    }

    /// Usable bytes: what QUERYBUF reports and what a client may map.
    pub fn length(&self) -> usize {
        self.length
    }

    /// Physical base of the block (the VMA's device identity).
    pub fn phys(&self) -> PhysAddr {
        self.phys
    }

    /// HHDM pointer to the first usable byte.
    fn hhdm_ptr(&self) -> *mut u8 {
        (HHDM_BASE.0 + self.phys.0) as *mut u8
    }
}

impl Drop for FrameBacking {
    fn drop(&mut self) {
        // Must never run with FRAME_ALLOCATOR (or a PCP lock) held:
        // `dealloc_pages` on `LockedFrameAllocator` takes the PCP lock and,
        // on a miss, the buddy lock itself (AGENTS §16.10). Every owner of
        // an `Arc<FrameBacking>` drops it outside those guards.
        let mut alloc = LockedFrameAllocator;
        alloc.dealloc_pages(self.phys, self.pages);
    }
}

/// One live user mapping of a capture buffer.
struct MmapEntry {
    /// Physical base of the mapped buffer: the value the VMA's
    /// `Device { phys }` carries and the key [`release_mapping`] matches.
    phys: u64,
    /// Ownership guard: keeps the capture buffer's frame backing alive for
    /// as long as the user mapping exists. Never read directly.
    _backing: Arc<FrameBacking>,
}

/// Live capture-buffer mappings, keyed by physical base.
///
/// Leaf lock: taken under `VIDEO_FILE` (mmap) or alone (munmap), never under
/// `FRAME_ALLOCATOR` or a PCP lock -- dropping an entry can free frames, so
/// [`release_mapping`] removes it under the lock and drops it after.
static VIDEO_MMAPS: SpinLock<[Option<MmapEntry>; MAX_MMAP_ENTRIES]> =
    SpinLock::named("VIDEO_MMAPS", [const { None }; MAX_MMAP_ENTRIES]);

/// Record one mapping of `backing`, returning its physical base (the value
/// the VMA's `Device { phys }` must carry).
///
/// `ENOMEM` when the registry is full: an untracked mapping could outlive the
/// fd with nothing keeping its frames alive, so failing the mmap is the only
/// safe answer. `backing` is a clone (the buffer set still holds one), so a
/// failed registration cannot free frames under the registry lock.
fn register_mapping(backing: Arc<FrameBacking>) -> Result<u64, u64> {
    let phys = backing.phys().0;
    let mut reg = VIDEO_MMAPS.lock();
    match reg.iter_mut().find(|slot| slot.is_none()) {
        Some(slot) => {
            *slot = Some(MmapEntry { phys, _backing: backing });
            Ok(phys)
        }
        None => Err(sys_err(ENOMEM)),
    }
}

/// Release one mapping previously registered for `phys`.
///
/// Called by `sys_munmap`'s device branch (and by rollback paths) after the
/// PTEs are cleared and with no other lock held: removing the last reference
/// frees the frames here. Returns whether an entry was found, so a partial
/// munmap that leaves a shifted `Device.phys` can be diagnosed rather than
/// silently leaking.
pub fn release_mapping(phys: u64) -> bool {
    let taken = {
        let mut reg = VIDEO_MMAPS.lock();
        match reg
            .iter()
            .position(|slot| slot.as_ref().is_some_and(|e| e.phys == phys))
        {
            Some(i) => reg[i].take(),
            None => None,
        }
    };
    // `taken` drops here, after the registry guard: freeing frames takes the
    // PCP/buddy locks, and no path takes VIDEO_MMAPS under those.
    taken.is_some()
}

/// Is `phys` currently mapped into some address space?
pub fn is_mapped(phys: u64) -> bool {
    VIDEO_MMAPS
        .lock()
        .iter()
        .flatten()
        .any(|e| e.phys == phys)
}

/// One REQBUFS-allocated capture buffer.
struct CaptureBuffer {
    backing: Arc<FrameBacking>,
    /// Byte offset QUERYBUF reports and mmap(2) must pass back.
    offset: u32,
    queued: bool,
}

/// QUERYBUF's view of one buffer.
#[derive(Clone, Copy)]
pub struct BufferInfo {
    pub length: u32,
    pub offset: u32,
    pub memory: u32,
    pub queued: bool,
    pub mapped: bool,
}

/// An in-progress capture into one buffer's frames.
///
/// Holds its own reference, so the frames stay valid even if the set is
/// released while the driver call runs (the driver is always called with the
/// file lock dropped).
pub struct Capture {
    backing: Arc<FrameBacking>,
    index: u32,
}

impl Capture {
    /// Buffer index this capture fills.
    pub fn index(&self) -> u32 {
        self.index
    }

    /// Usable bytes in the capture target.
    pub fn len(&self) -> usize {
        self.backing.length()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The driver's capture target.
    ///
    /// Only one `Capture` per buffer exists at a time by the V4L2 contract:
    /// the buffer is dequeued under the file lock before capture starts, and
    /// a buffer cannot be dequeued twice, so no second `&mut` to the same
    /// frames is created from Rust. Userspace may read the frames through a
    /// mapping meanwhile -- that is the documented V4L2 behaviour (a queued
    /// buffer must not be touched by the client), and it is outside the
    /// Rust alias model because it happens through page tables, not `&mut`.
    pub fn frame(&mut self) -> &mut [u8] {
        // SAFETY: the block is owned by `backing` (alive for the return's
        // lifetime), `length <= pages * PAGE_SIZE`, HHDM maps all of RAM, and
        // the exclusivity argument is the capture contract above.
        unsafe { core::slice::from_raw_parts_mut(self.backing.hhdm_ptr(), self.backing.length()) }
    }
}

/// The MMAP buffer and queue state of one open video node.
///
/// The character device embeds this in `VideoDeviceFile`. All methods are
/// lock-agnostic (the caller's `VIDEO_FILE` spinlock protects the set), and
/// the ones that can free frames (`reqbufs`, `release`) are expected to run
/// with the set moved out of that lock, the same discipline the old buffer
/// `Vec`s followed.
pub struct CaptureBufferSet {
    buffers: [Option<CaptureBuffer>; VIDEO_MAX_BUFFERS],
    count: u32,
    streaming: bool,
}

impl CaptureBufferSet {
    pub const fn new() -> Self {
        CaptureBufferSet {
            buffers: [const { None }; VIDEO_MAX_BUFFERS],
            count: 0,
            streaming: false,
        }
    }

    /// Buffers currently allocated.
    pub fn count(&self) -> u32 {
        self.count
    }

    /// Is the queue streaming (between STREAMON and STREAMOFF)?
    pub fn streaming(&self) -> bool {
        self.streaming
    }

    /// Length of the buffers in the current set, 0 when none.
    pub fn buffer_length(&self) -> u32 {
        self.buffers
            .first()
            .and_then(|slot| slot.as_ref())
            .map_or(0, |b| b.backing.length() as u32)
    }

    /// Allocate `count` MMAP buffers of `frame_bytes` each.
    ///
    /// EBUSY while streaming (Linux videobuf2), EINVAL for a zero-sized
    /// frame, ENOMEM when the frames cannot be allocated. The caller must
    /// not hold a lock it cannot park under: allocation can take the PCP and
    /// buddy locks. `count = 0` releases the set. Anything above
    /// [`VIDEO_MAX_BUFFERS`] is clamped, and the clamped count is what
    /// QUERYBUF/QBUF see.
    pub fn reqbufs(&mut self, count: u32, frame_bytes: usize) -> Result<u32, u64> {
        if self.streaming {
            return Err(sys_err(EBUSY));
        }
        // Release the old set first: REQBUFS re-allocates in videobuf2, and
        // mapped old buffers stay alive through VIDEO_MMAPS if a client still
        // has them mapped.
        self.release();
        let count = (count as usize).min(VIDEO_MAX_BUFFERS);
        if count == 0 {
            return Ok(0);
        }
        let length = page_up(frame_bytes).ok_or_else(|| sys_err(EINVAL))?;
        let mut fresh: [Option<CaptureBuffer>; VIDEO_MAX_BUFFERS] =
            [const { None }; VIDEO_MAX_BUFFERS];
        for (i, slot) in fresh.iter_mut().enumerate().take(count) {
            let backing = Arc::new(FrameBacking::alloc(length)?);
            *slot = Some(CaptureBuffer {
                backing,
                offset: (i * length) as u32,
                queued: false,
            });
        }
        self.buffers = fresh;
        self.count = count as u32;
        Ok(count as u32)
    }

    /// Free this open's buffers. Mappings still alive keep their frames
    /// through the registry; the last of them frees them at munmap.
    pub fn release(&mut self) {
        for slot in self.buffers.iter_mut() {
            *slot = None;
        }
        self.count = 0;
        self.streaming = false;
    }

    /// QUERYBUF data for `index`, `None` when out of range.
    pub fn query(&self, index: u32) -> Option<BufferInfo> {
        let b = self.buffers.get(index as usize)?.as_ref()?;
        Some(BufferInfo {
            length: b.backing.length() as u32,
            offset: b.offset,
            memory: V4L2_MEMORY_MMAP,
            queued: b.queued,
            mapped: is_mapped(b.backing.phys().0),
        })
    }

    /// QBUF: move a buffer into the queue. Double QBUF is EINVAL (client bug).
    pub fn qbuf(&mut self, index: u32) -> Result<(), u64> {
        let b = self
            .buffers
            .get_mut(index as usize)
            .and_then(|slot| slot.as_mut())
            .ok_or_else(|| sys_err(EINVAL))?;
        if b.queued {
            return Err(sys_err(EINVAL));
        }
        b.queued = true;
        Ok(())
    }

    /// Take the first queued buffer (DQBUF / streaming read), or `None`.
    pub fn take_queued(&mut self) -> Option<u32> {
        for (i, slot) in self.buffers.iter_mut().enumerate() {
            if let Some(b) = slot {
                if b.queued {
                    b.queued = false;
                    return Some(i as u32);
                }
            }
        }
        None
    }

    pub fn has_queued(&self) -> bool {
        self.buffers.iter().flatten().any(|b| b.queued)
    }

    /// STREAMOFF: no buffer stays queued.
    pub fn clear_queued(&mut self) {
        for b in self.buffers.iter_mut().flatten() {
            b.queued = false;
        }
    }

    /// STREAMON: needs an allocated set and at least one queued buffer
    /// (videobuf2 semantics), else EINVAL.
    pub fn stream_on(&mut self) -> Result<(), u64> {
        if self.count == 0 || !self.has_queued() {
            return Err(sys_err(EINVAL));
        }
        self.streaming = true;
        Ok(())
    }

    /// STREAMOFF: stop streaming and clear every queued flag (Linux
    /// `vb2_streamoff` returns all buffers to userspace).
    pub fn stream_off(&mut self) {
        self.streaming = false;
        self.clear_queued();
    }

    /// Start filling buffer `index`: the caller has already dequeued it (so it
    /// is not queued) and will run the driver unlocked with the result.
    /// Returns `None` for an out-of-range index or a still-queued buffer --
    /// capturing one would alias a second `&mut` to frames the queue owns.
    pub fn begin_capture(&self, index: u32) -> Option<Capture> {
        let b = self.buffers.get(index as usize)?.as_ref()?;
        if b.queued {
            return None;
        }
        Some(Capture {
            backing: b.backing.clone(),
            index,
        })
    }

    /// Resolve `mmap(fd, offset, length)` for this set.
    ///
    /// The buffer whose QUERYBUF offset is `offset` is registered as mapped
    /// and its physical base returned for the VMA. The dispatcher maps
    /// `grant.phys .. grant.phys + grant.length` into a fresh VA range with
    /// `VmaKind::Device { phys: grant.phys }`; a failed install must call
    /// [`VideoMmap::cancel`], and `munmap` of the range must call
    /// [`release_mapping`] with the VMA's physical base.
    ///
    /// Only exact QUERYBUF offsets are accepted (Linux videobuf2 also allows
    /// an offset inside a buffer; exact-match keeps the VMA's physical base a
    /// unique registry key). Offset 0 with no buffers is EINVAL, as is a
    /// length larger than the buffer.
    pub fn mmap(&self, offset: u32, length: usize) -> Result<VideoMmap, u64> {
        if length == 0 {
            return Err(sys_err(EINVAL));
        }
        let Some(b) = self.buffers.iter().flatten().find(|b| b.offset == offset) else {
            return Err(sys_err(EINVAL));
        };
        let length = page_up(length).ok_or_else(|| sys_err(EINVAL))?;
        if length > b.backing.length() {
            return Err(sys_err(EINVAL));
        }
        let phys = register_mapping(b.backing.clone())?;
        Ok(VideoMmap { phys, length })
    }
}

/// A resolved, registered capture-buffer mapping.
///
/// `phys` is both the VMA's device identity and the registry key `munmap`
/// releases.
#[derive(Clone, Copy)]
pub struct VideoMmap {
    pub phys: u64,
    pub length: usize,
}

impl VideoMmap {
    /// Undo a registration whose PTE install failed.
    pub fn cancel(&self) {
        release_mapping(self.phys);
    }
}
