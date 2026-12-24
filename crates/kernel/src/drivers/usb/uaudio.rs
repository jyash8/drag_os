//! USB Audio Class (UAC1/UAC2) playback and capture over xHCI isochronous
//! endpoints.
//!
//! The configuration descriptor blob (class-specific AC/AS descriptors
//! included) is parsed once during enumeration ([`parse_config`]); the chosen
//! isochronous data endpoints are configured by `xhci::open_isoc_out` /
//! `xhci::open_isoc_in`; and the device is registered with the sound core as
//! an ALSA PCM *after* the XHCI lock is dropped
//! ([`register_pending_from_xhci`]).
//!
//! The ALSA ring is physically contiguous DMA memory owned by the sound core.
//! Playback (isoc OUT) hands its physical span to the xHCI isoc engine, which
//! submits one NORMAL TRB per isochronous packet straight out of it; the
//! backend's `pointer()` is a lock-free read of the bytes the controller
//! reports consumed. Capture (isoc IN) is the reverse: the xHCI engine stages
//! received packets and the backend's `pointer()` copies them into the ring.
//!
//! Descriptor-derived capabilities are authoritative. The PCM advertises
//! exactly the sample format encoded by the descriptor (subframe size + bit
//! resolution), the descriptor's channel count and its sample-rate set; a
//! format or rate the device did not describe is rejected with `EINVAL`, and
//! a rate the device refuses is `EIO` - the stream is never silently played at
//! another rate.
//!
//! Feedback endpoints of asynchronous isochronous OUT endpoints are parsed
//! ([`FeedbackEp`]), and the fixed-point sample they carry is decoded and
//! turned into the next packet length ([`feedback_q16`],
//! [`feedback_packet_bytes`]). The xHCI isoc engine still submits a fixed
//! packet length per TRB (`xhci.rs:1012-1045`), so the adjusted length cannot
//! be applied yet: playback keeps the rate-derived fixed pacing and the
//! needed engine hook is stated in `artifacts/ports/UAUDIO-COMPLETE.md`.
//!
//! Known transport limits (the xHCI isoc engine lives outside this module):
//! the per-packet length is a fixed integer, so a rate whose bytes-per-packet
//! is fractional (44100 Hz at 1 ms packets is 176.4 bytes) drifts slightly
//! against the device clock unless a feedback endpoint corrects it. And when
//! the ALSA ring size is not a multiple of the packet length the engine sends
//! one short packet per ring wrap. Both are reported, not hidden.

#![allow(unused)]

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use crate::sync::spinlock::SpinLock;
use crate::errno::*;

use super::xhci::{self, Xhci};
use crate::drivers::sound::params::{self, Hw};
use crate::drivers::sound::pcm::{Backend, Meta, Ring, Setup, Substream, Trigger};
use crate::drivers::sound::{self as snd, Card, Pcm, CAPTURE, PLAYBACK};

/// ALSA ring cap for one USB audio stream. 64 KiB at 48 kHz stereo S16 is
/// ~170 ms of audio: enough to survive an idle-loop service gap.
const BUFFER_BYTES_MAX: u32 = 64 * 1024;
/// Isochronous packet size cap (HS high-bandwidth: 1024 * 3).
const PACKET_BYTES_MAX: usize = 3 * 1024;
/// ALSA period limits shared by both directions.
const PERIOD_BYTES_MAX: usize = 16 * 1024;
const PERIODS_MAX: u32 = 32;
/// Smallest period anyone would want: one millisecond at 48 kHz stereo S16.
const PERIOD_BYTES_FLOOR: usize = 256;
/// Drain budgets (ticks) for the isoc OUT engine. Bounded waits: a packet is
/// one isoch interval, so a handful of milliseconds is ample; the timeout is
/// for a wedged controller and fails the ALSA operation instead of hanging.
const DRAIN_TICKS_HP: u64 = 300;
const DRAIN_TICKS_FREE: u64 = 500;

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
const AC_CLOCK_SELECTOR: u8 = 0x0B; // UAC2 only

// AS interface descriptor subtypes.
const AS_GENERAL: u8 = 0x01;
const AS_FORMAT_TYPE: u8 = 0x02;

// Endpoint attributes.
const EP_ATTR_ISOC: u8 = 0x01;
/// bmAttributes bits 4:5 - 0 is a data endpoint, 1 feedback, 2 implicit
/// feedback data. Only data endpoints are programmed.
const EP_USAGE_MASK: u8 = 0x30;
/// Usage value 1: an IN endpoint carrying the rate feedback word.
const EP_USAGE_FEEDBACK: u8 = 0x10;
/// Usage value 2: the data endpoint itself carries the feedback word.
const EP_USAGE_IMPLICIT_FB: u8 = 0x20;

// CS_ENDPOINT descriptor subtypes (UAC1 §4.3.2.5, UAC2 §4.7.2).
const CS_EP_GENERAL: u8 = 0x01;
const CS_EP_FEEDBACK: u8 = 0x02;

// Terminal types (UAC1 Table A-2 / UAC2 Table A-1).
const TT_SPEAKER: u16 = 0x0301;
const TT_HEADPHONES: u16 = 0x0302;
const TT_MICROPHONE: u16 = 0x0201;

// Control selectors.
const CS_SAMPLING_FREQ: u16 = 0x01;
const CS_MUTE: u16 = 0x01;
const CS_VOLUME: u16 = 0x02;

// UAC request codes. UAC1 puts the direction in bRequest itself
// (SET_CUR=0x01, GET_CUR=0x81); UAC2 uses one code with the direction in
// bmRequestType (CUR=0x01, RANGE=0x02).
const UAC1_GET_CUR: u8 = 0x81;
const UAC1_GET_MIN: u8 = 0x82;
const UAC1_GET_MAX: u8 = 0x83;
const UAC1_GET_RES: u8 = 0x84;
const UAC2_GET_CUR: u8 = 0x01;
const UAC2_GET_RANGE: u8 = 0x02;
const SET_CUR: u8 = 0x01;
/// Rate ranges parsed from one GET_RANGE reply are capped: the ALSA rate mask
/// has 20 known-rate bits and a continuous interval only needs its bounds.
const MAX_RATE_RANGES: usize = 4;
const MAX_RATES: usize = 32;

/// Little-endian field readers that never index past the descriptor.
fn le16(d: &[u8], o: usize) -> Option<u16> {
    let s = d.get(o..o + 2)?;
    Some(u16::from_le_bytes([s[0], s[1]]))
}
fn le24(d: &[u8], o: usize) -> Option<u32> {
    let s = d.get(o..o + 3)?;
    Some(s[0] as u32 | (s[1] as u32) << 8 | (s[2] as u32) << 16)
}
fn le32(d: &[u8], o: usize) -> Option<u32> {
    let s = d.get(o..o + 4)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

/// The ALSA format a UAC type-I format descriptor (subframe size in bytes,
/// bit resolution in bits) maps to. This is the same mapping Linux's
/// `sound/usb/format.c` uses for UAC1/UAC2 PCM: the ring bytes are handed to
/// the device verbatim, so the advertised ALSA format must match the wire
/// layout exactly.
fn pcm_format(subframe: u8, bitres: u8) -> Option<u32> {
    match (subframe, bitres) {
        (1, 8) => Some(params::FORMAT_U8),
        (2, 16) => Some(params::FORMAT_S16_LE),
        (3, 24) => Some(params::FORMAT_S24_3LE),
        (4, 24) => Some(params::FORMAT_S24_LE),
        (4, 32) => Some(params::FORMAT_S32_LE),
        _ => None,
    }
}

/// Preference among supported formats of one alternate setting: 16-bit
/// stereo is the most interoperable, packed 24-bit beats padded variants.
fn format_rank(subframe: u8, bitres: u8) -> Option<u8> {
    match (subframe, bitres) {
        (2, 16) => Some(4),
        (3, 24) => Some(3),
        (4, 24) => Some(2),
        (4, 32) => Some(1),
        (1, 8) => Some(0),
        _ => None,
    }
}

/// Bit k of the ALSA rate mask stands for `KNOWN_RATES[k]`; rates outside the
/// list are only expressible as a continuous interval.
fn rate_index(r: u32) -> Option<usize> {
    params::KNOWN_RATES.iter().position(|&k| k == r)
}

/// (rates mask, rate_min, rate_max) for `Hw`, from the descriptor's rate set.
///
/// * continuous: one `[min, max]` interval (or a single rate if min == max);
/// * discrete:   the known rates as mask bits (an unknown rate forces the
///   continuous fallback over the min..max span);
/// * empty set:  the device advertised nothing. If the rate is programmable
///   the UAC-mandated 8 kHz..48 kHz span is offered best-effort and a
///   refused SET_CUR is `EIO`; if it is not programmable the USB audio
///   default of 48 kHz is the only rate that can be accepted.
fn rate_caps(rates: &[u32], continuous: bool, rate_ctl: bool) -> (u32, u32, u32) {
    if continuous && rates.len() >= 2 {
        let lo = rates[0].max(1);
        let hi = rates[1].max(lo);
        if lo == hi {
            let bit = rate_index(lo).map(|i| 1u32 << i).unwrap_or(params::RATE_CONTINUOUS);
            return (bit, lo, hi);
        }
        return (params::RATE_CONTINUOUS, lo, hi);
    }
    if !rates.is_empty() {
        let mut mask = 0u32;
        for &r in rates {
            if let Some(i) = rate_index(r) {
                mask |= 1 << i;
            }
        }
        let lo = *rates.iter().min().unwrap_or(&48000);
        let hi = *rates.iter().max().unwrap_or(&48000);
        if mask != 0 {
            return (mask, lo, hi);
        }
        return (params::RATE_CONTINUOUS, lo, hi);
    }
    if rate_ctl {
        (params::RATE_CONTINUOUS, 8000, 48000)
    } else {
        (1 << rate_index(48000).unwrap_or(7), 48000, 48000)
    }
}

/// Whether `rate` is one the device described (or, with no description, one
/// that only a programmable device could still accept).
fn rate_allowed(rates: &[u32], continuous: bool, rate_ctl: bool, rate: u32) -> bool {
    if rates.is_empty() {
        return rate_ctl || rate == 48000;
    }
    if continuous && rates.len() >= 2 {
        return rate >= rates[0] && rate <= rates[1];
    }
    rates.contains(&rate)
}

/// How many isochronous packets the endpoint carries per second. UAC endpoints
/// are one packet per service interval: 1 ms frames on full speed, one
/// microframe (2^(bInterval-1)) on high speed.
fn packets_per_sec(speed: u32, interval: u8) -> u32 {
    // xHCI speed codes as this driver uses them: 3 = high speed,
    // 4 = super speed, everything else full/low speed (isoc never runs at
    // low speed). Mirrors the interval encoding in `xhci::config_isoc_ep`.
    match speed {
        3 | 4 => (8000u32 >> interval.saturating_sub(1).min(5)).max(1),
        _ => (1000u32 / interval.max(1) as u32).max(1),
    }
}

/// Decode one USB-audio feedback sample into Q16.16 samples per packet.
///
/// UAC1 (USB Audio 1.0 §3.7.2.2) sends an unsigned 10.14 fixed-point value in
/// 3 little-endian bytes; UAC2 (USB Audio 2.0 §2.3.1.1, USB 2.0 §5.12.4.2)
/// sends 16.16 in 4 little-endian bytes. The value is the device's absolute
/// consumption rate in samples per service interval, not a correction to the
/// nominal rate. Zero is not a legal rate (a device whose clock is not locked
/// may still send it), so it is rejected and the caller keeps pacing.
fn feedback_q16(uac2: bool, raw: &[u8]) -> Option<u32> {
    let v = if uac2 { le32(raw, 0)? } else { le24(raw, 0)? << 2 };
    (v != 0).then_some(v)
}

/// Packet length in bytes for one feedback sample: Q16.16 samples per packet
/// times the frame size, clamped to the endpoint's wMaxPacketSize span. A
/// rate below one frame still submits one byte so the packet is never empty
/// (an empty isoc TRB would be a zero-length packet, not a pace).
fn feedback_packet_bytes(q16: u32, frame_bytes: usize, max_packet: usize) -> usize {
    let bytes = ((q16 as u64) * (frame_bytes as u64)) >> 16;
    (bytes as usize).clamp(1, max_packet.max(1))
}

/// One terminal described by an AudioControl descriptor.
#[derive(Clone, Copy)]
struct Terminal {
    id: u8,
    terminal_type: u16,
    /// bSourceID (Output Terminals); 0 for Input Terminals.
    source: u8,
    /// UAC2 bCSourceID (the clock feeding this terminal); 0 in UAC1.
    clock: u8,
    /// bNrChannels (when the descriptor carries it).
    channels: u8,
}

/// One Feature Unit: `source` -> `id`, with one bmaControls word per channel
/// entry. Index 0 is the master channel, index k is channel k (1-based); bit 0
/// is mute and bit 1 is volume in both UAC1 and UAC2.
#[derive(Clone)]
struct FeatureUnit {
    id: u8,
    source: u8,
    controls: Vec<u32>,
}

impl FeatureUnit {
    /// Master-channel control bits (0 when the descriptor omitted them).
    fn master(&self) -> u32 {
        self.controls.first().copied().unwrap_or(0)
    }
    /// Control bits of one channel entry (0 for the master entry).
    fn channel(&self, ch: usize) -> u32 {
        self.controls.get(ch).copied().unwrap_or(0)
    }
}

/// The feedback endpoint of an asynchronous isochronous OUT stream. It is an
/// IN endpoint (bmAttributes bits 4:5 = 1) that returns one fixed-point rate
/// sample per service interval; the data endpoint's packet length follows it.
#[derive(Clone, Copy)]
struct FeedbackEp {
    /// Endpoint address (IN).
    addr: u8,
    /// wMaxPacketSize raw (bits 10:0 size, bits 12:11 extra transactions).
    mps: u16,
    /// bInterval of the feedback endpoint itself.
    interval: u8,
    /// CS_ENDPOINT Feedback Descriptor bRefresh (0 = not described).
    refresh: u8,
    /// CS_ENDPOINT Feedback Descriptor bSynchAddress.
    sync: u8,
}

impl FeedbackEp {
    /// Bytes of one feedback sample: UAC1 10.14 is 3 bytes, UAC2 16.16 is 4.
    fn sample_bytes(&self, uac2: bool) -> usize {
        if uac2 { 4 } else { 3 }
    }
}

#[derive(Clone, Copy)]
struct ClockSource {
    id: u8,
    /// UAC2 bmControls: bit 0 = frequency read, bit 1 = frequency write.
    controls: u8,
}

#[derive(Clone, Copy)]
struct ClockSelector {
    id: u8,
    first_source: u8,
}

/// One AudioStreaming interface alternate setting.
#[derive(Clone)]
struct AsStream {
    iface: u8,
    alt: u8,
    /// bTerminalLink: the AudioControl terminal this stream is attached to.
    terminal_link: u8,
    /// UAC1 wFormatTag (1 = PCM, 2 = PCM8); 0 for UAC2.
    format_tag: u16,
    /// UAC2 bmFormats bitmap (bit 0 PCM, bit 1 PCM8); 0 for UAC1.
    formats_bitmap: u32,
    /// bFormatType of the selected format descriptor (1 = type I).
    format_type: u8,
    /// Selected type-I format (highest `format_rank` seen).
    fmt_rank: u8,
    channels: u8,
    subframe: u8,
    bitres: u8,
    /// Discrete rates, or exactly two entries [min, max] when continuous.
    rates: Vec<u32>,
    continuous: bool,
    /// UAC1 CS_ENDPOINT bmAttributes bit 0: sampling-frequency control.
    ep_attr: u8,
    ep: u8,
    dir_in: bool,
    mps: u16,
    interval: u8,
    /// Feedback endpoint of an asynchronous OUT stream (None = fixed pacing).
    fb: Option<FeedbackEp>,
    /// The data endpoint itself carries the feedback word (usage 2).
    implicit_fb: bool,
}

impl AsStream {
    fn new(iface: u8, alt: u8) -> AsStream {
        AsStream {
            iface,
            alt,
            terminal_link: 0,
            format_tag: 0,
            formats_bitmap: 0,
            format_type: 0,
            fmt_rank: 0,
            channels: 0,
            subframe: 0,
            bitres: 0,
            rates: Vec::new(),
            continuous: false,
            ep_attr: 0,
            ep: 0,
            dir_in: false,
            mps: 0,
            interval: 1,
            fb: None,
            implicit_fb: false,
        }
    }
    fn mult(&self) -> u8 {
        ((self.mps >> 11) & 0x03) as u8
    }
    fn max_packet(&self) -> u16 {
        self.mps & 0x07FF
    }
    fn packet_bytes(&self) -> usize {
        self.max_packet() as usize * (self.mult() as usize + 1)
    }
    /// Whether the stream describes a linear-PCM format this kernel can hand
    /// to the device unchanged.
    fn pcm_like(&self) -> bool {
        self.format_type == 1 && (self.format_tag == 1 || self.format_tag == 2 || self.formats_bitmap & 0x3 != 0)
    }
    /// Alias settings of one interface are ordered; this picks the rate the
    /// card should default to: 48 kHz when the setting spans it, else the
    /// highest rate the setting offers.
    fn rate_score(&self) -> (u8, u32, u32) {
        let has48 = if self.continuous && self.rates.len() >= 2 {
            self.rates[0] <= 48000 && 48000 <= self.rates[1]
        } else {
            self.rates.contains(&48000)
        };
        let hi = self.rates.iter().max().copied().unwrap_or(0);
        let lo = self.rates.iter().min().copied().unwrap_or(0);
        (has48 as u8, hi, lo)
    }
}

/// Everything the AC/AS descriptors told us about one audio function.
struct Scan {
    version: u16,
    ac_iface: u8,
    in_terms: Vec<Terminal>,
    out_terms: Vec<Terminal>,
    feature_units: Vec<FeatureUnit>,
    clock_sources: Vec<ClockSource>,
    clock_selectors: Vec<ClockSelector>,
    streams: Vec<AsStream>,
}

impl Scan {
    fn terminal(&self, id: u8) -> Option<&Terminal> {
        self.in_terms
            .iter()
            .find(|t| t.id == id)
            .or_else(|| self.out_terms.iter().find(|t| t.id == id))
    }
    /// Follow the AudioControl graph forward from `start` (a terminal or unit
    /// id) to the Output Terminal that terminates it.
    fn sink_terminal(&self, start: u8) -> Option<&Terminal> {
        let mut cur = start;
        for _ in 0..32 {
            if let Some(t) = self.out_terms.iter().find(|t| t.id == cur) {
                return Some(t);
            }
            if let Some(f) = self.feature_units.iter().find(|f| f.source == cur) {
                cur = f.id;
                continue;
            }
            if let Some(t) = self.out_terms.iter().find(|t| t.source == cur) {
                cur = t.id;
                continue;
            }
            return None;
        }
        None
    }
    /// Follow the graph backward from `start` (an Output Terminal id) to the
    /// Input Terminal that feeds it (the microphone side of a capture path).
    fn source_terminal(&self, start: u8) -> Option<&Terminal> {
        let mut cur = start;
        for _ in 0..32 {
            if let Some(t) = self.in_terms.iter().find(|t| t.id == cur) {
                return Some(t);
            }
            if let Some(t) = self.out_terms.iter().find(|t| t.id == cur) {
                cur = t.source;
                continue;
            }
            if let Some(f) = self.feature_units.iter().find(|f| f.id == cur) {
                cur = f.source;
                continue;
            }
            return None;
        }
        None
    }
    /// The Feature Unit on the path leaving `link` (the stream's terminal).
    fn feature_on_path(&self, link: u8) -> Option<&FeatureUnit> {
        let mut cur = link;
        for _ in 0..32 {
            if let Some(f) = self.feature_units.iter().find(|f| f.source == cur) {
                return Some(f);
            }
            if let Some(t) = self.out_terms.iter().find(|t| t.source == cur) {
                cur = t.id;
                continue;
            }
            return None;
        }
        None
    }
    /// Resolve a clock id through Clock Selectors down to a Clock Source.
    fn resolve_clock(&self, id: u8) -> u8 {
        let mut cur = id;
        for _ in 0..8 {
            if self.clock_sources.iter().any(|c| c.id == cur) {
                return cur;
            }
            if let Some(s) = self.clock_selectors.iter().find(|s| s.id == cur) {
                cur = s.first_source;
                continue;
            }
            return 0;
        }
        0
    }
    /// The clock that paces `link`'s stream: the terminal's own clock when it
    /// names one, else the first clock in the function.
    fn clock_for_link(&self, link: u8) -> u8 {
        let direct = self.terminal(link).map(|t| t.clock).unwrap_or(0);
        let id = if direct != 0 {
            direct
        } else {
            self.out_terms
                .iter()
                .find(|t| t.clock != 0)
                .map(|t| t.clock)
                .or_else(|| self.in_terms.iter().find(|t| t.clock != 0).map(|t| t.clock))
                .unwrap_or(0)
        };
        let id = if id != 0 {
            id
        } else {
            self.clock_sources.first().map(|c| c.id).unwrap_or(0)
        };
        self.resolve_clock(id)
    }
    /// Best alternate setting for one direction among all streaming
    /// interfaces (see [`AsStream::rate_score`]).
    fn best_stream(&self, dir_in: bool) -> Option<&AsStream> {
        let mut best: Option<&AsStream> = None;
        for s in &self.streams {
            if s.ep == 0 || s.dir_in != dir_in || !s.pcm_like() || s.fmt_rank == 0 {
                continue;
            }
            if best.map(|b| s.rate_score() > b.rate_score()).unwrap_or(true) {
                best = Some(s);
            }
        }
        best
    }
}

/// Walk the whole configuration descriptor set. `None` when no audio
/// interface is described (the caller has already decided the device is
/// audio-class, so this is a malformed-descriptor case).
fn parse_config(cfg: &[u8]) -> Option<Scan> {
    let mut scan = Scan {
        version: 0x0100,
        ac_iface: 0,
        in_terms: Vec::new(),
        out_terms: Vec::new(),
        feature_units: Vec::new(),
        clock_sources: Vec::new(),
        clock_selectors: Vec::new(),
        streams: Vec::new(),
    };
    let mut cur_iface: u8 = 0;
    let mut cur_alt: u8 = 0;
    let mut cur_class: u8 = 0;
    let mut cur_sub: u8 = 0;
    let mut cur_as: Option<AsStream> = None;
    let mut last_general: Option<AsStream> = None;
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
                        scan.streams.push(s.clone());
                    }
                    last_general = Some(s);
                }
                cur_iface = d[2];
                cur_alt = d[3];
                cur_class = d[5];
                cur_sub = d[6];
                if cur_class == IFACE_CLASS_AUDIO {
                    seen_audio = true;
                    match cur_sub {
                        SUBCLASS_AUDIOCONTROL => scan.ac_iface = cur_iface,
                        SUBCLASS_AUDIOSTREAMING => {
                            let mut s = AsStream::new(cur_iface, cur_alt);
                            // AS general descriptors are per interface: an
                            // alternate setting that omits one inherits the
                            // previous setting's terminal link and format.
                            if let Some(prev) = &last_general {
                                if prev.iface == cur_iface {
                                    s.terminal_link = prev.terminal_link;
                                    s.format_tag = prev.format_tag;
                                    s.formats_bitmap = prev.formats_bitmap;
                                    s.format_type = prev.format_type;
                                    // UAC2 keeps bNrChannels in AS General; a
                                    // later alt that omits it inherits it. A
                                    // UAC1 format descriptor overwrites this
                                    // when it selects a format.
                                    s.channels = prev.channels;
                                }
                            }
                            cur_as = Some(s);
                        }
                        _ => {}
                    }
                }
            }
            DESC_CS_INTERFACE if cur_class == IFACE_CLASS_AUDIO => match cur_sub {
                SUBCLASS_AUDIOCONTROL => match d.get(2).copied() {
                    Some(AC_HEADER) => {
                        if let Some(v) = le16(d, 3) {
                            scan.version = v;
                        }
                    }
                    Some(AC_INPUT_TERMINAL) => {
                        if let Some(id) = d.get(3).copied() {
                            let v2 = scan.version >= 0x0200;
                            scan.in_terms.push(Terminal {
                                id,
                                terminal_type: le16(d, 4).unwrap_or(0),
                                source: 0,
                                clock: if v2 { d.get(7).copied().unwrap_or(0) } else { 0 },
                                channels: d.get(if v2 { 8 } else { 7 }).copied().unwrap_or(0),
                            });
                        }
                    }
                    Some(AC_OUTPUT_TERMINAL) => {
                        if let Some(id) = d.get(3).copied() {
                            let v2 = scan.version >= 0x0200;
                            scan.out_terms.push(Terminal {
                                id,
                                terminal_type: le16(d, 4).unwrap_or(0),
                                source: d.get(7).copied().unwrap_or(0),
                                clock: if v2 { d.get(8).copied().unwrap_or(0) } else { 0 },
                                channels: 0,
                            });
                        }
                    }
                    Some(AC_FEATURE_UNIT) => {
                        if let (Some(id), Some(src)) = (d.get(3).copied(), d.get(4).copied()) {
                            let mut controls: Vec<u32> = Vec::new();
                            if scan.version >= 0x0200 {
                                // UAC2: a 32-bit bmaControls word for the
                                // master channel and every channel, starting
                                // at d[5]; iFeature is the last byte.
                                for k in 0..((dlen.saturating_sub(6)) / 4).min(33) {
                                    controls.push(le32(d, 5 + 4 * k).unwrap_or(0));
                                }
                            } else if let Some(size) =
                                d.get(5).map(|s| (*s as usize).min(4))
                            {
                                // UAC1: bControlSize at d[5], then one
                                // bmaControls entry per channel plus the
                                // master, starting at d[6]; iFeature is the
                                // last byte.
                                if size > 0 {
                                    for k in 0..((dlen.saturating_sub(7)) / size).min(33) {
                                        let mut bits = 0u32;
                                        for b in 0..size {
                                            if let Some(x) = d.get(6 + k * size + b) {
                                                bits |= (*x as u32) << (8 * b);
                                            }
                                        }
                                        controls.push(bits);
                                    }
                                }
                            }
                            if !controls.is_empty() {
                                scan.feature_units.push(FeatureUnit { id, source: src, controls });
                            }
                        }
                    }
                    Some(AC_CLOCK_SOURCE) => {
                        if let Some(id) = d.get(3).copied() {
                            scan.clock_sources.push(ClockSource {
                                id,
                                controls: d.get(5).copied().unwrap_or(0),
                            });
                        }
                    }
                    Some(AC_CLOCK_SELECTOR) => {
                        if let (Some(id), Some(src)) = (d.get(3).copied(), d.get(5).copied()) {
                            scan.clock_selectors.push(ClockSelector { id, first_source: src });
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
                                // bFormatType d[5], bmFormats d[6..10],
                                // bNrChannels d[10].
                                s.format_type = d.get(5).copied().unwrap_or(0);
                                s.formats_bitmap = le32(d, 6).unwrap_or(0);
                                if let Some(ch) = d.get(10).copied() {
                                    s.channels = ch;
                                }
                            } else {
                                // bDelay d[4], wFormatTag d[5..7].
                                s.format_tag = le16(d, 5).unwrap_or(0);
                            }
                        }
                        Some(AS_FORMAT_TYPE) => {
                            // Only type I (linear PCM samples) is understood;
                            // type II/III have different layouts and are left
                            // unselected so the stream is not advertised.
                            if d.get(3).copied() != Some(1) {
                                i += dlen;
                                continue;
                            }
                            s.format_type = 1;
                            if scan.version >= 0x0200 {
                                // bSubslotSize d[4], bBitResolution d[5].
                                let (sf, br) = (
                                    d.get(4).copied().unwrap_or(0),
                                    d.get(5).copied().unwrap_or(0),
                                );
                                if let Some(rank) = format_rank(sf, br) {
                                    // Stored as rank + 1 so 0 means "none".
                                    let rank = rank + 1;
                                    if rank > s.fmt_rank {
                                        s.fmt_rank = rank;
                                        s.subframe = sf;
                                        s.bitres = br;
                                    }
                                }
                            } else {
                                // bNrChannels d[4], bSubframeSize d[5],
                                // bBitResolution d[6], bSamFreqType d[7],
                                // tSamFreq[] at d[8].
                                let (ch, sf, br) = (
                                    d.get(4).copied().unwrap_or(0),
                                    d.get(5).copied().unwrap_or(0),
                                    d.get(6).copied().unwrap_or(0),
                                );
                                if let Some(rank) = format_rank(sf, br) {
                                    // Stored as rank + 1 so 0 means "none".
                                    let rank = rank + 1;
                                    if rank > s.fmt_rank {
                                        s.fmt_rank = rank;
                                        s.channels = ch;
                                        s.subframe = sf;
                                        s.bitres = br;
                                        s.rates.clear();
                                        s.continuous = false;
                                        match d.get(7).copied() {
                                            Some(0) => {
                                                s.continuous = true;
                                                if let (Some(lo), Some(hi)) =
                                                    (le24(d, 8), le24(d, 11))
                                                {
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
                                        s.rates.sort_unstable();
                                        s.rates.dedup();
                                        s.rates.truncate(MAX_RATES);
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
                _ => {}
            },
            DESC_ENDPOINT if dlen >= 7 && cur_class == IFACE_CLASS_AUDIO => {
                if let Some(s) = cur_as.as_mut() {
                    let addr = d[2];
                    let attr = d[3];
                    let usage = attr & EP_USAGE_MASK;
                    if attr & 0x03 == EP_ATTR_ISOC {
                        match usage {
                            // Feedback endpoint: an IN pipe carrying the
                            // device's rate sample. It is not a PCM pipe and
                            // must never overwrite the data endpoint.
                            EP_USAGE_FEEDBACK => {
                                let mps = le16(d, 4).unwrap_or(0);
                                let interval = d[6];
                                let (refresh, sync) =
                                    s.fb.map(|f| (f.refresh, f.sync)).unwrap_or((0, 0));
                                s.fb = Some(FeedbackEp { addr, mps, interval, refresh, sync });
                            }
                            // Implicit feedback: the data endpoint's packets
                            // carry the rate sample after the audio payload.
                            EP_USAGE_IMPLICIT_FB => s.implicit_fb = true,
                            // First isochronous data endpoint of the setting.
                            _ => {
                                if s.ep == 0 {
                                    s.ep = addr;
                                    s.dir_in = addr & 0x80 != 0;
                                    s.mps = le16(d, 4).unwrap_or(0);
                                    s.interval = d[6];
                                }
                            }
                        }
                    }
                }
            }
            DESC_CS_ENDPOINT if cur_class == IFACE_CLASS_AUDIO => {
                if let Some(s) = cur_as.as_mut() {
                    match d.get(2).copied() {
                        // CS_ENDPOINT general: bmAttributes d[3]. UAC1 bit 0
                        // is the sampling-frequency control; UAC2 keeps the
                        // rate control on the clock.
                        Some(CS_EP_GENERAL) => s.ep_attr = d.get(3).copied().unwrap_or(0),
                        // CS_ENDPOINT feedback: bRefresh d[3],
                        // bSynchAddress d[4].
                        Some(CS_EP_FEEDBACK) => {
                            if let Some(fb) = s.fb.as_mut() {
                                fb.refresh = d.get(3).copied().unwrap_or(0);
                                fb.sync = d.get(4).copied().unwrap_or(0);
                            }
                        }
                        _ => {}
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

/// One PCM direction of an audio function, as the ALSA backend needs it.
/// Populated from the descriptors during enumeration; no hardware access
/// happens through it later except rate programming (`program_rate`).
#[derive(Clone)]
struct StreamInfo {
    iface_ac: u8,
    terminal_link: u8,
    iface: u8,
    alt: u8,
    ep: u8,
    dci: u32,
    dir_in: bool,
    /// wMaxPacketSize: bits 10:0 size, bits 12:11 extra transactions.
    mps: u16,
    mult: u8,
    interval: u8,
    /// Isochronous packets per second at this endpoint's interval.
    pps: u32,
    channels: u8,
    subframe: u8,
    bitres: u8,
    /// ALSA format index matching subframe/bit resolution.
    format: u32,
    rates: Vec<u32>,
    continuous: bool,
    /// The device accepts a sampling-frequency SET_CUR.
    rate_ctl: bool,
    /// Cached GET_CUR result (0 = unknown), so a no-op rate change is not
    /// sent.
    rate_now: u32,
    /// UAC2 clock source (0 in UAC1).
    clock_id: u8,
    terminal_type: u16,
    /// Feedback endpoint of an asynchronous OUT stream (None = fixed pacing).
    fb: Option<FeedbackEp>,
    /// The OUT data endpoint itself carries the feedback word.
    implicit_fb: bool,
    /// UAC2 (16.16 feedback) rather than UAC1 (10.14).
    uac2: bool,
}

impl StreamInfo {
    fn max_packet_bytes(&self) -> usize {
        self.mps as usize * ((self.mult as usize & 3) + 1)
    }
    fn frame_bytes(&self) -> usize {
        self.channels as usize * self.subframe as usize
    }
    /// Packet length for the next OUT packet from one raw feedback sample.
    /// `None` when the stream has no feedback endpoint (fixed pacing stays)
    /// or the sample is malformed (zero rate). Clamped to wMaxPacketSize.
    fn next_packet_bytes(&self, raw: &[u8]) -> Option<usize> {
        if self.fb.is_none() && !self.implicit_fb {
            return None;
        }
        let q = feedback_q16(self.uac2, raw)?;
        Some(feedback_packet_bytes(q, self.frame_bytes(), self.max_packet_bytes()))
    }
    /// Smallest useful ALSA period: one packet, at least the floor, rounded
    /// up to a whole frame.
    fn period_bytes_min(&self) -> usize {
        let f = self.frame_bytes().max(1);
        let want = self.max_packet_bytes().max(PERIOD_BYTES_FLOOR);
        (want + f - 1) / f * f
    }
    fn period_bytes_max(&self) -> usize {
        PERIOD_BYTES_MAX.max(self.period_bytes_min())
    }

    /// Program the device's sampling frequency. Returns false when the device
    /// was asked to change rate and the request failed, or when the rate is
    /// not one the descriptors advertised.
    fn program_rate(&self, slot: u8, rate: u32) -> bool {
        if !rate_allowed(&self.rates, self.continuous, self.rate_ctl, rate) {
            return false;
        }
        if !self.rate_ctl {
            // No rate control: the advertised set must already contain it
            // (checked above).
            return true;
        }
        if self.clock_id != 0 {
            let mut data = rate.to_le_bytes();
            // Class, interface, host->device; SET_CUR(SAMPLING FREQ);
            // wIndex = clock id << 8 | AudioControl interface.
            xhci::ctrl_xfer_sync(
                slot,
                0x21,
                SET_CUR,
                CS_SAMPLING_FREQ << 8,
                ((self.clock_id as u16) << 8) | self.iface_ac as u16,
                4,
                &mut data,
            )
        } else {
            let mut data = [rate as u8, (rate >> 8) as u8, (rate >> 16) as u8];
            // Class, endpoint, host->device; wIndex = endpoint << 8 | interface.
            xhci::ctrl_xfer_sync(
                slot,
                0x22,
                SET_CUR,
                CS_SAMPLING_FREQ << 8,
                ((self.ep as u16) << 8) | self.iface as u16,
                3,
                &mut data,
            )
        }
    }
}

/// UAC2 GET_RANGE on a Clock Source's sampling-frequency control. Returns
/// the parsed rate set and whether it is a continuous interval.
fn uac2_rate_range(
    hc: &mut Xhci,
    slot: u8,
    iface_ac: u8,
    clock: u8,
) -> Option<(Vec<u32>, bool)> {
    let index = ((clock as u16) << 8) | iface_ac as u16;
    // Read wNumSubRanges first (as Linux does), then exactly that many
    // (dMIN, dMAX, dRES) triples - a device is not asked for more than it has.
    let mut hdr = [0u8; 2];
    if !hc.ctrl_xfer(
        slot,
        0xA1,
        UAC2_GET_RANGE,
        CS_SAMPLING_FREQ << 8,
        index,
        2,
        &mut hdr,
    ) {
        return None;
    }
    let n = (u16::from_le_bytes(hdr) as usize).min(MAX_RATE_RANGES);
    if n == 0 {
        return None;
    }
    let mut buf = [0u8; 12 * MAX_RATE_RANGES];
    if !hc.ctrl_xfer(
        slot,
        0xA1,
        UAC2_GET_RANGE,
        CS_SAMPLING_FREQ << 8,
        index,
        (12 * n) as u16,
        &mut buf[..12 * n],
    ) {
        return None;
    }
    let mut rates: Vec<u32> = Vec::new();
    let mut continuous = false;
    for k in 0..n {
        let (Some(lo), Some(hi), Some(res)) = (
            le32(&buf, k * 12),
            le32(&buf, 4 + k * 12),
            le32(&buf, 8 + k * 12),
        ) else {
            continue;
        };
        if lo == 0 || hi < lo {
            continue;
        }
        if lo == hi {
            rates.push(lo);
        } else if res > 0 && (hi - lo) / res <= MAX_RATES as u32 {
            let mut r = lo;
            while r <= hi {
                rates.push(r);
                match r.checked_add(res) {
                    Some(n) if n > r => r = n,
                    _ => break,
                }
            }
        } else {
            continuous = true;
            rates.push(lo);
            rates.push(hi);
        }
    }
    if rates.is_empty() {
        return None;
    }
    rates.sort_unstable();
    rates.dedup();
    if continuous {
        let lo = rates[0];
        let hi = *rates.last().unwrap();
        rates = Vec::from([lo, hi]);
    }
    rates.truncate(MAX_RATES);
    Some((rates, continuous))
}

/// UAC2 GET_CUR on the clock's sampling-frequency control (current rate).
fn uac2_rate_now(hc: &mut Xhci, slot: u8, iface_ac: u8, clock: u8) -> Option<u32> {
    let mut buf = [0u8; 4];
    let index = ((clock as u16) << 8) | iface_ac as u16;
    if !hc.ctrl_xfer(
        slot,
        0xA1,
        UAC2_GET_CUR,
        CS_SAMPLING_FREQ << 8,
        index,
        4,
        &mut buf,
    ) {
        return None;
    }
    let r = u32::from_le_bytes(buf);
    (r != 0).then_some(r)
}

/// UAC1 GET_CUR on the isochronous endpoint's sampling-frequency control.
fn uac1_rate_now(hc: &mut Xhci, slot: u8, ep: u8, iface: u8) -> Option<u32> {
    let mut buf = [0u8; 3];
    if !hc.ctrl_xfer(
        slot,
        0xA2,
        UAC1_GET_CUR,
        CS_SAMPLING_FREQ << 8,
        ((ep as u16) << 8) | iface as u16,
        3,
        &mut buf,
    ) {
        return None;
    }
    let r = buf[0] as u32 | (buf[1] as u32) << 8 | (buf[2] as u32) << 16;
    (r != 0).then_some(r)
}

/// Turn one parsed alternate setting into the backend's stream facts, querying
/// the device for rate information where the descriptors do not carry it
/// (UAC2 keeps rates on the Clock Source, not in the AS format descriptor).
fn make_stream(
    hc: &mut Xhci,
    slot: u8,
    speed: u32,
    scan: &Scan,
    s: &AsStream,
) -> Option<StreamInfo> {
    let format = pcm_format(s.subframe, s.bitres)?;
    let mut channels = s.channels;
    if channels == 0 {
        // UAC2 allows bNrChannels = 0 when the terminal carries the layout.
        channels = scan.terminal(s.terminal_link).map(|t| t.channels).unwrap_or(0);
    }
    if channels == 0 || channels > 32 {
        return None;
    }
    let mut rates = s.rates.clone();
    let mut continuous = s.continuous;
    // UAC1: sampling-frequency control is a CS_ENDPOINT capability bit.
    let mut rate_ctl = s.ep_attr & 1 != 0;
    let mut rate_now = 0u32;
    let mut clock_id = 0u8;
    if scan.version >= 0x0200 {
        clock_id = scan.clock_for_link(s.terminal_link);
        if clock_id != 0 {
            if let Some((r, c)) = uac2_rate_range(hc, slot, scan.ac_iface, clock_id) {
                rates = r;
                continuous = c;
            }
            rate_now = uac2_rate_now(hc, slot, scan.ac_iface, clock_id).unwrap_or(0);
            if let Some(cs) = scan.clock_sources.iter().find(|c| c.id == clock_id) {
                // bmControls bit 1: sampling frequency is programmable.
                rate_ctl = cs.controls & 0x02 != 0;
            }
        } else {
            rate_ctl = false;
        }
    } else if rate_ctl {
        rate_now = uac1_rate_now(hc, slot, s.ep, s.iface).unwrap_or(0);
    }
    let terminal_type = if !s.dir_in {
        scan.sink_terminal(s.terminal_link).map(|t| t.terminal_type)
    } else {
        scan.source_terminal(s.terminal_link).map(|t| t.terminal_type)
    }
    .unwrap_or(0);
    Some(StreamInfo {
        iface_ac: scan.ac_iface,
        terminal_link: s.terminal_link,
        iface: s.iface,
        alt: s.alt,
        ep: s.ep,
        dci: 2 * (s.ep & 0x0F) as u32 + s.dir_in as u32,
        dir_in: s.dir_in,
        mps: s.max_packet(),
        mult: s.mult(),
        interval: s.interval,
        pps: packets_per_sec(speed, s.interval),
        channels,
        subframe: s.subframe,
        bitres: s.bitres,
        format,
        rates,
        continuous,
        rate_ctl,
        rate_now,
        clock_id,
        terminal_type,
        fb: s.fb,
        implicit_fb: s.implicit_fb,
        uac2: scan.version >= 0x0200,
    })
}

/// Parameters captured at enumeration, consumed by the deferred registration
/// once the XHCI lock is released.
pub struct UacParams {
    slot: u8,
    version: u16,
    iface_ac: u8,
    feature_unit: u8,
    feature_controls: u32,
    /// Feature Unit controls reduced to mixer elements (see
    /// [`UacMixerControl`]); empty when the function has no Feature Unit.
    mixer: Vec<UacMixerControl>,
    out: Option<StreamInfo>,
    in_: Option<StreamInfo>,
}

/// Enumerate one audio device: SET_CONFIGURATION, SET_INTERFACE(streaming
/// alt) and endpoint configuration for each direction the descriptors offer.
/// Called with `&mut Xhci` during enumeration; returns the parameters for
/// deferred sound-core registration, or `None` when no usable PCM stream
/// exists (the probe then fails cleanly - no card is registered).
pub(crate) fn attach(hc: &mut Xhci, slot: u8, speed: u32, cfg: &[u8]) -> Option<UacParams> {
    let scan = match parse_config(cfg) {
        Some(s) => s,
        None => {
            crate::dprintln!("[USB-AUDIO] slot {}: no audio descriptors", slot);
            return None;
        }
    };
    let out = scan.best_stream(false).cloned();
    let inp = scan.best_stream(true).cloned();
    if out.is_none() && inp.is_none() {
        crate::dprintln!(
            "[USB-AUDIO] slot {}: no isochronous PCM data stream ({} streams parsed)",
            slot,
            scan.streams.len()
        );
        return None;
    }
    crate::dprintln!(
        "[USB-AUDIO] slot {}: UAC{} ac iface {}: in-term {} out-term {} feature {} clocks {} streams {}",
        slot,
        if scan.version >= 0x0200 { 2 } else { 1 },
        scan.ac_iface,
        scan.in_terms.len(),
        scan.out_terms.len(),
        scan.feature_units.len(),
        scan.clock_sources.len(),
        scan.streams.len()
    );

    // bConfigurationValue of the descriptor actually being used (index 5 of
    // the configuration descriptor); devices are not required to use 1.
    let config_value = cfg.get(5).copied().unwrap_or(1) as u16;
    if !hc.ctrl_xfer(slot, 0x00, 0x09, config_value, 0, 0, &mut []) {
        crate::dprintln!("[USB-AUDIO] slot {}: SET_CONFIGURATION failed", slot);
        return None;
    }

    let mut params = UacParams {
        slot,
        version: scan.version,
        iface_ac: scan.ac_iface,
        feature_unit: 0,
        feature_controls: 0,
        mixer: Vec::new(),
        out: None,
        in_: None,
    };

    if let Some(s) = out {
        'out: {
            let Some(info) = make_stream(hc, slot, speed, &scan, &s) else {
                crate::dprintln!(
                    "[USB-AUDIO] slot {}: OUT alt {}/{}: unsupported format {}-byte/{}-bit or no channels",
                    slot,
                    s.iface,
                    s.alt,
                    s.subframe,
                    s.bitres
                );
                break 'out;
            };
            // The streaming endpoint only exists in the non-zero alternate
            // setting.
            if !hc.ctrl_xfer(slot, 0x01, 0x0B, s.alt as u16, s.iface as u16, 0, &mut []) {
                crate::dprintln!(
                    "[USB-AUDIO] slot {}: SET_INTERFACE({}, {}) failed",
                    slot,
                    s.iface,
                    s.alt
                );
            } else if !hc.open_isoc_out(slot, speed, s.ep, info.mps, info.interval, info.mult) {
                crate::dprintln!("[USB-AUDIO] slot {}: isoc OUT endpoint setup failed", slot);
            } else {
                crate::dprintln!(
                    "[USB-AUDIO] slot {}: playback iface {}/{} ep {:#x} mps {} x{} pps {} ch {} {} {} Hz{}",
                    slot,
                    info.iface,
                    info.alt,
                    info.ep,
                    info.mps,
                    (info.mult as u32) + 1,
                    info.pps,
                    info.channels,
                    info.bitres,
                    if info.clock_id != 0 { "clock" } else { "" },
                    if info.rates.is_empty() {
                        String::from(" (unadvertised)")
                    } else if info.continuous {
                        alloc::format!(" [{}, {}]", info.rates[0], info.rates[1])
                    } else {
                        alloc::format!(" {:?}", info.rates)
                    }
                );
                if let Some(fb) = info.fb {
                    crate::dprintln!(
                        "[USB-AUDIO] slot {}: playback feedback ep {:#x} mps {} interval {} refresh {} sync {:#x} ({} fixed-point)",
                        slot,
                        fb.addr,
                        fb.mps & 0x07FF,
                        fb.interval,
                        fb.refresh,
                        fb.sync,
                        if info.uac2 { "16.16" } else { "10.14" }
                    );
                } else if info.implicit_fb {
                    crate::dprintln!(
                        "[USB-AUDIO] slot {}: playback uses implicit feedback in the data endpoint",
                        slot
                    );
                }
                params.out = Some(info);
            }
        }
    }

    if let Some(s) = inp {
        'cap: {
            let Some(info) = make_stream(hc, slot, speed, &scan, &s) else {
                crate::dprintln!(
                    "[USB-AUDIO] slot {}: IN alt {}/{}: unsupported format {}-byte/{}-bit or no channels",
                    slot,
                    s.iface,
                    s.alt,
                    s.subframe,
                    s.bitres
                );
                break 'cap;
            };
            if !hc.ctrl_xfer(slot, 0x01, 0x0B, s.alt as u16, s.iface as u16, 0, &mut []) {
                crate::dprintln!(
                    "[USB-AUDIO] slot {}: SET_INTERFACE({}, {}) failed",
                    slot,
                    s.iface,
                    s.alt
                );
            } else if !hc.open_isoc_in(slot, speed, s.ep, info.mps, info.interval, info.mult) {
                crate::dprintln!("[USB-AUDIO] slot {}: isoc IN endpoint setup failed", slot);
            } else {
                crate::dprintln!(
                    "[USB-AUDIO] slot {}: capture iface {}/{} ep {:#x} mps {} x{} ch {} {} bit",
                    slot,
                    info.iface,
                    info.alt,
                    info.ep,
                    info.mps,
                    (info.mult as u32) + 1,
                    info.channels,
                    info.bitres
                );
                params.in_ = Some(info);
            }
        }
    }

    finish_params(hc, &scan, params)
}

/// Attach the Feature Units on the configured paths to the parameters, both
/// as the legacy master init pair and as the ALSA mixer model. Returns `None`
/// only when neither stream could be configured.
fn finish_params(hc: &mut Xhci, scan: &Scan, mut params: UacParams) -> Option<UacParams> {
    if params.out.is_none() && params.in_.is_none() {
        return None;
    }
    let uac2 = params.version >= 0x0200;
    // Extract (terminal link, terminal type) first: the mixer push below
    // needs `&mut params`, so no borrow of params may stay alive across it.
    let paths: [(bool, Option<(u8, u16)>); 2] = [
        (false, params.out.as_ref().map(|s| (s.terminal_link, s.terminal_type))),
        (true, params.in_.as_ref().map(|s| (s.terminal_link, s.terminal_type))),
    ];
    for (dir_in, path) in paths {
        let Some((link, terminal_type)) = path else { continue };
        let Some(f) = scan.feature_on_path(link) else { continue };
        if params.feature_unit == 0 {
            params.feature_unit = f.id;
            params.feature_controls = f.master();
        }
        push_feature_controls(
            hc,
            params.slot,
            params.iface_ac,
            uac2,
            f,
            terminal_type,
            dir_in,
            &mut params.mixer,
        );
    }
    Some(params)
}

// ── Feature Unit mixer ─────────────────────────────────────────────────────

/// Fallback volume span when the device refuses its own range query:
/// -96 dB .. 0 dB in 1/256 dB units.
const VOLUME_FALLBACK: (i32, i32) = (-0x6000, 0);

/// One Feature Unit control reduced to what an ALSA mixer element needs.
///
/// `sound/ctl.rs`'s `ElementKind` is a closed enum with no USB-audio variant
/// (ctl.rs:148-182), so these controls cannot be attached to
/// `Card::elements` from this module. They are indexed in [`UAC_CONTROLS`]
/// and reachable through [`feature_ctl_read`]/[`feature_ctl_write`]; the
/// exact ctl.rs wiring is in `artifacts/ports/UAUDIO-COMPLETE.md`.
#[derive(Clone, Copy)]
pub struct UacMixerControl {
    /// ALSA element name ("PCM Playback Volume", ...).
    pub name: &'static str,
    /// ALSA element index: 0 = master channel, k = channel k.
    pub index: u32,
    slot: u8,
    ac_iface: u8,
    uac2: bool,
    unit: u8,
    channel: u8,
    /// Control selector: CS_MUTE or CS_VOLUME.
    selector: u16,
    switch: bool,
    /// Value bounds (1/256 dB for volume, 0..=1 for mute).
    pub min: i32,
    pub max: i32,
}

impl UacMixerControl {
    /// wValue = control selector << 8 | channel number (0 is the master
    /// channel; UAC1 §4.2.2.5, UAC2 §5.2.2.4).
    fn w_value(&self) -> u16 {
        (self.selector << 8) | self.channel as u16
    }
    /// wIndex = entity id << 8 | interface number (the AudioControl
    /// interface here; the unit lives on it).
    fn w_index(&self) -> u16 {
        ((self.unit as u16) << 8) | self.ac_iface as u16
    }
    /// One GET_CUR. UAC1 puts the direction in bRequest (0x81), UAC2 in
    /// bmRequestType (0xA1) with bRequest 0x01.
    fn read(&self) -> Option<i32> {
        let len: usize = if self.switch { 1 } else { 2 };
        let mut buf = [0u8; 2];
        if !xhci::ctrl_xfer_sync(
            self.slot,
            0xA1,
            if self.uac2 { UAC2_GET_CUR } else { UAC1_GET_CUR },
            self.w_value(),
            self.w_index(),
            len as u16,
            &mut buf[..len],
        ) {
            return None;
        }
        Some(if self.switch { buf[0] as i32 } else { i16::from_le_bytes(buf) as i32 })
    }
    /// One SET_CUR, clamped to the element bounds. Mute is one byte; volume
    /// is a signed 16-bit 1/256 dB value in both UAC1 and UAC2.
    fn write(&self, value: i32) -> bool {
        let v = value.clamp(self.min, self.max);
        let mut buf = [0u8; 2];
        let len: usize = if self.switch {
            buf[0] = (v != 0) as u8;
            1
        } else {
            buf = (v as i16).to_le_bytes();
            2
        };
        xhci::ctrl_xfer_sync(
            self.slot,
            0x21,
            SET_CUR,
            self.w_value(),
            self.w_index(),
            len as u16,
            &mut buf[..len],
        )
    }
}

/// Feature Unit controls of every registered USB audio device, indexed by the
/// `index` a USB-audio `ElementKind` variant would carry. Appended once per
/// card at registration, so indices are stable for the kernel's lifetime.
static UAC_CONTROLS: SpinLock<Vec<UacMixerControl>> = SpinLock::new(Vec::new());

/// Read mixer control `index` (the value a USB-audio `ElementKind::read`
/// would report). 0 for an unknown index or a failed USB request - the same
/// absent-device contract as the HDA jack and virtio control arms
/// (ctl.rs:297-315).
pub fn feature_ctl_read(index: u32) -> i32 {
    // Copy out under the registry lock, then drop it before the USB
    // transfer (lock order: no spinlock held across a device round trip).
    let c = { UAC_CONTROLS.lock().get(index as usize).copied() };
    c.and_then(|c| c.read()).unwrap_or(0)
}

/// Write mixer control `index`. `ENODEV` for an unknown index, `EIO` when the
/// device rejects the class request.
pub fn feature_ctl_write(index: u32, value: i32) -> KResult<()> {
    let c = { UAC_CONTROLS.lock().get(index as usize).copied() }.ok_or(ENODEV)?;
    if c.write(value) {
        Ok(())
    } else {
        Err(EIO)
    }
}

/// ALSA element names for one Feature Unit: the terminal type decides the
/// prefix (as in Linux's `usb_audio` mixer), the direction decides playback
/// vs capture.
fn mixer_names(terminal_type: u16, dir_in: bool) -> (&'static str, &'static str) {
    match (dir_in, terminal_type) {
        (false, TT_HEADPHONES) => ("Headphone Playback Volume", "Headphone Playback Switch"),
        (false, TT_SPEAKER) => ("Speaker Playback Volume", "Speaker Playback Switch"),
        (true, TT_MICROPHONE) => ("Mic Capture Volume", "Mic Capture Switch"),
        (true, _) => ("PCM Capture Volume", "PCM Capture Switch"),
        _ => ("PCM Playback Volume", "PCM Playback Switch"),
    }
}

/// Volume bounds (1/256 dB) of one Feature Unit channel: GET_MIN/GET_MAX for
/// UAC1, GET_RANGE for UAC2. `None` when the device refuses the request.
fn volume_range(
    hc: &mut Xhci,
    slot: u8,
    ac_iface: u8,
    unit: u8,
    channel: u8,
    uac2: bool,
) -> Option<(i32, i32)> {
    let index = ((unit as u16) << 8) | ac_iface as u16;
    let wvalue = (CS_VOLUME << 8) | channel as u16;
    if uac2 {
        // wNumSubRanges (2 bytes) then one (MIN, MAX, RES) triple of
        // signed 16-bit 1/256 dB values.
        let mut buf = [0u8; 8];
        if !hc.ctrl_xfer(slot, 0xA1, UAC2_GET_RANGE, wvalue, index, 8, &mut buf) {
            return None;
        }
        if u16::from_le_bytes([buf[0], buf[1]]) == 0 {
            return None;
        }
        let min = i16::from_le_bytes([buf[2], buf[3]]) as i32;
        let max = i16::from_le_bytes([buf[4], buf[5]]) as i32;
        (max >= min).then_some((min, max))
    } else {
        let mut lo = [0u8; 2];
        let mut hi = [0u8; 2];
        if !hc.ctrl_xfer(slot, 0xA1, UAC1_GET_MIN, wvalue, index, 2, &mut lo)
            || !hc.ctrl_xfer(slot, 0xA1, UAC1_GET_MAX, wvalue, index, 2, &mut hi)
        {
            return None;
        }
        let min = i16::from_le_bytes(lo) as i32;
        let max = i16::from_le_bytes(hi) as i32;
        (max >= min).then_some((min, max))
    }
}

/// One Feature Unit's per-channel controls appended to `out` (master entry
/// first, then channels 1.. in descriptor order).
fn push_feature_controls(
    hc: &mut Xhci,
    slot: u8,
    ac_iface: u8,
    uac2: bool,
    f: &FeatureUnit,
    terminal_type: u16,
    dir_in: bool,
    out: &mut Vec<UacMixerControl>,
) {
    let (vol_name, switch_name) = mixer_names(terminal_type, dir_in);
    // One range query per selector: channels of one Feature Unit share the
    // dB scale in practice, and this bounds enumeration to at most two
    // request pairs instead of two per channel.
    let mut vol_range: Option<(i32, i32)> = None;
    let mut range_queried = false;
    for ch in 0..f.controls.len().min(33) {
        let bits = f.channel(ch);
        let channel = ch as u8;
        if bits & 0x1 != 0 {
            out.push(UacMixerControl {
                name: switch_name,
                index: channel as u32,
                slot,
                ac_iface,
                uac2,
                unit: f.id,
                channel,
                selector: CS_MUTE,
                switch: true,
                min: 0,
                max: 1,
            });
        }
        if bits & 0x2 != 0 {
            if !range_queried {
                range_queried = true;
                vol_range = volume_range(hc, slot, ac_iface, f.id, channel, uac2);
            }
            let (min, max) = vol_range.unwrap_or(VOLUME_FALLBACK);
            out.push(UacMixerControl {
                name: vol_name,
                index: channel as u32,
                slot,
                ac_iface,
                uac2,
                unit: f.id,
                channel,
                selector: CS_VOLUME,
                switch: false,
                min,
                max,
            });
        }
    }
}

// ── PCM backends ───────────────────────────────────────────────────────────

/// Playback engine state: the ring span the xHCI isoc OUT engine is pointed
/// at, plus the per-rate packet length it was configured with. The ring
/// reference is deliberate: the PCM core frees its own reference when
/// hw_free returns, even when the drain failed, so a failed drain leaks this
/// one to keep the DMA memory valid (see `hw_free`).
struct PlayState {
    frame_bytes: usize,
    buffer_bytes: usize,
    packet_bytes: usize,
    data_pa: u64,
    ring: Option<Arc<Ring>>,
}

/// ALSA playback backend for one USB audio OUT endpoint. The xHCI isoc
/// engine owns the DMA from the ALSA ring; this backend only programs it and
/// maps its consumed-byte counter onto the PCM pointer.
pub struct UacPlayback {
    slot: u8,
    info: StreamInfo,
    st: SpinLock<PlayState>,
}

impl UacPlayback {
    fn new(slot: u8, info: StreamInfo) -> UacPlayback {
        UacPlayback {
            slot,
            info,
            st: SpinLock::new(PlayState {
                frame_bytes: 0,
                buffer_bytes: 0,
                packet_bytes: 0,
                data_pa: 0,
                ring: None,
            }),
        }
    }
    fn rate_caps(&self) -> (u32, u32, u32) {
        rate_caps(&self.info.rates, self.info.continuous, self.info.rate_ctl)
    }
    /// Packet length for one raw feedback sample, clamped to wMaxPacketSize.
    /// `None` without a feedback endpoint (fixed pacing) or on a malformed
    /// sample. The xHCI isoc engine does not call this yet: it submits a fixed
    /// packet length, so the value is advisory until the hook documented in
    /// `artifacts/ports/UAUDIO-COMPLETE.md` exists.
    fn next_packet_bytes(&self, raw: &[u8]) -> Option<usize> {
        self.info.next_packet_bytes(raw)
    }
}

impl Backend for UacPlayback {
    fn hw(&self) -> Hw {
        let (rates, rate_min, rate_max) = self.rate_caps();
        Hw {
            info: params::INFO_INTERLEAVED | params::INFO_NO_REWINDS,
            formats: 1u64 << self.info.format,
            subformats: 1,
            rates,
            rate_min,
            rate_max,
            channels_min: self.info.channels as u32,
            channels_max: self.info.channels as u32,
            buffer_bytes_max: BUFFER_BYTES_MAX,
            period_bytes_min: self.info.period_bytes_min() as u32,
            period_bytes_max: self.info.period_bytes_max() as u32,
            periods_min: 2,
            periods_max: PERIODS_MAX,
            fifo_size: 0,
        }
    }

    fn buffer_bytes_max(&self) -> u32 {
        BUFFER_BYTES_MAX
    }

    fn hw_params(&self, s: &Setup) -> KResult<()> {
        let i = &self.info;
        if s.format != i.format {
            return Err(EINVAL);
        }
        if s.channels != i.channels as u32 {
            return Err(EINVAL);
        }
        if s.frame_bytes != i.frame_bytes() {
            return Err(EINVAL);
        }
        if s.buffer_bytes == 0 || s.buffer_bytes % s.frame_bytes != 0 {
            return Err(EINVAL);
        }
        if s.period_bytes == 0 || s.period_bytes % s.frame_bytes != 0 {
            return Err(EINVAL);
        }
        if !rate_allowed(&i.rates, i.continuous, i.rate_ctl, s.rate) {
            return Err(EINVAL);
        }
        // Bytes the device consumes per packet at this rate. A fixed integer
        // cannot represent a fractional value (44100 * 4 / 1000 = 176.4), so
        // the floor is used; with a feedback endpoint the device-corrected
        // length would replace it (see `next_packet_bytes`), without one the
        // residual drift is the documented limit.
        let packet = (s.rate as u64 * s.frame_bytes as u64 / i.pps as u64) as usize;
        if packet == 0 || packet > i.max_packet_bytes() {
            return Err(EINVAL);
        }
        if i.fb.is_some() || i.implicit_fb {
            crate::dprintln!(
                "[USB-AUDIO] slot {}: OUT has {}feedback; pacing fixed at {} bytes/packet until xhci varies packet length",
                self.slot,
                if i.implicit_fb { "implicit " } else { "" },
                packet
            );
        }
        // Program the device rate first: a device that rejects it must not be
        // silently played at another rate.
        if !i.program_rate(self.slot, s.rate) {
            crate::dprintln!("[USB-AUDIO] slot {}: rate {} rejected", self.slot, s.rate);
            return Err(EIO);
        }
        // Tear down any previous stream before re-pointing the engine; this
        // waits (bounded) for packets the controller still owns so the ALSA
        // ring cannot be freed under them.
        xhci::isoc_out_close(self.slot, DRAIN_TICKS_HP).map_err(|_| EBUSY)?;
        xhci::isoc_out_configure(
            self.slot,
            i.dci,
            s.ring.pa(),
            s.buffer_bytes,
            s.frame_bytes,
            packet,
        )
        .map_err(|_| EIO)?;
        let mut st = self.st.lock();
        st.frame_bytes = s.frame_bytes;
        st.buffer_bytes = s.buffer_bytes;
        st.packet_bytes = packet;
        st.data_pa = s.ring.pa();
        st.ring = Some(s.ring.clone());
        Ok(())
    }

    fn hw_free(&self) -> KResult<()> {
        // The ALSA ring is freed once hw_free returns - even on error, the
        // core drops its reference - so the drain must have finished by then,
        // or in-flight isoc DMA would read freed memory. On a drain timeout
        // the ring reference is leaked deliberately to keep that memory alive.
        match xhci::isoc_out_close(self.slot, DRAIN_TICKS_FREE) {
            Ok(()) => {
                let mut st = self.st.lock();
                st.frame_bytes = 0;
                st.buffer_bytes = 0;
                st.packet_bytes = 0;
                st.data_pa = 0;
                st.ring = None;
                Ok(())
            }
            Err(e) => {
                let mut st = self.st.lock();
                if let Some(ring) = st.ring.take() {
                    core::mem::forget(ring);
                }
                st.frame_bytes = 0;
                st.buffer_bytes = 0;
                st.packet_bytes = 0;
                crate::dprintln!(
                    "[USB-AUDIO] slot {}: isoc OUT drain timeout ({}), ring kept alive",
                    self.slot,
                    e
                );
                Err(EBUSY)
            }
        }
    }

    fn prepare(&self) -> KResult<()> {
        // Stop and drain whatever the controller still owns, then re-point the
        // engine: `isoc_out_configure` resets the consumed-byte counter to 0 in
        // lockstep with the core's hw_ptr reset (`do_reset` in prepare).
        xhci::isoc_out_close(self.slot, DRAIN_TICKS_FREE).map_err(|_| EBUSY)?;
        let (pa, bytes, frame, packet) = {
            let st = self.st.lock();
            (st.data_pa, st.buffer_bytes, st.frame_bytes, st.packet_bytes)
        };
        if bytes == 0 {
            return Ok(());
        }
        xhci::isoc_out_configure(self.slot, self.info.dci, pa, bytes, frame, packet)
            .map_err(|_| EIO)
    }

    fn trigger(&self, t: Trigger) -> KResult<()> {
        match t {
            Trigger::Start | Trigger::PauseRelease => {
                let configured = { self.st.lock().buffer_bytes != 0 };
                if !configured {
                    return Err(EBADFD);
                }
                xhci::isoc_out_start(self.slot);
            }
            Trigger::Stop | Trigger::PausePush => xhci::isoc_out_stop(self.slot),
        }
        Ok(())
    }

    fn sync_stop(&self) {
        xhci::isoc_out_stop(self.slot);
    }

    fn pointer(&self) -> usize {
        let st = self.st.lock();
        if st.frame_bytes == 0 || st.buffer_bytes == 0 {
            return 0;
        }
        // Lock-free: the counter is an atomic the event drain updates.
        let frames = xhci::isoc_out_consumed_bytes(self.slot) / st.frame_bytes as u64;
        (frames % (st.buffer_bytes / st.frame_bytes) as u64) as usize
    }
}

/// Capture engine state: the ALSA ring being filled and the read/write
/// cursors in it. `total` is the monotonic byte count the PCM pointer is
/// derived from; `write_off` is where the next packet goes.
struct CapState {
    frame_bytes: usize,
    buffer_bytes: usize,
    packet_bytes: usize,
    write_off: usize,
    total: u64,
    /// The stream is armed and the core wants the data.
    started: bool,
    ring: Option<Arc<Ring>>,
    /// Staging buffer for `xhci::isoc_in_recv` (one packet).
    tmp: Vec<u8>,
}

/// ALSA capture backend for one USB audio IN endpoint. The xHCI isoc engine
/// receives packets into its own staging ring; `pointer()` moves them into
/// the ALSA ring (the PCM core reads them from there).
pub struct UacCapture {
    slot: u8,
    info: StreamInfo,
    st: SpinLock<CapState>,
}

impl UacCapture {
    fn new(slot: u8, info: StreamInfo) -> UacCapture {
        let packet_bytes = info.max_packet_bytes().max(1);
        UacCapture {
            slot,
            info,
            st: SpinLock::new(CapState {
                frame_bytes: 0,
                buffer_bytes: 0,
                packet_bytes,
                write_off: 0,
                total: 0,
                started: false,
                ring: None,
                tmp: alloc::vec![0u8; packet_bytes],
            }),
        }
    }
    fn rate_caps(&self) -> (u32, u32, u32) {
        rate_caps(&self.info.rates, self.info.continuous, self.info.rate_ctl)
    }
    /// Move every completed packet out of the xHCI staging queue. When
    /// `write` is set the bytes land in the ALSA ring at `write_off` and
    /// advance the pointer count; otherwise they are discarded (packets that
    /// completed before a prepare/reset). Runs under the PCM runtime lock
    /// (from `pointer`), so it may take the XHCI lock but must not park.
    fn drain(&self, st: &mut CapState, write: bool) -> usize {
        let mut moved = 0usize;
        // The staging queue holds at most MAX_ISOC_DONE packets; a bounded
        // budget keeps one pointer() call from monopolising the runtime lock.
        for _ in 0..64 {
            let n = match xhci::isoc_in_recv(self.slot, &mut st.tmp[..]) {
                Some(n) => n,
                None => break,
            };
            if n == 0 {
                continue;
            }
            if !write || st.buffer_bytes == 0 {
                continue;
            }
            let Some(ring) = st.ring.clone() else { continue };
            let off = st.write_off;
            let first = (st.buffer_bytes - off).min(n);
            if ring.write_at(off, &st.tmp[..first]).is_none() {
                continue;
            }
            if n > first {
                let _ = ring.write_at(0, &st.tmp[first..n]);
            }
            st.write_off = (off + n) % st.buffer_bytes;
            st.total += n as u64;
            moved += n;
        }
        moved
    }
}

impl Backend for UacCapture {
    fn hw(&self) -> Hw {
        let (rates, rate_min, rate_max) = self.rate_caps();
        Hw {
            info: params::INFO_INTERLEAVED | params::INFO_NO_REWINDS,
            formats: 1u64 << self.info.format,
            subformats: 1,
            rates,
            rate_min,
            rate_max,
            channels_min: self.info.channels as u32,
            channels_max: self.info.channels as u32,
            buffer_bytes_max: BUFFER_BYTES_MAX,
            period_bytes_min: self.info.period_bytes_min() as u32,
            period_bytes_max: self.info.period_bytes_max() as u32,
            periods_min: 2,
            periods_max: PERIODS_MAX,
            fifo_size: 0,
        }
    }

    fn buffer_bytes_max(&self) -> u32 {
        BUFFER_BYTES_MAX
    }

    fn hw_params(&self, s: &Setup) -> KResult<()> {
        let i = &self.info;
        if s.format != i.format {
            return Err(EINVAL);
        }
        if s.channels != i.channels as u32 {
            return Err(EINVAL);
        }
        if s.frame_bytes != i.frame_bytes() {
            return Err(EINVAL);
        }
        if s.buffer_bytes == 0 || s.buffer_bytes % s.frame_bytes != 0 {
            return Err(EINVAL);
        }
        if s.period_bytes == 0 || s.period_bytes % s.frame_bytes != 0 {
            return Err(EINVAL);
        }
        if !rate_allowed(&i.rates, i.continuous, i.rate_ctl, s.rate) {
            return Err(EINVAL);
        }
        if !i.program_rate(self.slot, s.rate) {
            crate::dprintln!("[USB-AUDIO] slot {}: capture rate {} rejected", self.slot, s.rate);
            return Err(EIO);
        }
        let mut st = self.st.lock();
        st.frame_bytes = s.frame_bytes;
        st.buffer_bytes = s.buffer_bytes;
        st.write_off = 0;
        st.total = 0;
        st.ring = Some(s.ring.clone());
        Ok(())
    }

    fn hw_free(&self) -> KResult<()> {
        xhci::isoc_in_stop(self.slot);
        let mut st = self.st.lock();
        st.started = false;
        st.ring = None;
        st.frame_bytes = 0;
        st.buffer_bytes = 0;
        Ok(())
    }

    fn prepare(&self) -> KResult<()> {
        xhci::isoc_in_stop(self.slot);
        let mut st = self.st.lock();
        st.started = false;
        st.write_off = 0;
        st.total = 0;
        // Discard what completed before the reset; packets that complete
        // later are dropped because `started` stays false until trigger.
        let _ = self.drain(&mut st, false);
        Ok(())
    }

    fn trigger(&self, t: Trigger) -> KResult<()> {
        match t {
            Trigger::Start | Trigger::PauseRelease => {
                let arm = {
                    let mut st = self.st.lock();
                    if st.buffer_bytes == 0 {
                        return Err(EBADFD);
                    }
                    let arm = !st.started;
                    st.started = true;
                    arm
                };
                if arm {
                    xhci::isoc_in_start(self.slot);
                }
            }
            Trigger::Stop | Trigger::PausePush => {
                let disarm = {
                    let mut st = self.st.lock();
                    let d = st.started;
                    st.started = false;
                    d
                };
                if disarm {
                    xhci::isoc_in_stop(self.slot);
                }
            }
        }
        Ok(())
    }

    fn sync_stop(&self) {
        xhci::isoc_in_stop(self.slot);
    }

    fn pointer(&self) -> usize {
        let mut st = self.st.lock();
        if st.frame_bytes == 0 || st.buffer_bytes == 0 {
            return 0;
        }
        let started = st.started;
        let _ = self.drain(&mut st, started);
        (st.total / st.frame_bytes as u64 % (st.buffer_bytes / st.frame_bytes) as u64) as usize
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

fn substream_meta(card: u32, stream: usize) -> Meta {
    Meta {
        card,
        device: 0,
        stream,
        id: String::from("USB Audio"),
        name: String::from("USB Audio"),
        subname: String::new(),
        dev_class: 0,
        dev_subclass: 0,
    }
}

fn register_one(slot: u8, p: UacParams) -> Result<(), &'static str> {
    init_feature_unit(&p);
    // Index the Feature Unit controls for the ctl.rs element variants sketched
    // in UAUDIO-COMPLETE.md; until that file carries them they are reachable
    // only through `feature_ctl_read`/`feature_ctl_write`.
    let mixer_controls = {
        let mut g = UAC_CONTROLS.lock();
        for c in &p.mixer {
            g.push(*c);
        }
        g.len()
    };
    let number = snd::next_card_number();
    let mut streams: [Option<Arc<Substream>>; 2] = [None, None];
    if let Some(info) = p.out.clone() {
        let backend = Arc::new(UacPlayback::new(slot, info));
        streams[PLAYBACK] = Some(Substream::new(substream_meta(number, PLAYBACK), backend));
    }
    if let Some(info) = p.in_.clone() {
        let backend = Arc::new(UacCapture::new(slot, info));
        streams[CAPTURE] = Some(Substream::new(substream_meta(number, CAPTURE), backend));
    }
    if streams[PLAYBACK].is_none() && streams[CAPTURE].is_none() {
        return Err("no PCM stream to register");
    }
    let directions = match (streams[PLAYBACK].is_some(), streams[CAPTURE].is_some()) {
        (true, true) => "playback+capture",
        (true, false) => "playback",
        (false, true) => "capture",
        _ => unreachable!(),
    };
    snd::register_card(Card {
        number,
        id: String::from("USB"),
        driver: String::from("USB-Audio"),
        shortname: String::from("USB Audio Device"),
        longname: String::from("USB Audio Class device"),
        mixername: String::new(),
        components: String::from("USB-Audio"),
        elements: Vec::new(),
        pcms: Vec::from([Pcm {
            device: 0,
            id: String::from("USB Audio"),
            name: String::from("USB Audio Device"),
            dev_class: 0,
            dev_subclass: 0,
            streams,
        }]),
    });
    crate::dprintln!(
        "[USB-AUDIO] slot {}: registered card {} ({}), {} feature-unit mixer control(s) indexed",
        slot,
        number,
        directions,
        mixer_controls
    );
    Ok(())
}

/// Put every Feature Unit control in a known state: unmuted, volume 0 dB
/// clamped to the element range (0 dB is 0 in both UAC1 and UAC2 1/256 dB
/// units). Failures are traced, not fatal: a device without these controls
/// still plays.
fn init_feature_unit(p: &UacParams) {
    if p.mixer.is_empty() {
        return;
    }
    let mut ok = 0usize;
    let mut failed = 0usize;
    for c in &p.mixer {
        let target = if c.switch { 0 } else { 0.clamp(c.min, c.max) };
        if c.write(target) {
            ok += 1;
        } else {
            failed += 1;
        }
    }
    crate::dprintln!(
        "[USB-AUDIO] slot {}: feature unit {} controls {:#x}: {} mixer control(s), init ok={} failed={}",
        p.slot,
        p.feature_unit,
        p.feature_controls,
        p.mixer.len(),
        ok,
        failed
    );
}
