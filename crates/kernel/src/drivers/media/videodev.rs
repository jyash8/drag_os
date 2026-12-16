//! `/dev/video*`: the V4L2 character-device layer over the media registry.
//!
//! One `VideoDeviceFile` is one `open(2)` of a video node (shared by `dup`/
//! `fork` through the `VNode`, like every other device in this kernel). It
//! carries the negotiated format, the buffer set, and the streaming flag.
//!
//! Locking (AGENTS.md §1):
//!   * `VIDEO_FILE` (the per-open [`SpinLock`]) is a leaf: the registry lock is
//!     never taken under it (the source `Arc` is cloned in at open time) and it
//!     is never held across a driver call -- `set_format`/`read_frame` can
//!     block in a UVC driver, and a spinlock held across a park deadlocks the
//!     core. The buffer `Vec` is moved *out* of the state, the driver is
//!     called unlocked, then the result is put back.
//!   * the source registry (`drivers::media::VIDEO_SOURCES`) is only taken
//!     alone, for a get/insert, and its guard is dropped before any source
//!     method runs.
//!
//! The ioctl surface is the capture subset this kernel can serve honestly:
//! QUERYCAP, ENUM_FMT, G_FMT, S_FMT, REQBUFS, QUERYBUF, QBUF, DQBUF, STREAMON,
//! STREAMOFF, plus `read(2)` capture. `mmap(2)` on the fd is *not* wired (it
//! needs the VFS mmap hook -- see artifacts/v4l2-core/REPORT.md); buffers are
//! real kernel buffers so the bookkeeping is real, but a client cannot see
//! their bytes yet except through `read(2)`/`DQBUF` metadata. Every other
//! valid V4L2 ioctl returns `ENOTTY`, never `EINVAL` and never a fake success.

use alloc::{sync::Arc, vec::Vec};

use crate::arch::sync::spinlock::SpinLock;
use crate::arch::x86_64::syscalls::Stat;
use crate::drivers::media::v4l2::*;
use crate::drivers::media::{VideoFormat, VideoSource, sys_err, video_source, video_source_name};
use crate::errno::*;
use crate::fs::vfs::FileNode;
use crate::memory::space::{validate_user_read_range, validate_user_write_range};
use crate::tasks::PendingBlock;

/// Buffers per open file. V4L2's `VIDEO_MAX_FRAME` is 32; a capture client
/// needs two to four for streaming, and each one can hold a full frame, so a
/// small fixed set keeps the worst-case heap cost bounded.
pub const MAX_BUFFERS: usize = 4;

/// Buffer sizing floor/ceiling. The `VideoSource` trait reports formats but
/// no stride/bit depth, so the buffer is sized from `width*height*4` (the
/// worst case for a packed format) clamped to this range. `read(2)` never
/// uses these buffers and is exact.
const MIN_BUFFER_BYTES: usize = 64 * 1024;
const MAX_BUFFER_BYTES: usize = 8 * 1024 * 1024;

const DRIVER_NAME: &[u8] = b"dragos-v4l2";
const BUS_INFO: &[u8] = b"platform:dragos";
/// `KERNEL_VERSION(0, 1, 0)`.
const VERSION: u32 = (0 << 16) | (1 << 8) | 0;

/// The per-open state of one video node, as stored in the `VNode` behind an
/// `Arc<SpinLock<..>>`.
pub struct VideoDeviceFile {
    source: Arc<dyn VideoSource>,
    name: &'static str,
    /// The negotiated capture format (what G_FMT reports).
    format: VideoFormat,
    /// Allocated buffers; slots `0..buffer_count` are `Some` by invariant.
    buffers: [Option<VideoBuffer>; MAX_BUFFERS],
    buffer_count: u32,
    streaming: bool,
    /// Monotonic frame counter reported in `v4l2_buffer.sequence`.
    sequence: u32,
}

struct VideoBuffer {
    /// Kernel-side frame storage. A future `mmap(2)` hook maps these pages;
    /// today only `read(2)`/metadata observe them.
    data: Vec<u8>,
    length: u32,
    /// Byte offset reported by QUERYBUF for `mmap(2)`.
    offset: u32,
    memory: u32,
    queued: bool,
}

/// The handle a `VNode::VideoDevice` carries.
pub type VideoFileHandle = Arc<SpinLock<VideoDeviceFile>>;

// ── opening ────────────────────────────────────────────────────────────────

/// Parse a `/dev` name: `video0` (or a full `dev/video0`) -> minor 0.
pub fn parse_video_minor(name: &str) -> Option<usize> {
    let rest = name.strip_prefix("dev/").unwrap_or(name);
    let digits = rest.strip_prefix("video")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// Open a video node by registry index, allocating this open's state.
///
/// Called from the `/dev/video<N>` lookup arm. Returns `ENODEV` when no
/// source is registered at `index` -- the caller maps that to ENOENT, exactly
/// like `eventN` gated on the live input table.
pub fn open_video(index: usize) -> Result<VideoFileHandle, u64> {
    let source = video_source(index).ok_or_else(|| sys_err(ENODEV))?;
    let name = video_source_name(index).unwrap_or("video");
    let formats = source.formats();
    let format = formats.first().copied().unwrap_or(VideoFormat {
        width: 640,
        height: 480,
        pixelformat: V4L2_PIX_FMT_YUYV,
    });
    Ok(Arc::new(SpinLock::named(
        "VIDEO_FILE",
        VideoDeviceFile {
            source,
            name,
            format,
            buffers: [None, None, None, None],
            buffer_count: 0,
            streaming: false,
            sequence: 0,
        },
    )))
}

/// `/dev/video<N>` lookup helper: parse the path and open it if the source
/// exists, returning `(minor, handle)` so the `VNode` can carry the minor for
/// `stat`/lock-key without re-parsing or locking. The single call the
/// `fs::lookup_relative_to` arm needs.
pub fn lookup_video(clean: &str) -> Option<(usize, VideoFileHandle)> {
    let minor = parse_video_minor(clean)?;
    open_video(minor).ok().map(|file| (minor, file))
}

/// V4L2's static character-device major (`videodev.h`).
pub const V4L2_MAJOR: u64 = 81;

/// `st_rdev` for `/dev/video<minor>`, in this kernel's encoding
/// (`major << 8 | minor`, the convention stat.rs uses for every device).
pub const fn rdev(minor: u32) -> u64 {
    (V4L2_MAJOR << 8) | minor as u64
}

// ── the VFS node ──────────────────────────────────────────────────────────

/// `/dev/video<N>` as a VFS node: a [`FileNode`] wrapping one open's
/// [`VideoDeviceFile`].
///
/// Deliberately a `VNode::FsNode` payload instead of a new `VNode` variant:
/// the media subsystem then adds no enum arm to the central VFS, and the
/// generic `FsNode` paths already provide open/read/stat (stat comes from
/// [`FileNode::stat`], so `st_rdev` is the real 81:N). Only ioctl/poll need
/// to know this type; they downcast with `as_any` (the same pattern as
/// `fs::pidfd::PidFdNode`). Exact arms: `artifacts/media-wiring/REPORT.md`.
pub struct VideoNode {
    minor: u32,
    file: VideoFileHandle,
}

impl VideoNode {
    /// The registry index, i.e. the N in `/dev/video<N>`.
    pub fn minor(&self) -> u32 {
        self.minor
    }

    /// This open's V4L2 state, for the ioctl/poll dispatch arms.
    pub fn file(&self) -> &VideoFileHandle {
        &self.file
    }
}

/// Open `/dev/video<index>` as a VFS node. `ENODEV` when no source is
/// registered at that index (the caller maps it to ENOENT, like `eventN`).
pub fn open_video_node(index: usize) -> Result<Arc<dyn FileNode>, u64> {
    let file = open_video(index)?;
    Ok(Arc::new(VideoNode { minor: index as u32, file }))
}

impl FileNode for VideoNode {
    fn read_at(&self, _offset: usize, buf: &mut [u8]) -> Result<usize, u64> {
        // `FileNode` cannot see the fd's O_NONBLOCK: a blocking capture is
        // the V4L2 read() default and stays interruptible (a signal turns
        // the 5 ms park slices into EINTR inside video_read). An O_NONBLOCK
        // seek-to-EAGAIN needs the OpenFile flags, i.e. the ioctl/read arm
        // in fsio (documented in the report), not this node.
        video_read(&self.file, buf, false)
    }

    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize, u64> {
        // Capture-only node: Linux videodev's v4l2_write returns EINVAL when
        // the device has no output.
        Err(sys_err(EINVAL))
    }

    fn lookup(&self, _name: &str) -> Result<Arc<dyn FileNode>, u64> {
        Err(sys_err(ENOTDIR))
    }

    fn create(&self, _name: &str, _is_dir: bool, _mode: u32, _uid: u32, _gid: u32) -> Result<Arc<dyn FileNode>, u64> {
        Err(sys_err(ENOTDIR))
    }

    fn truncate(&self, _size: usize) -> Result<(), u64> {
        Err(sys_err(EINVAL))
    }

    fn stat(&self) -> Stat {
        let mut st = Stat::default();
        st.st_mode = 0o020000 | 0o666; // S_IFCHR | 0666
        st.st_nlink = 1;
        st.st_blksize = 512;
        st.st_rdev = rdev(self.minor);
        st.st_ino = 0x5600 + self.minor as u64;
        st.st_dev = 1;
        st
    }

    fn is_dir(&self) -> bool {
        false
    }

    fn size(&self) -> usize {
        0
    }

    fn list_dir(&self) -> Result<Vec<(alloc::string::String, bool)>, u64> {
        Err(sys_err(ENOTDIR))
    }

    fn as_any(&self) -> &dyn core::any::Any {
        self
    }
}

// ── user-memory helpers ────────────────────────────────────────────────────

/// Copy one `Copy` payload in from userspace, validating the whole range.
fn copy_in<T: Copy>(argp: u64) -> Result<T, u64> {
    let n = core::mem::size_of::<T>();
    if !validate_user_read_range(argp, n) {
        return Err(sys_err(EFAULT));
    }
    // SAFETY: `argp` spans `size_of::<T>()` bytes of readable user memory
    // (validated above, which also resolves demand-paged mappings). `T: Copy`
    // and every type used here is plain-old-data, so any bit pattern read is
    // a valid value; `read_unaligned` imposes no alignment requirement on
    // the user pointer.
    Ok(unsafe { core::ptr::read_unaligned(argp as *const T) })
}

/// Copy one `Copy` payload out to userspace, validating the whole range.
fn copy_out<T: Copy>(argp: u64, value: &T) -> Result<(), u64> {
    let n = core::mem::size_of::<T>();
    if !validate_user_write_range(argp, n) {
        return Err(sys_err(EFAULT));
    }
    // SAFETY: `argp` spans `size_of::<T>()` writable user bytes (validated
    // above); `value` is a live local of exactly that type, so the read is
    // in-bounds, and `write_unaligned` imposes no alignment requirement.
    unsafe { core::ptr::write_unaligned(argp as *mut T, *value) };
    Ok(())
}

fn write_cstr(dst: &mut [u8], src: &[u8]) {
    dst.fill(0);
    let n = src.len().min(dst.len().saturating_sub(1));
    dst[..n].copy_from_slice(&src[..n]);
}

/// Buffer size for one frame of `f` (see MIN/MAX_BUFFER_BYTES).
fn frame_bytes(f: VideoFormat) -> usize {
    let px = (f.width as usize).saturating_mul(f.height as usize);
    px.saturating_mul(4).clamp(MIN_BUFFER_BYTES, MAX_BUFFER_BYTES)
}

const fn align_up(v: usize, a: usize) -> usize {
    (v + a - 1) & !(a - 1)
}

/// The pix payload G_FMT/S_FMT report. `bytesperline`/`sizeimage` are derived
/// conservatively because `VideoSource` carries no stride/bit-depth: a 2-byte
/// pixel is the packed-capture default (YUYV) and the buffer size is the
/// same `frame_bytes` REQBUFS allocates, so a client sizing from `sizeimage`
/// is never short.
fn pix_for(f: VideoFormat) -> V4l2PixFormat {
    V4l2PixFormat {
        width: f.width,
        height: f.height,
        pixelformat: f.pixelformat,
        field: V4L2_FIELD_NONE,
        bytesperline: f.width.saturating_mul(2),
        sizeimage: frame_bytes(f) as u32,
        colorspace: V4L2_COLORSPACE_SRGB,
        ..Default::default()
    }
}

/// Human-readable `v4l2_fmtdesc.description`: the FOURCC characters.
fn write_fourcc_desc(dst: &mut [u8; 32], pixelformat: u32) {
    let bytes = pixelformat.to_le_bytes();
    let mut printable = [b'?'; 4];
    for (i, b) in bytes.iter().enumerate() {
        if b.is_ascii_graphic() {
            printable[i] = *b;
        }
    }
    write_cstr(dst, &printable);
}

// ── blocking ──────────────────────────────────────────────────────────────

fn signal_pending() -> bool {
    let Some(t) = crate::tasks::current_thread() else {
        return false;
    };
    let (mask, pending, process) = {
        let g = t.lock();
        (g.sigmask, g.pending, g.process.clone())
    };
    if pending & !mask != 0 {
        return true;
    }
    // Signals sent to the process may sit in Process.pending until the
    // return-to-user merge; a parked waiter must observe them now.
    process.lock().pending & !mask != 0
}

/// Park one 5 ms slice on `PendingBlock::Sleep` and re-test the condition on
/// wake. DragOS has no wait-queue membership for block devices, so a bounded
/// slice is the approved substitute (same shape as `drivers::sound::wait`).
fn park_slice() {
    const NS_PER_TICK: u64 = 1_000_000;
    const SLICE_NS: u64 = 5_000_000;
    let now = crate::arch::x86_64::syscalls::epoll::monotonic_now_ns();
    let now_ticks = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64;
    let deadline = (now + SLICE_NS)
        .div_ceil(NS_PER_TICK)
        .max(now_ticks.saturating_add(1));
    crate::tasks::block_current_thread(PendingBlock::Sleep { deadline });
}

// ── ioctl dispatch ────────────────────────────────────────────────────────

/// The V4L2 ioctl entry point. `nonblock` is `O_NONBLOCK` from the open file
/// (DQBUF blocks only when it is clear). Returns 0 or a negated errno, the
/// syscall-layer convention.
pub fn video_ioctl(file: &VideoFileHandle, cmd: u64, argp: u64, nonblock: bool) -> u64 {
    match cmd {
        VIDIOC_QUERYCAP => querycap(file, argp),
        VIDIOC_ENUM_FMT => enum_fmt(file, argp),
        VIDIOC_G_FMT => g_fmt(file, argp),
        VIDIOC_S_FMT => s_fmt(file, argp),
        VIDIOC_REQBUFS => reqbufs(file, argp),
        VIDIOC_QUERYBUF => querybuf(file, argp),
        VIDIOC_QBUF => qbuf(file, argp),
        VIDIOC_DQBUF => dqbuf(file, argp, nonblock),
        VIDIOC_STREAMON => stream(file, argp, true),
        VIDIOC_STREAMOFF => stream(file, argp, false),
        // Every other valid V4L2 ioctl is ENOTTY: that is what libv4l2 and
        // applications probe for to fall back. Never EINVAL (reads as "you
        // sent garbage") and never a fake success (AGENTS.md §0).
        _ => sys_err(ENOTTY),
    }
}

fn querycap(file: &VideoFileHandle, argp: u64) -> u64 {
    let name = { file.lock().name };
    let mut cap = V4l2Capability::default();
    write_cstr(&mut cap.driver, DRIVER_NAME);
    write_cstr(&mut cap.card, name.as_bytes());
    write_cstr(&mut cap.bus_info, BUS_INFO);
    cap.version = VERSION;
    cap.capabilities = V4L2_CAP_VIDEO_CAPTURE
        | V4L2_CAP_READWRITE
        | V4L2_CAP_STREAMING
        | V4L2_CAP_DEVICE_CAPS;
    cap.device_caps = V4L2_CAP_VIDEO_CAPTURE | V4L2_CAP_READWRITE | V4L2_CAP_STREAMING;
    match copy_out(argp, &cap) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

fn enum_fmt(file: &VideoFileHandle, argp: u64) -> u64 {
    let mut req: V4l2Fmtdesc = match copy_in(argp) {
        Ok(v) => v,
        Err(e) => return e,
    };
    if req.type_ != V4L2_BUF_TYPE_VIDEO_CAPTURE {
        return sys_err(EINVAL);
    }
    let source = { file.lock().source.clone() };
    let formats = source.formats();
    // Out of range is EINVAL in Linux (the enumeration-terminated signal is
    // an error return, unlike an unimplemented ioctl's ENOTTY).
    let Some(f) = formats.get(req.index as usize) else {
        return sys_err(EINVAL);
    };
    req.type_ = V4L2_BUF_TYPE_VIDEO_CAPTURE;
    req.flags = 0;
    write_fourcc_desc(&mut req.description, f.pixelformat);
    req.pixelformat = f.pixelformat;
    req.mbus_code = 0;
    req.reserved = [0; 3];
    match copy_out(argp, &req) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

fn g_fmt(file: &VideoFileHandle, argp: u64) -> u64 {
    let mut req: V4l2Format = match copy_in(argp) {
        Ok(v) => v,
        Err(e) => return e,
    };
    if req.type_ != V4L2_BUF_TYPE_VIDEO_CAPTURE {
        return sys_err(EINVAL);
    }
    let format = { file.lock().format };
    req.type_ = V4L2_BUF_TYPE_VIDEO_CAPTURE;
    req.set_pix(pix_for(format));
    match copy_out(argp, &req) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

fn s_fmt(file: &VideoFileHandle, argp: u64) -> u64 {
    let mut req: V4l2Format = match copy_in(argp) {
        Ok(v) => v,
        Err(e) => return e,
    };
    if req.type_ != V4L2_BUF_TYPE_VIDEO_CAPTURE {
        return sys_err(EINVAL);
    }
    let pix = req.pix();
    let want = VideoFormat {
        width: pix.width,
        height: pix.height,
        pixelformat: pix.pixelformat,
    };
    let (source, busy) = {
        let g = file.lock();
        (g.source.clone(), g.streaming || g.buffer_count > 0)
    };
    // Linux (videobuf2) refuses a format change while buffers exist or are
    // streaming: the buffer set was sized for the old format.
    if busy {
        return sys_err(EBUSY);
    }
    // Driver call, unlocked (it may block in a UVC control transfer).
    let negotiated = match source.set_format(want) {
        Ok(f) => f,
        Err(e) => return e,
    };
    {
        let mut g = file.lock();
        g.format = negotiated;
    }
    req.type_ = V4L2_BUF_TYPE_VIDEO_CAPTURE;
    req.set_pix(pix_for(negotiated));
    match copy_out(argp, &req) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

fn reqbufs(file: &VideoFileHandle, argp: u64) -> u64 {
    let mut req: V4l2Requestbuffers = match copy_in(argp) {
        Ok(v) => v,
        Err(e) => return e,
    };
    if req.type_ != V4L2_BUF_TYPE_VIDEO_CAPTURE {
        return sys_err(EINVAL);
    }
    // MMAP only: USERPTR would need us to write into a user buffer at DQBUF
    // time, and there is no mmap hook for MMAP yet either -- see REPORT.md.
    if req.memory != V4L2_MEMORY_MMAP {
        return sys_err(EINVAL);
    }
    let (count, frame) = {
        let g = file.lock();
        if g.streaming {
            return sys_err(EBUSY);
        }
        ((req.count as usize).min(MAX_BUFFERS), frame_bytes(g.format))
    };
    // Allocate outside the lock: zeroing up to MAX_BUFFERS * 8 MiB with
    // interrupts disabled is not acceptable, and an allocation failure must
    // be an honest ENOMEM, not an abort.
    let aligned = align_up(frame, 4096);
    let mut new_buffers: [Option<VideoBuffer>; MAX_BUFFERS] = [None, None, None, None];
    for slot in new_buffers.iter_mut().take(count) {
        let mut data: Vec<u8> = Vec::new();
        if data.try_reserve_exact(frame).is_err() {
            return sys_err(ENOMEM); // partially built set dropped -> freed
        }
        data.resize(frame, 0);
        *slot = Some(VideoBuffer {
            data,
            length: frame as u32,
            offset: 0, // filled below
            memory: V4L2_MEMORY_MMAP,
            queued: false,
        });
    }
    {
        let mut g = file.lock();
        if g.streaming {
            return sys_err(EBUSY); // lost the race: buffers dropped here
        }
        for (i, slot) in new_buffers.iter_mut().enumerate() {
            if let Some(b) = slot {
                b.offset = (i * aligned) as u32;
            }
        }
        g.buffers = new_buffers;
        g.buffer_count = count as u32;
        req.count = count as u32;
    }
    match copy_out(argp, &req) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

fn querybuf(file: &VideoFileHandle, argp: u64) -> u64 {
    let mut req: V4l2Buffer = match copy_in(argp) {
        Ok(v) => v,
        Err(e) => return e,
    };
    if req.type_ != V4L2_BUF_TYPE_VIDEO_CAPTURE {
        return sys_err(EINVAL);
    }
    {
        let g = file.lock();
        let idx = req.index as usize;
        if idx >= g.buffer_count as usize {
            return sys_err(EINVAL);
        }
        // Invariant: slots below buffer_count are Some.
        let Some(b) = g.buffers[idx].as_ref() else {
            return sys_err(EINVAL);
        };
        req.length = b.length;
        req.memory = b.memory;
        req.field = V4L2_FIELD_NONE;
        req.flags = V4L2_BUF_FLAG_MAPPED
            | if b.queued { V4L2_BUF_FLAG_QUEUED } else { 0 };
        // Whole union written: no uninitialised bytes in the copy-out.
        req.m = V4l2BufferM { userptr: b.offset as u64 };
    }
    match copy_out(argp, &req) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

fn qbuf(file: &VideoFileHandle, argp: u64) -> u64 {
    let mut req: V4l2Buffer = match copy_in(argp) {
        Ok(v) => v,
        Err(e) => return e,
    };
    if req.type_ != V4L2_BUF_TYPE_VIDEO_CAPTURE {
        return sys_err(EINVAL);
    }
    {
        let mut g = file.lock();
        let idx = req.index as usize;
        if idx >= g.buffer_count as usize {
            return sys_err(EINVAL);
        }
        let Some(b) = g.buffers[idx].as_mut() else {
            return sys_err(EINVAL);
        };
        if b.queued {
            return sys_err(EINVAL); // double QBUF is a client bug
        }
        if req.memory != b.memory {
            return sys_err(EINVAL);
        }
        b.queued = true;
        req.flags = V4L2_BUF_FLAG_MAPPED | V4L2_BUF_FLAG_QUEUED;
    }
    match copy_out(argp, &req) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

fn dqbuf(file: &VideoFileHandle, argp: u64, nonblock: bool) -> u64 {
    let mut req: V4l2Buffer = match copy_in(argp) {
        Ok(v) => v,
        Err(e) => return e,
    };
    if req.type_ != V4L2_BUF_TYPE_VIDEO_CAPTURE {
        return sys_err(EINVAL);
    }
    // The buffer set was created with V4L2_MEMORY_MMAP; vb2 rejects a
    // mismatched memory type in DQBUF the same way.
    if req.memory != V4L2_MEMORY_MMAP {
        return sys_err(EINVAL);
    }
    loop {
        // Take the next queued buffer's storage out of the locked state so
        // the driver runs unlocked. `mem::take` leaves an empty Vec behind;
        // the result is put back before returning (or on error).
        let job = {
            let mut g = file.lock();
            if !g.streaming {
                // DQBUF without STREAMON is EINVAL in Linux.
                return sys_err(EINVAL);
            }
            let source = g.source.clone();
            let mut found = None;
            for i in 0..g.buffer_count as usize {
                if let Some(b) = g.buffers[i].as_mut() {
                    if b.queued {
                        b.queued = false;
                        found = Some((
                            i,
                            source,
                            core::mem::take(&mut b.data),
                            b.memory,
                            b.offset,
                            b.length,
                        ));
                        break;
                    }
                }
            }
            found
        };
        match job {
            Some((index, source, mut data, memory, offset, length)) => {
                let bytesused = match source.read_frame(&mut data) {
                    Ok(n) => n.min(data.len()) as u32,
                    Err(e) => {
                        let mut g = file.lock();
                        if let Some(Some(b)) = g.buffers.get_mut(index) {
                            b.data = data;
                        }
                        return e;
                    }
                };
                let sequence = {
                    let mut g = file.lock();
                    if let Some(Some(b)) = g.buffers.get_mut(index) {
                        b.data = data;
                    }
                    g.sequence = g.sequence.wrapping_add(1);
                    g.sequence
                };
                req.index = index as u32;
                req.bytesused = bytesused;
                req.flags = V4L2_BUF_FLAG_MAPPED
                    | V4L2_BUF_FLAG_DONE
                    | V4L2_BUF_FLAG_TIMESTAMP_MONOTONIC;
                req.field = V4L2_FIELD_NONE;
                req.memory = memory;
                req.length = length;
                req.sequence = sequence;
                req.timestamp = V4l2Timeval::default(); // no per-frame clock in the trait
                req.timecode = V4l2Timecode::default();
                // Whole union written: no uninitialised bytes in the copy-out.
                req.m = V4l2BufferM { userptr: offset as u64 };
                return match copy_out(argp, &req) {
                    Ok(()) => 0,
                    Err(e) => e,
                };
            }
            None => {
                if nonblock {
                    return sys_err(EAGAIN);
                }
                if signal_pending() {
                    return sys_err(EINTR);
                }
                // No frame ready: sleep a slice and re-test. A QBUF from
                // another thread on this open file makes one ready.
                park_slice();
            }
        }
    }
}

fn stream(file: &VideoFileHandle, argp: u64, on: bool) -> u64 {
    // VIDIOC_STREAMON/OFF take `int *`, one int by pointer.
    let type_: u32 = match copy_in(argp) {
        Ok(v) => v,
        Err(e) => return e,
    };
    if type_ != V4L2_BUF_TYPE_VIDEO_CAPTURE {
        return sys_err(EINVAL);
    }
    let mut g = file.lock();
    if on {
        if g.buffer_count == 0 {
            return sys_err(EINVAL);
        }
        // videobuf2 semantics: streaming needs at least one queued buffer.
        let queued = g.buffers.iter().flatten().any(|b| b.queued);
        if !queued {
            return sys_err(EINVAL);
        }
        g.streaming = true;
    } else {
        g.streaming = false;
        for b in g.buffers.iter_mut().flatten() {
            b.queued = false;
        }
    }
    0
}

// ── read(2) ───────────────────────────────────────────────────────────────

enum ReadPlan {
    /// Not streaming: capture straight into the caller's buffer.
    Direct(Arc<dyn VideoSource>),
    /// Streaming: fill the taken buffer, hand its bytes to the caller, put it back.
    Buffered(Arc<dyn VideoSource>, usize, Vec<u8>),
    /// Streaming, nothing queued: wait (or EAGAIN).
    Wait,
}

/// `read(2)` on a video node: one frame.
///
/// Not streaming this is the classic V4L2 `read()` capture path -- the driver
/// fills the caller's buffer. Streaming, it consumes a queued buffer the way
/// DQBUF would (the buffer becomes available for QBUF again afterwards).
pub fn video_read(file: &VideoFileHandle, buf: &mut [u8], nonblock: bool) -> Result<usize, u64> {
    if buf.is_empty() {
        return Ok(0);
    }
    loop {
        let plan = {
            let mut g = file.lock();
            if g.streaming {
                let mut found = None;
                for i in 0..g.buffer_count as usize {
                    if let Some(b) = g.buffers[i].as_mut() {
                        if b.queued {
                            b.queued = false;
                            found = Some((i, core::mem::take(&mut b.data)));
                            break;
                        }
                    }
                }
                match found {
                    Some((i, data)) => ReadPlan::Buffered(g.source.clone(), i, data),
                    None => ReadPlan::Wait,
                }
            } else {
                ReadPlan::Direct(g.source.clone())
            }
        };
        match plan {
            ReadPlan::Direct(source) => {
                // Driver call, unlocked; may block in the driver.
                return source.read_frame(buf).map(|n| n.min(buf.len()));
            }
            ReadPlan::Buffered(source, index, mut data) => {
                let captured = match source.read_frame(&mut data) {
                    Ok(n) => n.min(data.len()),
                    Err(e) => {
                        let mut g = file.lock();
                        if let Some(Some(b)) = g.buffers.get_mut(index) {
                            b.data = data;
                        }
                        return Err(e);
                    }
                };
                let n = captured.min(buf.len());
                buf[..n].copy_from_slice(&data[..n]);
                let mut g = file.lock();
                if let Some(Some(b)) = g.buffers.get_mut(index) {
                    b.data = data;
                }
                return Ok(n);
            }
            ReadPlan::Wait => {
                if nonblock {
                    return Err(sys_err(EAGAIN));
                }
                if signal_pending() {
                    return Err(sys_err(EINTR));
                }
                park_slice();
            }
        }
    }
}

// ── poll ─────────────────────────────────────────────────────────────────

/// `poll(2)` readiness bits for a video node (`POLLIN | POLLRDNORM` when a
/// queued buffer can be dequeued). The `fsio::poll` arm needs this; nothing
/// else does.
pub const POLLIN: u32 = 0x0001;
pub const POLLRDNORM: u32 = 0x0040;

pub fn video_poll(file: &VideoFileHandle) -> u32 {
    let g = file.lock();
    if g.streaming && g.buffers.iter().flatten().any(|b| b.queued) {
        POLLIN | POLLRDNORM
    } else {
        0
    }
}
