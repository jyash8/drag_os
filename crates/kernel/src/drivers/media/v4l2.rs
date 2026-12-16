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
