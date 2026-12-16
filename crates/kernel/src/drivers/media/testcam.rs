//! `testcam`: a synthetic [`VideoSource`] so `/dev/video<N>` can be exercised
//! end to end without camera hardware.
//!
//! QEMU emulates no UVC webcam, so the V4L2 path is otherwise untestable in
//! the harness. This source always has a frame ready: a deterministic
//! 640x480 YUYV gradient whose luma is the position pattern
//! `(x + y) & 0xff` and whose chroma bytes carry a monotonically increasing
//! frame counter, so a probe can validate both geometry and freshness.
//!
//! ## The switch
//!
//! There is no build feature and no boot init hook for media, so the gate is
//! a runtime one: [`ensure_registered`] is called from the registry
//! accessors (lazily, on first use) and registers the camera **only when
//! [`crate::BOOT_TEST_MODE`] is set** -- i.e. in harness boots, never in an
//! interactive boot. Because registration is lazy, the index is the first
//! free slot at first access: in QEMU (no webcam) that is `/dev/video0`; a
//! real UVC camera that registered earlier keeps slot 0 and testcam lands
//! behind it. Registration is bounded by the registry capacity and happens
//! at most once per boot.

use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use super::v4l2::V4L2_PIX_FMT_YUYV;
use super::{VideoFormat, VideoSource, register_video_source};
use crate::arch::sync::spinlock::SpinLock;

/// Frame geometry: the one mode the synthetic camera supports.
pub const WIDTH: u32 = 640;
pub const HEIGHT: u32 = 480;
/// Bytes per frame: YUYV is two bytes per pixel.
pub const FRAME_BYTES: usize = WIDTH as usize * HEIGHT as usize * 2;

const FORMATS: [VideoFormat; 1] = [VideoFormat {
    width: WIDTH,
    height: HEIGHT,
    pixelformat: V4L2_PIX_FMT_YUYV,
}];

/// The synthetic camera. One instance is registered per boot; the frame
/// counter is shared by every open of the node (the registry holds the only
/// `Arc`).
pub struct TestCam {
    frame: AtomicU32,
}

impl TestCam {
    pub const fn new() -> Self {
        Self { frame: AtomicU32::new(0) }
    }
}

impl VideoSource for TestCam {
    fn formats(&self) -> &[VideoFormat] {
        &FORMATS
    }

    fn set_format(&self, _f: VideoFormat) -> Result<VideoFormat, u64> {
        // Single fixed mode: whatever was requested, this is what was
        // programmed. The V4L2 layer reports the negotiated result back.
        Ok(FORMATS[0])
    }

    fn read_frame(&self, buf: &mut [u8]) -> Result<usize, u64> {
        let frame = self.frame.fetch_add(1, Ordering::Relaxed) as usize;
        let n = buf.len().min(FRAME_BYTES);
        // YUYV macropixel: [Y0, U, Y1, V] for two horizontal pixels. Luma is
        // the position gradient; chroma carries the frame counter.
        for (i, px) in buf[..n].chunks_mut(4).enumerate() {
            let m = i % (WIDTH as usize / 2);
            let row = i / (WIDTH as usize / 2);
            let x = m * 2;
            px[0] = ((x + row) & 0xff) as u8;
            if px.len() > 1 {
                px[1] = ((m + row + frame) & 0xff) as u8;
            }
            if px.len() > 2 {
                px[2] = ((x + 1 + row) & 0xff) as u8;
            }
            if px.len() > 3 {
                px[3] = (((m ^ row) + frame) & 0xff) as u8;
            }
        }
        Ok(n)
    }
}

/// Is this a harness boot?
///
/// `BOOT_TEST_MODE` is the loader's ESP `test_mode` flag, but it is not
/// reliable at test time: QEMU boots the prebuilt `esp_fat32.img`, while the
/// harness writes `esp/efi/boot/test_mode` only after that image was built,
/// so the loader often never sees it. The harness also writes `/test_mode`
/// into the root filesystem (`disk.img`) before every test, and init.sh /
/// draginit key off exactly that file -- so checking it here is the reliable
/// marker. Either signal means "harness boot"; an interactive boot has
/// neither.
fn harness_boot() -> bool {
    if crate::BOOT_TEST_MODE.load(Ordering::Relaxed) {
        return true;
    }
    crate::fs::lookup("test_mode").is_some()
}

/// Register the synthetic camera once per boot, if this is a test boot.
///
/// Idempotent and cheap after the first call (one atomic load). Must run in
/// process context (it allocates the `Arc`, and the registry lock disables
/// interrupts). A failed registration (registry full) is not retried: the
/// table is fixed-capacity and nothing unregisters.
pub fn ensure_registered() {
    static DONE: AtomicBool = AtomicBool::new(false);
    // Serializes the one registration: a second opener must not proceed to
    // look the node up before the winner's entry is in the registry. Held
    // only across a short allocation + insert.
    static INIT: SpinLock<()> = SpinLock::named("TESTCAM_INIT", ());

    if DONE.load(Ordering::Acquire) {
        return;
    }
    let _init = INIT.lock();
    if DONE.load(Ordering::Acquire) {
        return;
    }
    if harness_boot() {
        match register_video_source("testcam", Arc::new(TestCam::new())) {
            Ok(index) => {
                crate::dprintln!("[media] testcam: synthetic camera at /dev/video{}", index)
            }
            Err(_) => crate::dprintln!("[media] testcam: registry rejected the synthetic camera"),
        }
    }
    DONE.store(true, Ordering::Release);
}
