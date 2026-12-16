//! USB Video Class (UVC 1.0/1.1) capture over xHCI isochronous IN.
//!
//! Enumeration parses the VC/VS descriptor set out of the configuration
//! blob, selects the streaming alternate setting, and configures the
//! isochronous IN endpoint. The device is exposed as a [`VideoSource`]
//! through [`register_video_source`] once the XHCI lock is dropped
//! (`register_pending_from_xhci`).
//!
//! ## Registry contract
//!
//! The source is registered into the media core's registry
//! (`crates/kernel/src/drivers/media/`), so `/dev/video<N>` resolves to this
//! camera: the core assigns the first free index at registration and the
//! V4L2 chardev layer opens the source by that index.
//!
//! ## Scope
//!
//! MJPEG and uncompressed (YUY2-style) isochronous IN streams. Payload
//! headers are parsed per packet (FID/EOF/PTS/SCR/ERR/HLE) and frames are
//! reassembled in a bounded buffer; the oldest complete frame wins over a
//! partial one. Bulk endpoints and still-image (interrupt) endpoints are not
//! supported.

#![allow(unused)]

use alloc::sync::Arc;
use alloc::vec::Vec;

use crate::arch::sync::spinlock::SpinLock;
use crate::drivers::usb::xhci::{self, Xhci};

// The media core owns the registry and the driver contract; this driver only
// implements the trait and registers (see module docs).
pub use crate::drivers::media::{register_video_source, VideoFormat, VideoSource};

// Positive errno values carried by the `Err(u64)` side of the trait.
const ERR_EIO: u64 = 5;
const ERR_EAGAIN: u64 = 11;
const ERR_ENODEV: u64 = 19;
const ERR_EINVAL: u64 = 22;
const ERR_ENOSPC: u64 = 28;

/// FourCC as V4L2 encodes it (`v4l2_fourcc`): bytes little-endian.
pub const FOURCC_MJPG: u32 = u32::from_le_bytes(*b"MJPG");
pub const FOURCC_YUY2: u32 = u32::from_le_bytes(*b"YUY2");

// ── Descriptor constants ────────────────────────────────────────────────────
const DESC_INTERFACE: u8 = 0x04;
const DESC_ENDPOINT: u8 = 0x05;
const DESC_CS_INTERFACE: u8 = 0x24;

const IFACE_CLASS_VIDEO: u8 = 0x0E;
const SUBCLASS_VIDEOCONTROL: u8 = 0x01;
const SUBCLASS_VIDEOSTREAMING: u8 = 0x02;

// VC interface descriptor subtypes.
const VC_HEADER: u8 = 0x01;
const VC_OUTPUT_TERMINAL: u8 = 0x03;

// VS interface descriptor subtypes.
const VS_INPUT_HEADER: u8 = 0x01;
const VS_FORMAT_UNCOMPRESSED: u8 = 0x06;
const VS_FRAME_UNCOMPRESSED: u8 = 0x07;
const VS_FORMAT_MJPEG: u8 = 0x04;
const VS_FRAME_MJPEG: u8 = 0x05;

// UVC class requests / selectors.
const UVC_SET_CUR: u8 = 0x01;
const UVC_GET_CUR: u8 = 0x81;
const VS_PROBE_CONTROL: u16 = 0x0100;
const VS_COMMIT_CONTROL: u16 = 0x0200;

/// UVC 1.1 `uvc_streaming_control` is 34 bytes (UVC 1.0: 26, no
/// bmFramingInfo/bPreferred/bMin/bMaxVersion tail).
const STREAMING_CONTROL_LEN_11: usize = 34;
const STREAMING_CONTROL_LEN_10: usize = 26;

/// cap on reassembled frame bytes (one 1080p MJPEG frame is well under it).
const MAX_FRAME_BYTES: usize = 2 * 1024 * 1024;

fn le16(d: &[u8], o: usize) -> Option<u16> {
    let s = d.get(o..o + 2)?;
    Some(u16::from_le_bytes([s[0], s[1]]))
}
fn le32(d: &[u8], o: usize) -> Option<u32> {
    let s = d.get(o..o + 4)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

/// One selectable (format, frame) pair.
#[derive(Clone)]
pub struct UvcFormat {
    pub format_index: u8,
    pub frame_index: u8,
    pub width: u32,
    pub height: u32,
    pub fourcc: u32,
    /// Default frame interval, 100 ns units.
    pub frame_interval: u32,
    pub max_frame_bytes: u32,
}

/// Streaming alt setting carrying the isochronous IN endpoint.
#[derive(Clone, Copy)]
struct VsAlt {
    alt: u8,
    ep: u8,
    mps: u16,
    interval: u8,
}

/// Parameters captured at enumeration, consumed by the deferred media
/// registration once the XHCI lock is released.
pub struct UvcParams {
    pub slot: u8,
    pub vc_iface: u8,
    pub vs_iface: u8,
    pub alt: u8,
    pub in_ep: u8,
    pub in_dci: u32,
    pub mps: u16,
    pub mult: u8,
    pub interval: u8,
    pub terminal_link: u8,
    pub clock: u32,
    pub bcd_uvc: u16,
    pub formats: Vec<UvcFormat>,
}

impl UvcParams {
    fn packet_bytes(&self) -> usize {
        (self.mps as usize) * ((self.mult as usize & 3) + 1)
    }
}

/// Parsed view of the video function's descriptors.
struct Scan {
    vc_iface: u8,
    vs_iface: u8,
    bcd_uvc: u16,
    clock: u32,
    terminal_link: u8,
    alts: Vec<VsAlt>,
    formats: Vec<UvcFormat>,
}

fn parse_config(cfg: &[u8]) -> Option<Scan> {
    let mut scan = Scan {
        vc_iface: 0,
        vs_iface: 0,
        bcd_uvc: 0x0100,
        clock: 0,
        terminal_link: 0,
        alts: Vec::new(),
        formats: Vec::new(),
    };
    let mut cur_iface: u8 = 0;
    let mut cur_alt: u8 = 0;
    let mut cur_class: u8 = 0;
    let mut cur_sub: u8 = 0;
    // Current format being described (frames follow their format).
    let mut cur_format: Option<(u8, u32)> = None; // (bFormatIndex, fourcc)
    let mut seen_video = false;

    let mut i = 0usize;
    while i + 2 <= cfg.len() {
        let dlen = cfg[i] as usize;
        if dlen < 2 || i + dlen > cfg.len() {
            break;
        }
        let dtype = cfg[i + 1];
        let d = &cfg[i..i + dlen];

        match dtype {
            DESC_INTERFACE if dlen >= 9 => {
                cur_iface = d[2];
                cur_alt = d[3];
                cur_class = d[5];
                cur_sub = d[6];
                if cur_class == IFACE_CLASS_VIDEO {
                    seen_video = true;
                    if cur_sub == SUBCLASS_VIDEOCONTROL {
                        scan.vc_iface = cur_iface;
                    } else if cur_sub == SUBCLASS_VIDEOSTREAMING {
                        scan.vs_iface = cur_iface;
                        cur_format = None;
                    }
                }
            }
            DESC_CS_INTERFACE if cur_class == IFACE_CLASS_VIDEO => match cur_sub {
                SUBCLASS_VIDEOCONTROL => match d.get(2).copied() {
                    Some(VC_HEADER) => {
                        // bcdUVC d[3..5], wTotalLength d[5..7],
                        // dwClockFrequency d[7..11].
                        scan.bcd_uvc = le16(d, 3).unwrap_or(0x0100);
                        scan.clock = le32(d, 7).unwrap_or(0);
                    }
                    Some(VC_OUTPUT_TERMINAL) => {
                        // Kept for the VS terminal link check: Output
                        // Terminal bSourceID is d[7].
                        let _ = d.get(3);
                    }
                    _ => {}
                },
                SUBCLASS_VIDEOSTREAMING => match d.get(2).copied() {
                    Some(VS_INPUT_HEADER) => {
                        // bNumFormats d[3], bEndpointAddress d[4],
                        // bTerminalLink d[6].
                        scan.terminal_link = d.get(6).copied().unwrap_or(0);
                    }
                    Some(VS_FORMAT_MJPEG) => {
                        if let Some(fi) = d.get(3).copied() {
                            cur_format = Some((fi, FOURCC_MJPG));
                        }
                    }
                    Some(VS_FORMAT_UNCOMPRESSED) => {
                        // bFormatIndex d[3], guidFormat d[5..21]: the GUID's
                        // first four bytes are the V4L2 FourCC for the
                        // common formats (YUY2/NV12/...).
                        if let Some(fi) = d.get(3).copied() {
                            let fourcc = d
                                .get(5..9)
                                .map(|g| u32::from_le_bytes([g[0], g[1], g[2], g[3]]))
                                .unwrap_or(0);
                            cur_format = Some((fi, fourcc));
                        }
                    }
                    Some(VS_FRAME_MJPEG) | Some(VS_FRAME_UNCOMPRESSED) => {
                        if let Some((fi, fourcc)) = cur_format {
                            if let (Some(fr), Some(w), Some(h)) =
                                (d.get(3).copied(), le16(d, 5), le16(d, 7))
                            {
                                let interval = le32(d, 25)
                                    .or_else(|| le32(d, 9))
                                    .unwrap_or(333_333);
                                let max_frame = le32(d, 21).unwrap_or(0);
                                scan.formats.push(UvcFormat {
                                    format_index: fi,
                                    frame_index: fr,
                                    width: w as u32,
                                    height: h as u32,
                                    fourcc,
                                    frame_interval: interval,
                                    max_frame_bytes: max_frame,
                                });
                            }
                        }
                    }
                    _ => {}
                },
                _ => {}
            },
            DESC_ENDPOINT if dlen >= 7 && cur_class == IFACE_CLASS_VIDEO && cur_sub == SUBCLASS_VIDEOSTREAMING => {
                let addr = d[2];
                let attr = d[3];
                if attr & 0x03 == 0x01 && addr & 0x80 != 0 {
                    scan.alts.push(VsAlt { alt: cur_alt, ep: addr, mps: le16(d, 4).unwrap_or(0), interval: d[6] });
                }
            }
            _ => {}
        }
        i += dlen;
    }
    if !seen_video || scan.formats.is_empty() || scan.alts.is_empty() {
        return None;
    }
    Some(scan)
}

/// Enumerate one video device: SET_CONFIGURATION, SET_INTERFACE(streaming
/// alt with the largest payload) and CONFIG_ENDPOINT(isoc IN). Called with
/// `&mut Xhci` during enumeration; returns the parameters for deferred
/// media registration.
pub(crate) fn attach(hc: &mut Xhci, slot: u8, speed: u32, cfg: &[u8]) -> Option<UvcParams> {
    let scan = match parse_config(cfg) {
        Some(s) => s,
        None => {
            crate::dprintln!("[USB-UVC] slot {}: no usable video descriptors", slot);
            return None;
        }
    };
    // Largest isochronous IN alt setting: UVC alt settings are ordered by
    // payload size, so this is the one that can carry the biggest frame.
    let alt = *scan.alts.iter().max_by_key(|a| a.mps)?;
    if alt.mps == 0 {
        crate::dprintln!("[USB-UVC] slot {}: zero wMaxPacketSize", slot);
        return None;
    }
    let mult = ((alt.mps >> 11) & 0x03) as u8;
    let mps = alt.mps & 0x07FF;

    if !hc.ctrl_xfer(slot, 0x00, 0x09, 1, 0, 0, &mut []) {
        crate::dprintln!("[USB-UVC] slot {}: SET_CONFIGURATION failed", slot);
        return None;
    }
    if !hc.ctrl_xfer(slot, 0x01, 0x0B, alt.alt as u16, scan.vs_iface as u16, 0, &mut []) {
        crate::dprintln!("[USB-UVC] slot {}: SET_INTERFACE({}, {}) failed", slot, scan.vs_iface, alt.alt);
        return None;
    }
    if !hc.open_isoc_in(slot, speed, alt.ep, mps, alt.interval, mult) {
        crate::dprintln!("[USB-UVC] slot {}: isoc IN endpoint setup failed", slot);
        return None;
    }
    let n_formats = scan.formats.len();
    crate::dprintln!(
        "[USB-UVC] slot {}: iface vc={} vs={}/{} ep={:#x} mps={} mult={} formats={} bcdUVC={:#x}",
        slot,
        scan.vc_iface,
        scan.vs_iface,
        alt.alt,
        alt.ep,
        mps,
        mult + 1,
        n_formats,
        scan.bcd_uvc
    );
    Some(UvcParams {
        slot,
        vc_iface: scan.vc_iface,
        vs_iface: scan.vs_iface,
        alt: alt.alt,
        in_ep: alt.ep,
        in_dci: 2 * (alt.ep & 0x0F) as u32 + 1,
        mps,
        mult,
        interval: alt.interval,
        terminal_link: scan.terminal_link,
        clock: scan.clock,
        bcd_uvc: scan.bcd_uvc,
        formats: scan.formats,
    })
}

// ── Runtime source ─────────────────────────────────────────────────────────

struct UvcState {
    /// Frame being reassembled for the current FID.
    assembling: Vec<u8>,
    cur_fid: u8,
    /// Last complete frame and its sequence number.
    latest: Vec<u8>,
    seq: u64,
    started: bool,
}

/// One registered UVC capture device.
pub struct UvcSource {
    slot: u8,
    vs_iface: u8,
    alt: u8,
    bcd_uvc: u16,
    clock: u32,
    packet_bytes: usize,
    entries: Vec<UvcFormat>,
    formats: Vec<VideoFormat>,
    current: SpinLock<Option<UvcFormat>>,
    st: SpinLock<UvcState>,
}

impl UvcSource {
    fn new(p: UvcParams) -> UvcSource {
        let packet_bytes = p.packet_bytes();
        let mut formats = Vec::new();
        for e in &p.formats {
            let vf = VideoFormat { width: e.width, height: e.height, pixelformat: e.fourcc };
            if !formats.contains(&vf) {
                formats.push(vf);
            }
        }
        crate::dprintln!("[USB-UVC] slot {}: {} formats, packet {} bytes", p.slot, formats.len(), packet_bytes);
        UvcSource {
            slot: p.slot,
            vs_iface: p.vs_iface,
            alt: p.alt,
            bcd_uvc: p.bcd_uvc,
            clock: p.clock,
            packet_bytes,
            entries: p.formats,
            formats,
            current: SpinLock::new(None),
            st: SpinLock::new(UvcState {
                assembling: Vec::new(),
                cur_fid: 0,
                latest: Vec::new(),
                seq: 0,
                started: false,
            }),
        }
    }

    /// Build the 34-byte (UVC 1.1) / 26-byte (UVC 1.0) streaming control
    /// payload for PROBE/COMMIT.
    fn streaming_control(&self, e: &UvcFormat, max_payload: u32) -> [u8; STREAMING_CONTROL_LEN_11] {
        let mut b = [0u8; STREAMING_CONTROL_LEN_11];
        b[0..2].copy_from_slice(&0u16.to_le_bytes()); // bmHint
        b[2] = e.format_index;
        b[3] = e.frame_index;
        b[4..8].copy_from_slice(&e.frame_interval.to_le_bytes());
        b[18..22].copy_from_slice(&e.max_frame_bytes.to_le_bytes());
        b[22..26].copy_from_slice(&max_payload.to_le_bytes());
        b[26..30].copy_from_slice(&self.clock.to_le_bytes());
        b
    }

    fn control_len(&self) -> usize {
        if self.bcd_uvc >= 0x0110 {
            STREAMING_CONTROL_LEN_11
        } else {
            STREAMING_CONTROL_LEN_10
        }
    }

    /// Parse one isochronous packet: strip the UVC payload header, append to
    /// the current frame, and publish on EOF. Bounded by MAX_FRAME_BYTES.
    fn parse_packet(&self, p: &[u8]) {
        if p.is_empty() {
            return;
        }
        let bm = p[0];
        let fid = bm & 0x01;
        let eof = bm & 0x02 != 0;
        let err = bm & 0x40 != 0;
        let hle = bm & 0x80 != 0;
        let mut hlen = 1usize;
        if bm & 0x04 != 0 {
            hlen += 4; // PTS
        }
        if bm & 0x08 != 0 {
            hlen += 6; // SCR
        }
        if hle {
            // HLE: bHeaderLength (byte 1) is the whole header length.
            hlen = p.get(1).copied().unwrap_or(0) as usize;
        }
        if hlen > p.len() {
            return;
        }
        let mut st = self.st.lock();
        if fid != st.cur_fid {
            st.cur_fid = fid;
            st.assembling.clear();
        }
        if err {
            st.assembling.clear();
            return;
        }
        let data = &p[hlen..];
        if st.assembling.len() + data.len() <= MAX_FRAME_BYTES {
            st.assembling.extend_from_slice(data);
        }
        if eof {
            let frame = core::mem::take(&mut st.assembling);
            if !frame.is_empty() {
                st.latest.clear();
                st.latest.extend_from_slice(&frame);
                st.seq = st.seq.wrapping_add(1);
            }
        }
    }
}

impl VideoSource for UvcSource {
    fn formats(&self) -> &[VideoFormat] {
        &self.formats
    }

    fn set_format(&self, f: VideoFormat) -> Result<VideoFormat, u64> {
        let entry = self
            .entries
            .iter()
            .find(|e| {
                e.width == f.width
                    && e.height == f.height
                    && (f.pixelformat == 0 || e.fourcc == f.pixelformat)
            })
            .cloned()
            .ok_or(ERR_EINVAL)?;
        xhci::isoc_in_stop(self.slot);
        {
            let mut st = self.st.lock();
            st.started = false;
            st.assembling.clear();
            st.latest.clear();
        }
        // Probe/Commit are defined on the streaming interface at alt 0.
        let _ = xhci::ctrl_xfer_sync(self.slot, 0x01, 0x0B, 0, self.vs_iface as u16, 0, &mut []);
        // Probe: SET_CUR then GET_CUR so the device may negotiate the
        // payload size down. Commit the negotiated values.
        let mut probe = self.streaming_control(&entry, (self.packet_bytes) as u32);
        let len = self.control_len();
        let ok = xhci::ctrl_xfer_sync(
            self.slot,
            0x21,
            UVC_SET_CUR,
            VS_PROBE_CONTROL,
            self.vs_iface as u16,
            len as u16,
            &mut probe[..len],
        );
        if !ok {
            crate::dprintln!("[USB-UVC] slot {}: PROBE SET_CUR failed", self.slot);
            return Err(ERR_EIO);
        }
        let got = xhci::ctrl_xfer_sync(
            self.slot,
            0xA1,
            UVC_GET_CUR,
            VS_PROBE_CONTROL,
            self.vs_iface as u16,
            len as u16,
            &mut probe[..len],
        );
        if !got {
            crate::dprintln!("[USB-UVC] slot {}: PROBE GET_CUR failed", self.slot);
            return Err(ERR_EIO);
        }
        let max_payload = le32(&probe, 22).unwrap_or(0) as usize;
        if max_payload > self.packet_bytes {
            crate::dprintln!(
                "[USB-UVC] slot {}: negotiated payload {} > endpoint packet {}",
                self.slot,
                max_payload,
                self.packet_bytes
            );
            return Err(ERR_ENOSPC);
        }
        if !xhci::ctrl_xfer_sync(
            self.slot,
            0x21,
            UVC_SET_CUR,
            VS_COMMIT_CONTROL,
            self.vs_iface as u16,
            len as u16,
            &mut probe[..len],
        ) {
            crate::dprintln!("[USB-UVC] slot {}: COMMIT SET_CUR failed", self.slot);
            return Err(ERR_EIO);
        }
        // Re-select the streaming alt setting (probe/commit ran at alt 0).
        if !xhci::ctrl_xfer_sync(self.slot, 0x01, 0x0B, self.alt as u16, self.vs_iface as u16, 0, &mut []) {
            crate::dprintln!("[USB-UVC] slot {}: SET_INTERFACE({}, {}) failed", self.slot, self.vs_iface, self.alt);
            return Err(ERR_EIO);
        }
        *self.current.lock() = Some(entry.clone());
        Ok(VideoFormat { width: entry.width, height: entry.height, pixelformat: entry.fourcc })
    }

    fn read_frame(&self, buf: &mut [u8]) -> Result<usize, u64> {
        let configured = self.current.lock().is_some();
        if !configured {
            return Err(ERR_EINVAL);
        }
        let need_start = {
            let mut st = self.st.lock();
            if st.started {
                false
            } else {
                st.started = true;
                true
            }
        };
        if need_start {
            xhci::isoc_in_start(self.slot);
        }
        let seen = self.st.lock().seq;
        let deadline = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64 + 1000;
        let mut pkt = alloc::vec![0u8; self.packet_bytes];
        loop {
            // Drain everything the controller queued; packets are bounded by
            // the staging ring (MAX_ISOC_IN_PACKETS) plus arrivals since.
            let mut drained = 0usize;
            while let Some(n) = xhci::isoc_in_recv(self.slot, &mut pkt) {
                if n > 0 {
                    self.parse_packet(&pkt[..n]);
                }
                drained += 1;
                if drained >= 256 {
                    break; // bounded per pass; the next pass continues
                }
            }
            {
                let st = self.st.lock();
                if st.seq != seen {
                    let n = st.latest.len().min(buf.len());
                    buf[..n].copy_from_slice(&st.latest[..n]);
                    return Ok(n);
                }
            }
            let now = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64;
            if now >= deadline {
                return Err(ERR_EAGAIN);
            }
            // Park one tick (bounded wait, released lock, interruptible by
            // the tick sweep); capture stays armed in the meantime.
            crate::tasks::block_current_thread(crate::tasks::PendingBlock::Sleep { deadline: now + 1 });
        }
    }
}

/// Deferred registration: drain the parameters captured under the XHCI lock
/// and publish the video source. Called with no locks held.
pub fn register_pending_from_xhci() {
    for (slot, p) in xhci::take_uvc_params() {
        let src = Arc::new(UvcSource::new(p));
        match register_video_source("uvc", src) {
            Ok(index) => crate::dprintln!(
                "[USB-UVC] slot {}: registered video source 'uvc' at /dev/video{}",
                slot,
                index
            ),
            Err(_) => crate::dprintln!(
                "[USB-UVC] slot {}: video source registry rejected 'uvc'",
                slot
            ),
        }
    }
}
