//! USB Audio Class (UAC1/UAC2) playback over xHCI isochronous OUT.
//!
//! The configuration descriptor blob (class-specific AC/AS descriptors
//! included) is parsed once during enumeration; the isochronous OUT endpoint
//! is configured by `xhci`; and the device is registered with the sound core
//! as a PCM playback backend *after* the XHCI lock is dropped
//! (`register_pending_from_xhci`). The backend feeds the xHCI isoc engine
//! from the ALSA ring and its `pointer()` is a lock-free read of the bytes the
//! controller reports consumed.
//!
//! Slice scope: playback only (isochronous OUT). The feature unit's mute and
//! master volume are initialised to "unmuted, 0 dB" at registration; mixer
//! elements for them (and capture through isochronous IN) are not exposed to
//! user space yet.

#![allow(unused)]

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use crate::arch::sync::spinlock::SpinLock;
use crate::errno::*;

use super::xhci::{self, Xhci};
use crate::drivers::sound::params::{self, Hw};
use crate::drivers::sound::pcm::{Backend, Meta, Setup, Substream, Trigger};
use crate::drivers::sound::{self as snd, Card, Pcm, PLAYBACK};

/// ALSA ring cap for one USB audio stream. 64 KiB at 48 kHz stereo S16 is
/// ~170 ms of audio: enough to survive an idle-loop service gap.
const BUFFER_BYTES_MAX: u32 = 64 * 1024;
/// Isochronous packet size cap (HS high-bandwidth: 1024 * 3).
const PACKET_BYTES_MAX: usize = 3 * 1024;

// ── Class-specific descriptor constants (UAC1: Audio Class 1.0 spec §4,
//    UAC2: Audio Class 2.0 spec §4) ─────────────────────────────────────────
const DESC_INTERFACE: u8 = 0x04;
const DESC_ENDPOINT: u8 = 0x05;
const DESC_CS_INTERFACE: u8 = 0x24;
const DESC_CS_ENDPOINT: u8 = 0x25;

const IFACE_CLASS_AUDIO: u8 = 0x01;
const SUBCLASS_AUDIOCONTROL: u8 = 0x01;
const SUBCLASS_AUDIOSTREAMING: u8 = 0x02;

// AC interface descriptor subtypes.
const AC_HEADER: u8 = 0x01;
const AC_INPUT_TERMINAL: u8 = 0x02;
const AC_OUTPUT_TERMINAL: u8 = 0x03;
const AC_FEATURE_UNIT: u8 = 0x06;
const AC_CLOCK_SOURCE: u8 = 0x0A; // UAC2 only

// AS interface descriptor subtypes.
const AS_GENERAL: u8 = 0x01;
const AS_FORMAT_TYPE: u8 = 0x02;

// Endpoint attributes.
const EP_ATTR_ISOC: u8 = 0x01;

// Terminal types (UAC1 Table A-2 / UAC2 Table A-1).
const TT_SPEAKER: u16 = 0x0101;
const TT_HEADPHONES: u16 = 0x0302;
const TT_USB_STREAMING: u16 = 0x0101;
const TT_MICROPHONE: u16 = 0x0201;

// Control selectors.
const CS_SAMPLING_FREQ: u16 = 0x01;
const CS_MUTE: u16 = 0x01;
const CS_VOLUME: u16 = 0x02;

/// Little-endian field readers that never index past the descriptor.
fn le16(d: &[u8], o: usize) -> Option<u16> {
    let s = d.get(o..o + 2)?;
    Some(u16::from_le_bytes([s[0], s[1]]))
}
fn le24(d: &[u8], o: usize) -> Option<u32> {
    let s = d.get(o..o + 3)?;
    Some(s[0] as u32 | (s[1] as u32) << 8 | (s[2] as u32) << 16)
}

/// One AudioStreaming alternate setting that carries an isochronous endpoint.
#[derive(Clone)]
struct AsStream {
    iface: u8,
    alt: u8,
    terminal_link: u8,
    format_tag: u16,
    channels: u8,
    subframe: u8,
    bitres: u8,
    /// Discrete rates, or exactly two entries [min, max] when continuous.
    rates: Vec<u32>,
    continuous: bool,
    ep: u8,
    mps: u16,
    interval: u8,
    /// CS_ENDPOINT bmAttributes (UAC1: bit0 = sampling frequency control).
    ep_attr: u8,
}

impl AsStream {
    fn new(iface: u8, alt: u8) -> AsStream {
        AsStream {
            iface,
            alt,
            terminal_link: 0,
            format_tag: 0,
            channels: 0,
            subframe: 0,
            bitres: 0,
            rates: Vec::new(),
            continuous: false,
            ep: 0,
            mps: 0,
            interval: 1,
            ep_attr: 0,
        }
    }
    fn mult(&self) -> u8 {
        ((self.mps >> 11) & 0x03) as u8
    }
    fn max_packet(&self) -> u16 {
        self.mps & 0x07FF
    }
    fn packet_bytes(&self) -> usize {
        let m = self.mult() as usize;
        (self.max_packet() as usize) * (m + 1)
    }
}

/// Everything the AC descriptors told us.
struct Scan {
    version: u16,
    ac_iface: u8,
    out_terminal: Option<(u8, u16)>,
    in_terminal: Option<(u8, u16)>,
    feature_unit: u8,
    clock_id: u8,
    out_clock: u8,
    streams: Vec<AsStream>,
}

impl Scan {
    fn playback(&self) -> Option<&AsStream> {
        // Prefer the OUT stream whose terminal link is the speaker/headphone
        // output terminal, then any OUT stream.
        let linked = self.out_terminal.map(|(id, _)| id);
        self.streams
            .iter()
            .find(|s| s.ep & 0x80 == 0 && linked.map(|l| l == s.terminal_link).unwrap_or(false))
            .or_else(|| self.streams.iter().find(|s| s.ep & 0x80 == 0))
    }
}

/// Walk the whole configuration descriptor set. `None` when no audio
/// interface is described (the caller has already decided the device is
/// audio-class, so this is a malformed-descriptor case).
fn parse_config(cfg: &[u8]) -> Option<Scan> {
    let mut scan = Scan {
        version: 0x0100,
        ac_iface: 0,
        out_terminal: None,
        in_terminal: None,
        feature_unit: 0,
        clock_id: 0,
        out_clock: 0,
        streams: Vec::new(),
    };
    let mut cur_iface: u8 = 0;
    let mut cur_alt: u8 = 0;
    let mut cur_class: u8 = 0;
    let mut cur_sub: u8 = 0;
    let mut cur_as: Option<AsStream> = None;
    let mut seen_audio = false;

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
                // Flush the previous alternate setting.
                if let Some(s) = cur_as.take() {
                    if s.ep != 0 {
                        scan.streams.push(s);
                    }
                }
                cur_iface = d[2];
                cur_alt = d[3];
                cur_class = d[5];
                cur_sub = d[6];
                if cur_class == IFACE_CLASS_AUDIO {
                    seen_audio = true;
                    if cur_sub == SUBCLASS_AUDIOCONTROL {
                        scan.ac_iface = cur_iface;
                    } else if cur_sub == SUBCLASS_AUDIOSTREAMING {
                        let mut s = AsStream::new(cur_iface, cur_alt);
                        // The AS general descriptor is per interface, not per
                        // alt setting: inherit what an earlier alt told us.
                        if let Some(prev) = scan.streams.iter().rev().find(|p| p.iface == cur_iface) {
                            s.terminal_link = prev.terminal_link;
                            s.format_tag = prev.format_tag;
                        }
                        cur_as = Some(s);
                    }
                }
            }
            DESC_CS_INTERFACE if cur_class == IFACE_CLASS_AUDIO => {
                match cur_sub {
                    SUBCLASS_AUDIOCONTROL => match d.get(2).copied() {
                        Some(AC_HEADER) => {
                            if let Some(v) = le16(d, 3) {
                                scan.version = v;
                            }
                        }
                        Some(AC_INPUT_TERMINAL) => {
                            if let (Some(id), Some(tt)) = (d.get(3).copied(), le16(d, 4)) {
                                scan.in_terminal = Some((id, tt));
                            }
                        }
                        Some(AC_OUTPUT_TERMINAL) => {
                            if let (Some(id), Some(tt)) = (d.get(3).copied(), le16(d, 4)) {
                                scan.out_terminal = Some((id, tt));
                            }
                            if scan.version >= 0x0200 {
                                // UAC2 Output Terminal: bCSourceID at offset 8.
                                if let Some(c) = d.get(8).copied() {
                                    scan.out_clock = c;
                                }
                            }
                        }
                        Some(AC_FEATURE_UNIT) => {
                            if scan.feature_unit == 0 {
                                if let Some(id) = d.get(3).copied() {
                                    scan.feature_unit = id;
                                }
                            }
                        }
                        Some(AC_CLOCK_SOURCE) => {
                            if scan.clock_id == 0 {
                                if let Some(id) = d.get(3).copied() {
                                    scan.clock_id = id;
                                }
                            }
                        }
                        _ => {}
                    },
                    SUBCLASS_AUDIOSTREAMING => {
                        let Some(s) = cur_as.as_mut() else {
                            i += dlen;
                            continue;
                        };
                        match d.get(2).copied() {
                            Some(AS_GENERAL) => {
                                s.terminal_link = d.get(3).copied().unwrap_or(0);
                                if scan.version >= 0x0200 {
                                    // UAC2 AS General: bFormatType d[5],
                                    // bmFormats d[6..10], bNrChannels d[10].
                                    s.channels = d.get(10).copied().unwrap_or(0);
                                    s.format_tag = 0; // bmFormats is a bitmap, not a tag
                                } else {
                                    // UAC1 AS General: bDelay d[4], wFormatTag d[5..7].
                                    s.format_tag = le16(d, 5).unwrap_or(0);
                                }
                            }
                            Some(AS_FORMAT_TYPE) => {
                                if scan.version >= 0x0200 {
                                    // bFormatType d[3], bSubslotSize d[4],
                                    // bBitResolution d[5].
                                    s.subframe = d.get(4).copied().unwrap_or(0);
                                    s.bitres = d.get(5).copied().unwrap_or(0);
                                } else {
                                    // bFormatType d[3], bNrChannels d[4],
                                    // bSubframeSize d[5], bBitResolution d[6],
                                    // bSamFreqType d[7], tSamFreq[] at d[8].
                                    s.channels = d.get(4).copied().unwrap_or(0);
                                    s.subframe = d.get(5).copied().unwrap_or(0);
                                    s.bitres = d.get(6).copied().unwrap_or(0);
                                    match d.get(7).copied() {
                                        Some(0) => {
                                            s.continuous = true;
                                            if let (Some(lo), Some(hi)) = (le24(d, 8), le24(d, 11)) {
                                                s.rates.push(lo);
                                                s.rates.push(hi);
                                            }
                                        }
                                        Some(n) => {
                                            for k in 0..n as usize {
                                                if let Some(r) = le24(d, 8 + k * 3) {
                                                    s.rates.push(r);
                                                }
                                            }
                                        }
                                        None => {}
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
            DESC_ENDPOINT if dlen >= 7 && cur_class == IFACE_CLASS_AUDIO => {
                if let Some(s) = cur_as.as_mut() {
                    let addr = d[2];
                    let attr = d[3];
                    if attr & 0x03 == EP_ATTR_ISOC {
                        s.ep = addr;
                        s.mps = le16(d, 4).unwrap_or(0);
                        s.interval = d[6];
                    }
                }
            }
            DESC_CS_ENDPOINT if cur_class == IFACE_CLASS_AUDIO => {
                if let Some(s) = cur_as.as_mut() {
                    // CS_ENDPOINT: bDescriptorSubtype d[2] (1 = EP general).
                    if d.get(2).copied() == Some(1) {
                        s.ep_attr = d.get(3).copied().unwrap_or(0);
                    }
                }
            }
            _ => {}
        }
        i += dlen;
    }
    if let Some(s) = cur_as.take() {
        if s.ep != 0 {
            scan.streams.push(s);
        }
    }
    if !seen_audio {
        return None;
    }
    Some(scan)
}

/// Parameters captured at enumeration, consumed by the deferred
/// registration once the XHCI lock is released.
pub struct UacParams {
    pub slot: u8,
    pub version: u16,
    pub iface_ac: u8,
    pub iface_as: u8,
    pub alt: u8,
    pub out_ep: u8,
    pub out_dci: u32,
    pub mps: u16,
    pub mult: u8,
    pub interval: u8,
    pub channels: u8,
    pub subframe: u8,
    pub bitres: u8,
    pub rates: Vec<u32>,
    pub continuous: bool,
    pub clock_id: u8,
    pub feature_unit: u8,
    /// UAC1 CS endpoint bmAttributes bit0 (sampling-frequency control).
    pub rate_ctl: bool,
    pub terminal_type: u16,
}

impl UacParams {
    fn packet_bytes(&self) -> usize {
        (self.mps as usize) * ((self.mult as usize & 3) + 1)
    }
}

/// Enumerate one audio device: SET_CONFIGURATION, SET_INTERFACE(streaming
/// alt), CONFIG_ENDPOINT(isoc OUT). Called with `&mut Xhci` during
/// enumeration; returns the parameters for deferred sound-core registration.
pub(crate) fn attach(hc: &mut Xhci, slot: u8, speed: u32, cfg: &[u8]) -> Option<UacParams> {
    let scan = match parse_config(cfg) {
        Some(s) => s,
        None => {
            crate::dprintln!("[USB-AUDIO] slot {}: no audio descriptors", slot);
            return None;
        }
    };
    let stream = match scan.playback() {
        Some(s) => s.clone(),
        None => {
            crate::dprintln!("[USB-AUDIO] slot {}: no isochronous OUT stream (capture-only device)", slot);
            return None;
        }
    };
    let mps = stream.max_packet();
    if mps == 0 || stream.packet_bytes() > PACKET_BYTES_MAX {
        crate::dprintln!("[USB-AUDIO] slot {}: bad isoc OUT wMaxPacketSize {:#x}", slot, stream.mps);
        return None;
    }

    if !hc.ctrl_xfer(slot, 0x00, 0x09, 1, 0, 0, &mut []) {
        crate::dprintln!("[USB-AUDIO] slot {}: SET_CONFIGURATION failed", slot);
        return None;
    }
    // The streaming endpoint only exists in the non-zero alternate setting.
    if !hc.ctrl_xfer(slot, 0x01, 0x0B, stream.alt as u16, stream.iface as u16, 0, &mut []) {
        crate::dprintln!("[USB-AUDIO] slot {}: SET_INTERFACE({}, {}) failed", slot, stream.iface, stream.alt);
        return None;
    }
    if !hc.open_isoc_out(slot, speed, stream.ep, mps, stream.interval, stream.mult()) {
        crate::dprintln!("[USB-AUDIO] slot {}: isoc OUT endpoint setup failed", slot);
        return None;
    }

    let terminal_type = scan.out_terminal.map(|(_, t)| t).unwrap_or(0);
    let clock_id = if scan.clock_id != 0 { scan.clock_id } else { scan.out_clock };
    crate::dprintln!(
        "[USB-AUDIO] slot {}: UAC{} iface ac={} as={}/{} ep={:#x} mps={} mult={} ch={} {}bit rates={:?}",
        slot,
        if scan.version >= 0x0200 { 2 } else { 1 },
        scan.ac_iface,
        stream.iface,
        stream.alt,
        stream.ep,
        mps,
        stream.mult() + 1,
        stream.channels,
        stream.bitres,
        stream.rates
    );
    Some(UacParams {
        slot,
        version: scan.version,
        iface_ac: scan.ac_iface,
        iface_as: stream.iface,
        alt: stream.alt,
        out_ep: stream.ep,
        out_dci: 2 * (stream.ep & 0x0F) as u32,
        mps,
        mult: stream.mult(),
        interval: stream.interval,
        channels: stream.channels.max(1),
        subframe: stream.subframe,
        bitres: stream.bitres,
        rates: stream.rates,
        continuous: stream.continuous,
        clock_id,
        feature_unit: scan.feature_unit,
        rate_ctl: stream.ep_attr & 1 != 0,
        terminal_type,
    })
}

// ── PCM backend ─────────────────────────────────────────────────────────────

struct UacState {
    frame_bytes: usize,
    buffer_bytes: usize,
}

/// ALSA playback backend for one USB audio OUT endpoint. The xHCI isoc
/// engine owns the DMA from the ALSA ring; this backend only programs it and
/// maps its consumed-byte counter onto the PCM pointer.
pub struct UacBackend {
    slot: u8,
    dci: u32,
    packet_bytes: usize,
    channels: u8,
    rates: Vec<u32>,
    continuous: bool,
    version: u16,
    iface_ac: u8,
    iface_as: u8,
    out_ep: u8,
    clock_id: u8,
    rate_ctl: bool,
    st: SpinLock<UacState>,
}

impl UacBackend {
    fn new(p: &UacParams) -> UacBackend {
        UacBackend {
            slot: p.slot,
            dci: p.out_dci,
            packet_bytes: p.packet_bytes(),
            channels: p.channels.max(1),
            rates: p.rates.clone(),
            continuous: p.continuous,
            version: p.version,
            iface_ac: p.iface_ac,
            iface_as: p.iface_as,
            out_ep: p.out_ep,
            clock_id: p.clock_id,
            rate_ctl: p.rate_ctl || (p.version >= 0x0200 && p.clock_id != 0),
            st: SpinLock::new(UacState { frame_bytes: 0, buffer_bytes: 0 }),
        }
    }

    /// (rates mask, rate_min, rate_max) for `Hw`.
    fn rate_caps(&self) -> (u32, u32, u32) {
        if self.continuous && self.rates.len() >= 2 {
            let lo = self.rates[0].max(1);
            let hi = self.rates[1].max(lo);
            (params::RATE_CONTINUOUS, lo, hi)
        } else if self.rates.len() == 1 {
            let r = self.rates[0].max(1);
            let bit = params::KNOWN_RATES
                .iter()
                .position(|&k| k == r)
                .map(|i| 1u32 << i)
                .unwrap_or(params::RATE_CONTINUOUS);
            (bit, r, r)
        } else if !self.rates.is_empty() {
            let mut mask = 0u32;
            for &r in &self.rates {
                if let Some(i) = params::KNOWN_RATES.iter().position(|&k| k == r) {
                    mask |= 1 << i;
                }
            }
            let lo = *self.rates.iter().min().unwrap_or(&8000);
            let hi = *self.rates.iter().max().unwrap_or(&48000);
            (if mask == 0 { params::RATE_CONTINUOUS } else { mask }, lo, hi)
        } else {
            (params::RATE_CONTINUOUS, 8000, 48000)
        }
    }

    /// Program the device sample rate (UAC1: endpoint SAMPLING_FREQ_CONTROL,
    /// UAC2: clock-source CS_SAM_FREQ_CONTROL). Returns false only when the
    /// device was asked to change rate and the request failed.
    fn set_rate(&self, rate: u32) -> bool {
        if !self.rate_ctl {
            // No rate control: the advertised set must already contain the
            // requested rate (a continuous [min, max] pair, or a discrete
            // list).
            if self.rates.is_empty() {
                return true;
            }
            if self.continuous && self.rates.len() >= 2 {
                return rate >= self.rates[0] && rate <= self.rates[1];
            }
            return self.rates.contains(&rate);
        }
        if self.version >= 0x0200 {
            let mut data = rate.to_le_bytes();
            // Class, interface, host->device; SET_CUR(CS_SAM_FREQ_CONTROL);
            // wIndex = clock id << 8 | AC interface.
            xhci::ctrl_xfer_sync(
                self.slot,
                0x21,
                0x01,
                CS_SAMPLING_FREQ << 8,
                ((self.clock_id as u16) << 8) | self.iface_ac as u16,
                4,
                &mut data,
            )
        } else {
            let mut data = [rate as u8, (rate >> 8) as u8, (rate >> 16) as u8];
            // Class, endpoint, host->device; wIndex = endpoint << 8 | iface.
            xhci::ctrl_xfer_sync(
                self.slot,
                0x22,
                0x01,
                CS_SAMPLING_FREQ << 8,
                ((self.out_ep as u16) << 8) | self.iface_as as u16,
                3,
                &mut data,
            )
        }
    }
}

impl Backend for UacBackend {
    fn hw(&self) -> Hw {
        let (rates, rate_min, rate_max) = self.rate_caps();
        Hw {
            info: params::INFO_INTERLEAVED | params::INFO_NO_REWINDS,
            formats: 1u64 << params::FORMAT_S16_LE,
            subformats: 1,
            rates,
            rate_min,
            rate_max,
            channels_min: 1,
            channels_max: self.channels as u32,
            buffer_bytes_max: BUFFER_BYTES_MAX,
            period_bytes_min: 256,
            period_bytes_max: 16 * 1024,
            periods_min: 2,
            periods_max: 8,
            fifo_size: 0,
        }
    }

    fn buffer_bytes_max(&self) -> u32 {
        BUFFER_BYTES_MAX
    }

    fn hw_params(&self, s: &Setup) -> KResult<()> {
        if s.format != params::FORMAT_S16_LE {
            return Err(EINVAL);
        }
        if s.channels == 0 || s.channels > self.channels as u32 {
            return Err(EINVAL);
        }
        let frame_bytes = s.channels as usize * 2;
        if s.frame_bytes != frame_bytes {
            return Err(EINVAL);
        }
        if s.buffer_bytes == 0 || s.buffer_bytes % frame_bytes != 0 {
            return Err(EINVAL);
        }
        // Program the device rate first: a device that rejects it must not
        // be silently played at another rate.
        if !self.set_rate(s.rate) {
            crate::dprintln!("[USB-AUDIO] slot {}: rate {} rejected", self.slot, s.rate);
            return Err(EIO);
        }
        // Tear down any previous stream before re-pointing the engine; this
        // waits (bounded) for packets the controller still owns so the ALSA
        // ring cannot be freed under them.
        let _ = xhci::isoc_out_close(self.slot, 200);
        xhci::isoc_out_configure(
            self.slot,
            self.dci,
            s.ring.pa(),
            s.buffer_bytes,
            s.frame_bytes,
            self.packet_bytes,
        )
        .map_err(|_| EIO)?;
        let mut st = self.st.lock();
        st.frame_bytes = s.frame_bytes;
        st.buffer_bytes = s.buffer_bytes;
        Ok(())
    }

    fn hw_free(&self) -> KResult<()> {
        // The ALSA ring is freed once hw_free returns: the drain must have
        // finished by then, or in-flight isoc DMA would read freed memory.
        xhci::isoc_out_close(self.slot, 500).map_err(|_| EBUSY)?;
        let mut st = self.st.lock();
        st.frame_bytes = 0;
        st.buffer_bytes = 0;
        Ok(())
    }

    fn prepare(&self) -> KResult<()> {
        xhci::isoc_out_stop(self.slot);
        Ok(())
    }

    fn trigger(&self, t: Trigger) -> KResult<()> {
        match t {
            Trigger::Start | Trigger::PauseRelease => xhci::isoc_out_start(self.slot),
            Trigger::Stop | Trigger::PausePush => xhci::isoc_out_stop(self.slot),
        }
        Ok(())
    }

    fn pointer(&self) -> usize {
        let st = self.st.lock();
        if st.frame_bytes == 0 || st.buffer_bytes == 0 {
            return 0;
        }
        let frames = xhci::isoc_out_consumed_bytes(self.slot) / st.frame_bytes as u64;
        (frames % (st.buffer_bytes / st.frame_bytes) as u64) as usize
    }
}

// ── Registration ───────────────────────────────────────────────────────────

/// Deferred registration: drain the parameters captured under the XHCI lock
/// and create the sound card. Called with no locks held.
pub fn register_pending_from_xhci() {
    for (slot, p) in xhci::take_uac_params() {
        if let Err(e) = register_one(slot, p) {
            crate::dprintln!("[USB-AUDIO] slot {}: {}", slot, e);
        }
    }
}

fn register_one(slot: u8, p: UacParams) -> Result<(), &'static str> {
    init_feature_unit(&p);
    let backend = Arc::new(UacBackend::new(&p));
    let number = snd::next_card_number();
    let meta = Meta {
        card: number,
        device: 0,
        stream: PLAYBACK,
        id: String::from("USB Audio"),
        name: String::from("USB Audio Device"),
        subname: String::new(),
        dev_class: 0,
        dev_subclass: 0,
    };
    let playback = Substream::new(meta, backend);
    snd::register_card(Card {
        number,
        id: String::from("USB"),
        driver: String::from("USB-Audio"),
        shortname: String::from("USB Audio Device"),
        longname: String::from("USB Audio Class playback"),
        mixername: String::new(),
        components: String::from("USB-Audio"),
        elements: Vec::new(),
        pcms: Vec::from([Pcm {
            device: 0,
            id: String::from("USB Audio"),
            name: String::from("USB Audio Device"),
            dev_class: 0,
            dev_subclass: 0,
            streams: [Some(playback), None],
        }]),
    });
    crate::dprintln!(
        "[USB-AUDIO] slot {}: registered card {} ({} Hz..{} Hz, {} ch)",
        slot,
        number,
        p.rates.iter().min().copied().unwrap_or(0),
        p.rates.iter().max().copied().unwrap_or(0),
        p.channels
    );
    Ok(())
}

/// Put the feature unit in a known state: unmuted, master volume 0 dB.
/// (0 dB is 0 in both UAC1 and UAC2 1/256 dB units.) Failures are traced,
/// not fatal: a device without these controls still plays.
fn init_feature_unit(p: &UacParams) {
    if p.feature_unit == 0 {
        return;
    }
    let index = ((p.feature_unit as u16) << 8) | p.iface_ac as u16;
    let mut mute = [0u8; 1];
    let mute_ok = xhci::ctrl_xfer_sync(p.slot, 0x21, 0x01, CS_MUTE << 8, index, 1, &mut mute);
    let mut vol = [0u8; 2];
    let vol_ok = xhci::ctrl_xfer_sync(p.slot, 0x21, 0x01, CS_VOLUME << 8, index, 2, &mut vol);
    crate::dprintln!(
        "[USB-AUDIO] slot {}: feature unit {} init mute={} vol={}",
        p.slot,
        p.feature_unit,
        mute_ok,
        vol_ok
    );
}
