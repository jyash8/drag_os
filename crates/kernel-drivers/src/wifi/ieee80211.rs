//! Minimal IEEE 802.11 management-frame codec: the wire format only.
//!
//! This is the hardware-agnostic half of a WiFi stack. It knows the
//! management header, the beacon/probe-response fixed fields and the
//! information-element (IE) table; it knows nothing about radios,
//! firmware, DMA or cfg80211. [`super::scan`] drives it for discovery and
//! [`super::assoc`] for the join exchange; both reuse the same primitives.
//!
//! References: IEEE 802.11-2016 §9.3 (frame formats), §9.4 (management
//! frames) and Table 9-77 (element ids). Only the fields this driver acts
//! on are decoded; every other IE is carried through by [`IeIter`] and
//! ignored by the caller. Multi-byte fields are little-endian on the wire.

use core::fmt;

/// Protocol version 0: the only version 802.11 has ever defined.
pub const PROTOCOL_VERSION: u8 = 0;
/// Frame-control type: management.
pub const TYPE_MANAGEMENT: u8 = 0;
/// Frame-control type: data.
pub const TYPE_DATA: u8 = 2;

/// Data subtype: data (no QoS control field).
pub const SUBTYPE_DATA: u8 = 0;

/// Frame-control flag: ToDS. With FromDS clear, addr1 is the BSSID,
/// addr2 the source and addr3 the destination (802.11 §9.3.2.1).
pub const FC_FLAG_TO_DS: u16 = 0x0100;
/// Frame-control flag: FromDS. With ToDS clear, addr1 is the destination,
/// addr2 the BSSID and addr3 the source.
pub const FC_FLAG_FROM_DS: u16 = 0x0200;
/// Frame-control flag: protected frame (the body is ciphertext, not
/// LLC/SNAP).
pub const FC_FLAG_PROTECTED: u16 = 0x4000;
/// Frame-control flag: order. In a QoS data frame it means an HT control
/// field follows the QoS control field.
pub const FC_FLAG_ORDER: u16 = 0x8000;

/// Management subtype: association request.
pub const SUBTYPE_ASSOC_REQ: u8 = 0;
/// Management subtype: association response.
pub const SUBTYPE_ASSOC_RESP: u8 = 1;
/// Management subtype: probe request.
pub const SUBTYPE_PROBE_REQ: u8 = 4;
/// Management subtype: probe response.
pub const SUBTYPE_PROBE_RESP: u8 = 5;
/// Management subtype: beacon.
pub const SUBTYPE_BEACON: u8 = 8;
/// Management subtype: disassociation.
pub const SUBTYPE_DISASSOC: u8 = 10;
/// Management subtype: authentication.
pub const SUBTYPE_AUTH: u8 = 11;
/// Management subtype: deauthentication.
pub const SUBTYPE_DEAUTH: u8 = 12;

/// Fixed management header: frame control (2) + duration (2) + three
/// addresses (18) + sequence control (2).
pub const MGMT_HEADER_LEN: usize = 24;
/// Base data header: the same 24 bytes as the management header.
pub const DATA_HEADER_LEN: usize = 24;
/// Address-4 field, present only when ToDS and FromDS are both set (WDS).
pub const ADDR4_LEN: usize = 6;
/// QoS control field, present in every QoS data subtype.
pub const QOS_CONTROL_LEN: usize = 2;
/// HT control field, present in QoS data frames with the order bit set.
pub const HT_CONTROL_LEN: usize = 4;
/// Ethernet header: destination (6), source (6), ethertype (2). The FCS is
/// not part of the frame the driver sees (hardware appends/strips it).
pub const ETHERNET_HEADER_LEN: usize = 14;
/// Beacon/probe-response fixed fields after the header: timestamp (8),
/// beacon interval (2), capability information (2).
pub const BSS_FIXED_LEN: usize = 12;
/// Association-request fixed fields after the header: capability
/// information (2), listen interval (2).
pub const ASSOC_REQ_FIXED_LEN: usize = 4;
/// Association-response fixed fields after the header: capability
/// information (2), status code (2), association id (2).
pub const ASSOC_RESP_FIXED_LEN: usize = 6;
/// Authentication fixed fields after the header: algorithm number (2),
/// transaction sequence (2), status code (2).
pub const AUTH_FIXED_LEN: usize = 6;
/// Deauthentication/disassociation body: the reason code (2).
pub const REASON_FIXED_LEN: usize = 2;
/// Maximum SSID length (`SSID_MAX_LEN`, 802.11 §9.4.2.2).
pub const SSID_MAX_LEN: usize = 32;
/// Upper bound for one management frame handled by this driver (the
/// largest management frame this driver buffers).
pub const MAX_MGMT_FRAME: usize = 512;
/// Largest Ethernet frame on this interface: the 1500-byte MTU plus the
/// 14-byte header.
pub const MAX_ETHERNET_FRAME: usize = 1514;
/// Largest 802.11 data frame this driver buffers: a full Ethernet payload
/// (1500) plus the largest data header parsed here (24 + 6 + 2 + 4 = 36),
/// plus LLC/SNAP (8), with slack.
pub const MAX_DATA_FRAME: usize = 1560;
/// Wildcard/broadcast MAC address.
pub const BROADCAST: [u8; 6] = [0xff; 6];

// -- Information element ids (Table 9-77) ------------------------------------

/// SSID element.
pub const IE_SSID: u8 = 0;
/// Supported rates element.
pub const IE_SUPPORTED_RATES: u8 = 1;
/// DS parameter set (the channel).
pub const IE_DS_PARAMETER: u8 = 3;
/// Traffic indication map (carries the DTIM period).
pub const IE_TIM: u8 = 5;
/// RSN (WPA2) element.
pub const IE_RSN: u8 = 48;
/// Extended supported rates.
pub const IE_EXTENDED_RATES: u8 = 50;
/// Vendor-specific element (WPA lives here: Microsoft OUI + type 1).
pub const IE_VENDOR: u8 = 221;

/// Microsoft OUI followed by the WPA information-element type, the prefix
/// of the vendor-specific IE WPA uses (`WLAN_OUI_MICROSOFT`, type 1).
pub const WPA_IE_PREFIX: [u8; 4] = [0x00, 0x50, 0xf2, 0x01];

// -- Capability information bits (802.11 §9.4.1.4) ---------------------------

/// Capability: ESS (infrastructure BSS).
pub const CAPABILITY_ESS: u16 = 0x0001;
/// Capability: privacy (confidentiality required; the beacon-level hint
/// that some security element is present).
pub const CAPABILITY_PRIVACY: u16 = 0x0010;

/// Rate set advertised in probe requests: 1, 2, 5.5 and 11 Mbit/s with the
/// basic bit set, then 6, 9, 12 and 18 Mbit/s (units of 500 kbit/s).
pub const PROBE_RATES: [u8; 8] = [0x82, 0x84, 0x8b, 0x96, 0x0c, 0x12, 0x18, 0x24];

// -- Authentication (802.11 §9.4.1.1) ----------------------------------------

/// Open-system authentication: no challenge, the only algorithm an open
/// BSS needs.
pub const AUTH_ALG_OPEN: u16 = 0;
/// Authentication transaction sequence 1: the request.
pub const AUTH_SEQ_REQUEST: u16 = 1;
/// Authentication transaction sequence 2: the response.
pub const AUTH_SEQ_RESPONSE: u16 = 2;

// -- Status codes (802.11 Table 9-92) -----------------------------------------

/// Success.
pub const STATUS_SUCCESS: u16 = 0;
/// Unspecified failure.
pub const STATUS_UNSPECIFIED_FAILURE: u16 = 1;
/// The responder does not support the requested authentication algorithm.
pub const STATUS_AUTH_ALG_UNSUPPORTED: u16 = 13;
/// Invalid information element. An AP that requires RSN answers an
/// association request carrying no RSN element with this code.
pub const STATUS_INVALID_IE: u16 = 40;

// -- Reason codes (802.11 Table 9-93) -----------------------------------------

/// Deauthenticated because the sending station is leaving the BSS.
pub const REASON_DEAUTH_LEAVING: u16 = 3;
/// Disassociated because the sending station is leaving the BSS.
#[allow(dead_code)] // built by the codec tests; disconnect sends deauthentication
pub const REASON_DISASSOC_LEAVING: u16 = 8;

/// Extract the frame-control type (`fc & 0xc` >> 2).
pub const fn frame_type(fc: u16) -> u8 {
    ((fc >> 2) & 0x3) as u8
}

/// Extract the frame-control subtype (`fc >> 4`).
pub const fn frame_subtype(fc: u16) -> u8 {
    ((fc >> 4) & 0xf) as u8
}

/// Why a frame was rejected. Each variant is a distinct caller decision:
/// [`FrameError::NotBss`] and [`FrameError::NotManagement`] are "ignore",
/// the rest are "malformed".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameError {
    /// Shorter than the header or fixed fields it must contain.
    TooShort,
    /// Not a management frame (or not protocol version 0).
    NotManagement,
    /// A management frame that is not a beacon/probe response.
    NotBss,
    /// Not a data frame (or not protocol version 0), handed to the data
    /// parser.
    NotData,
    /// A management frame of a different subtype than the parser expects
    /// (e.g. a probe response handed to [`parse_auth`]).
    NotSubtype,
    /// A frame the codec understands but this driver cannot process
    /// (e.g. an encrypted data frame: no key management or cipher exists).
    Unsupported,
    /// An information element overruns the frame or is truncated.
    BadElement,
    /// An SSID is longer than [`SSID_MAX_LEN`].
    SsidTooLong,
    /// The caller's output buffer cannot hold the frame.
    BufferTooSmall,
}

/// Parsed 24-byte management header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MgmtHeader {
    pub fc: u16,
    /// Destination (receiver) address.
    pub addr1: [u8; 6],
    /// Source (transmitter) address.
    pub addr2: [u8; 6],
    /// BSSID field.
    pub addr3: [u8; 6],
    pub seq: u16,
}

fn addr_at(frame: &[u8], offset: usize) -> [u8; 6] {
    let mut addr = [0u8; 6];
    addr.copy_from_slice(&frame[offset..offset + 6]);
    addr
}

/// Parse the common management header. Rejects non-management frames and
/// any protocol version other than 0; does not look at the body.
pub fn parse_mgmt_header(frame: &[u8]) -> Result<MgmtHeader, FrameError> {
    if frame.len() < MGMT_HEADER_LEN {
        return Err(FrameError::TooShort);
    }
    let fc = u16::from_le_bytes([frame[0], frame[1]]);
    if fc & 0x3 != u16::from(PROTOCOL_VERSION) || frame_type(fc) != TYPE_MANAGEMENT {
        return Err(FrameError::NotManagement);
    }
    Ok(MgmtHeader {
        fc,
        addr1: addr_at(frame, 4),
        addr2: addr_at(frame, 10),
        addr3: addr_at(frame, 16),
        seq: u16::from_le_bytes([frame[22], frame[23]]),
    })
}

/// One information element: an id and its body (the length byte is
/// consumed by [`IeIter`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ie<'a> {
    pub id: u8,
    pub body: &'a [u8],
}

/// Bounds-checked iterator over a raw IE sequence.
///
/// Yields `Ok(Ie)` per well-formed element. A truncated element yields one
/// `Err(FrameError::BadElement)` and ends the iteration: the remaining
/// bytes cannot be resynchronised (an element's length is the only thing
/// that says where the next one starts).
pub struct IeIter<'a> {
    rest: &'a [u8],
}

impl<'a> IeIter<'a> {
    pub const fn new(rest: &'a [u8]) -> Self {
        Self { rest }
    }
}

impl<'a> Iterator for IeIter<'a> {
    type Item = Result<Ie<'a>, FrameError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.rest.is_empty() {
            return None;
        }
        if self.rest.len() < 2 {
            self.rest = &[];
            return Some(Err(FrameError::BadElement));
        }
        let id = self.rest[0];
        let len = self.rest[1] as usize;
        let end = 2 + len;
        if end > self.rest.len() {
            self.rest = &[];
            return Some(Err(FrameError::BadElement));
        }
        let body = &self.rest[2..end];
        self.rest = &self.rest[end..];
        Some(Ok(Ie { id, body }))
    }
}

/// An SSID: at most 32 opaque bytes (802.11 does not require UTF-8).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Ssid {
    bytes: [u8; SSID_MAX_LEN],
    len: u8,
}

impl Ssid {
    /// The empty (hidden/wildcard) SSID.
    pub const EMPTY: Self = Self {
        bytes: [0; SSID_MAX_LEN],
        len: 0,
    };

    /// Copy `bytes` into an SSID, rejecting anything over 32 bytes.
    pub fn new(bytes: &[u8]) -> Result<Self, FrameError> {
        if bytes.len() > SSID_MAX_LEN {
            return Err(FrameError::SsidTooLong);
        }
        let mut ssid = Self::EMPTY;
        ssid.bytes[..bytes.len()].copy_from_slice(bytes);
        ssid.len = bytes.len() as u8;
        Ok(ssid)
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len as usize]
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Write the SSID with non-printable bytes escaped as `\xNN` (it is
    /// arbitrary bytes on the wire, not necessarily text).
    pub fn write_escaped<W: fmt::Write>(&self, out: &mut W) -> fmt::Result {
        for &b in self.as_bytes() {
            match b {
                b' '..=b'~' => out.write_char(b as char)?,
                _ => write!(out, "\\x{b:02x}")?,
            }
        }
        Ok(())
    }
}

impl fmt::Debug for Ssid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Ssid").field(&self.as_bytes()).finish()
    }
}

/// Maximum number of rates kept from the supported + extended rate IEs.
pub const MAX_RATES: usize = 16;

/// The advertised rate set, in 500 kbit/s units (the high bit marks a
/// basic rate). Kept in advertisement order.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Rates {
    rates: [u8; MAX_RATES],
    len: u8,
}

impl Rates {
    pub const EMPTY: Self = Self {
        rates: [0; MAX_RATES],
        len: 0,
    };

    pub fn as_slice(&self) -> &[u8] {
        &self.rates[..self.len as usize]
    }

    fn push(&mut self, rate: u8) {
        if (self.len as usize) < MAX_RATES {
            self.rates[self.len as usize] = rate;
            self.len += 1;
        }
    }
}

impl fmt::Debug for Rates {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Rates").field(&self.as_slice()).finish()
    }
}

/// A BSS description decoded from a beacon or probe response.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BssInfo {
    /// The BSSID (address 3 of the frame).
    pub bssid: [u8; 6],
    /// SSID; empty for a hidden network answering a wildcard probe.
    pub ssid: Ssid,
    /// Channel from the DS parameter set, when advertised.
    pub channel: Option<u8>,
    pub beacon_interval: u16,
    /// Capability information word.
    pub capability: u16,
    /// Confidentiality is required: the capability privacy bit, or an
    /// RSN/WPA element (either implies it, per 802.11 §11.1.3).
    pub privacy: bool,
    /// An RSN (WPA2) element was present.
    pub rsn: bool,
    /// A WPA vendor element was present.
    pub wpa: bool,
    /// Advertised rates, in advertisement order.
    pub rates: Rates,
    /// DTIM period from the TIM element, when advertised.
    pub dtim_period: Option<u8>,
}

impl BssInfo {
    /// True when the BSS advertises no confidentiality (open network).
    pub fn is_open(&self) -> bool {
        !self.privacy
    }
}

/// Parse a beacon or probe response into a [`BssInfo`].
///
/// Returns [`FrameError::NotBss`] for any other management subtype (the
/// caller decides whether that is "ignore" or "malformed"), and
/// [`FrameError::BadElement`] when an IE overruns the frame - a partially
/// decoded BSS is never returned, because a truncated IE means the rest of
/// the frame cannot be trusted.
pub fn parse_bss_frame(frame: &[u8]) -> Result<BssInfo, FrameError> {
    let header = parse_mgmt_header(frame)?;
    let subtype = frame_subtype(header.fc);
    if subtype != SUBTYPE_BEACON && subtype != SUBTYPE_PROBE_RESP {
        return Err(FrameError::NotBss);
    }
    let body = &frame[MGMT_HEADER_LEN..];
    if body.len() < BSS_FIXED_LEN {
        return Err(FrameError::TooShort);
    }
    let beacon_interval = u16::from_le_bytes([body[8], body[9]]);
    let capability = u16::from_le_bytes([body[10], body[11]]);
    let mut info = BssInfo {
        bssid: header.addr3,
        ssid: Ssid::EMPTY,
        channel: None,
        beacon_interval,
        capability,
        privacy: capability & CAPABILITY_PRIVACY != 0,
        rsn: false,
        wpa: false,
        rates: Rates::EMPTY,
        dtim_period: None,
    };
    for element in IeIter::new(&body[BSS_FIXED_LEN..]) {
        let ie = element?;
        match ie.id {
            IE_SSID => info.ssid = Ssid::new(ie.body)?,
            IE_DS_PARAMETER => {
                if let Some(&channel) = ie.body.first() {
                    info.channel = Some(channel);
                }
            }
            IE_SUPPORTED_RATES | IE_EXTENDED_RATES => {
                for &rate in ie.body {
                    info.rates.push(rate);
                }
            }
            IE_TIM => {
                // TIM: DTIM count, DTIM period, bitmap control, virtual bitmap.
                if ie.body.len() >= 2 {
                    info.dtim_period = Some(ie.body[1]);
                }
            }
            IE_RSN => {
                info.rsn = true;
                info.privacy = true;
            }
            IE_VENDOR => {
                if ie.body.starts_with(&WPA_IE_PREFIX) {
                    info.wpa = true;
                    info.privacy = true;
                }
            }
            _ => {}
        }
    }
    Ok(info)
}

/// Authentication frame body (802.11 §9.4.1.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuthBody {
    /// Authentication algorithm number ([`AUTH_ALG_OPEN`] here).
    pub algorithm: u16,
    /// Authentication transaction sequence number ([`AUTH_SEQ_REQUEST`]
    /// in a request, [`AUTH_SEQ_RESPONSE`] in the answer).
    pub sequence: u16,
    /// Status code: 0 in a request, the outcome in a response.
    pub status: u16,
}

/// Parse an authentication frame.
pub fn parse_auth(frame: &[u8]) -> Result<AuthBody, FrameError> {
    let header = parse_mgmt_header(frame)?;
    if frame_subtype(header.fc) != SUBTYPE_AUTH {
        return Err(FrameError::NotSubtype);
    }
    let body = &frame[MGMT_HEADER_LEN..];
    if body.len() < AUTH_FIXED_LEN {
        return Err(FrameError::TooShort);
    }
    Ok(AuthBody {
        algorithm: u16::from_le_bytes([body[0], body[1]]),
        sequence: u16::from_le_bytes([body[2], body[3]]),
        status: u16::from_le_bytes([body[4], body[5]]),
    })
}

/// Association request body: fixed fields plus the SSID/rates elements.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AssocRequest {
    pub capability: u16,
    /// Listen interval in beacon periods (0: no power save).
    pub listen_interval: u16,
    /// SSID element (empty is legal on the wire).
    pub ssid: Ssid,
    /// Supported + extended rates, in advertisement order.
    pub rates: Rates,
}

/// Parse an association request.
pub fn parse_assoc_request(frame: &[u8]) -> Result<AssocRequest, FrameError> {
    let header = parse_mgmt_header(frame)?;
    if frame_subtype(header.fc) != SUBTYPE_ASSOC_REQ {
        return Err(FrameError::NotSubtype);
    }
    let body = &frame[MGMT_HEADER_LEN..];
    if body.len() < ASSOC_REQ_FIXED_LEN {
        return Err(FrameError::TooShort);
    }
    let mut request = AssocRequest {
        capability: u16::from_le_bytes([body[0], body[1]]),
        listen_interval: u16::from_le_bytes([body[2], body[3]]),
        ssid: Ssid::EMPTY,
        rates: Rates::EMPTY,
    };
    for element in IeIter::new(&body[ASSOC_REQ_FIXED_LEN..]) {
        let ie = element?;
        match ie.id {
            IE_SSID => request.ssid = Ssid::new(ie.body)?,
            IE_SUPPORTED_RATES | IE_EXTENDED_RATES => {
                for &rate in ie.body {
                    request.rates.push(rate);
                }
            }
            _ => {}
        }
    }
    Ok(request)
}

/// Association response body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AssocResponse {
    pub capability: u16,
    /// 0 on success, otherwise why the association was refused
    /// (802.11 Table 9-92).
    pub status: u16,
    /// Association id; the two high bits are set on success.
    pub aid: u16,
}

/// Parse an association response.
pub fn parse_assoc_response(frame: &[u8]) -> Result<AssocResponse, FrameError> {
    let header = parse_mgmt_header(frame)?;
    if frame_subtype(header.fc) != SUBTYPE_ASSOC_RESP {
        return Err(FrameError::NotSubtype);
    }
    let body = &frame[MGMT_HEADER_LEN..];
    if body.len() < ASSOC_RESP_FIXED_LEN {
        return Err(FrameError::TooShort);
    }
    Ok(AssocResponse {
        capability: u16::from_le_bytes([body[0], body[1]]),
        status: u16::from_le_bytes([body[2], body[3]]),
        aid: u16::from_le_bytes([body[4], body[5]]),
    })
}

/// Deauthentication/disassociation body: only the reason code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReasonBody {
    /// Reason code (802.11 Table 9-93).
    pub reason: u16,
}

/// Parse a deauthentication or disassociation frame.
pub fn parse_reason_frame(frame: &[u8]) -> Result<ReasonBody, FrameError> {
    let header = parse_mgmt_header(frame)?;
    let subtype = frame_subtype(header.fc);
    if subtype != SUBTYPE_DEAUTH && subtype != SUBTYPE_DISASSOC {
        return Err(FrameError::NotSubtype);
    }
    let body = &frame[MGMT_HEADER_LEN..];
    if body.len() < REASON_FIXED_LEN {
        return Err(FrameError::TooShort);
    }
    Ok(ReasonBody {
        reason: u16::from_le_bytes([body[0], body[1]]),
    })
}

/// Bounds-checked frame builder. Every write either fits and advances
/// `len`, or returns [`FrameError::BufferTooSmall`] leaving the buffer
/// unchanged for that call.
pub struct FrameWriter<'a> {
    buf: &'a mut [u8],
    len: usize,
}

impl<'a> FrameWriter<'a> {
    pub fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, len: 0 }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), FrameError> {
        let end = self
            .len
            .checked_add(bytes.len())
            .ok_or(FrameError::BufferTooSmall)?;
        if end > self.buf.len() {
            return Err(FrameError::BufferTooSmall);
        }
        self.buf[self.len..end].copy_from_slice(bytes);
        self.len = end;
        Ok(())
    }

    pub fn write_u8(&mut self, value: u8) -> Result<(), FrameError> {
        self.write_bytes(&[value])
    }

    pub fn write_u16(&mut self, value: u16) -> Result<(), FrameError> {
        self.write_bytes(&value.to_le_bytes())
    }

    pub fn write_u64(&mut self, value: u64) -> Result<(), FrameError> {
        self.write_bytes(&value.to_le_bytes())
    }

    /// Write the 24-byte management header with a zero duration and
    /// sequence control (a single-frame exchange).
    pub fn write_mgmt_header(
        &mut self,
        subtype: u8,
        addr1: [u8; 6],
        addr2: [u8; 6],
        addr3: [u8; 6],
    ) -> Result<(), FrameError> {
        let fc = (u16::from(subtype) << 4) | (u16::from(TYPE_MANAGEMENT) << 2);
        self.write_u16(fc)?;
        self.write_u16(0)?;
        self.write_bytes(&addr1)?;
        self.write_bytes(&addr2)?;
        self.write_bytes(&addr3)?;
        self.write_u16(0)
    }

    /// Write one information element (`id`, `len`, body).
    pub fn write_ie(&mut self, id: u8, body: &[u8]) -> Result<(), FrameError> {
        if body.len() > u8::MAX as usize {
            return Err(FrameError::BadElement);
        }
        self.write_u8(id)?;
        self.write_u8(body.len() as u8)?;
        self.write_bytes(body)
    }
}

/// Build a probe request (wildcard when `ssid` is `None` or empty, directed
/// otherwise). Returns the frame length written into `buf`.
///
/// Layout: management header (DA/SA/BSSID, wildcard BSSID), SSID element,
/// supported-rates element - the minimal probe request a station sends.
pub fn build_probe_request(
    buf: &mut [u8],
    source: [u8; 6],
    ssid: Option<&[u8]>,
) -> Result<usize, FrameError> {
    let ssid = ssid.unwrap_or(&[]);
    if ssid.len() > SSID_MAX_LEN {
        return Err(FrameError::SsidTooLong);
    }
    let mut writer = FrameWriter::new(buf);
    writer.write_mgmt_header(SUBTYPE_PROBE_REQ, BROADCAST, source, BROADCAST)?;
    writer.write_ie(IE_SSID, ssid)?;
    writer.write_ie(IE_SUPPORTED_RATES, &PROBE_RATES)?;
    Ok(writer.len())
}

/// Find the first IE with `id` in a management frame, skipping the
/// subtype's fixed fields when it has any. `None` when the header is
/// unparsable, the frame is truncated, or no element matches.
pub fn find_ie(frame: &[u8], id: u8) -> Option<&[u8]> {
    let header = parse_mgmt_header(frame).ok()?;
    let body = &frame[MGMT_HEADER_LEN..];
    let fixed = match frame_subtype(header.fc) {
        SUBTYPE_BEACON | SUBTYPE_PROBE_RESP => BSS_FIXED_LEN,
        SUBTYPE_ASSOC_REQ => ASSOC_REQ_FIXED_LEN,
        SUBTYPE_ASSOC_RESP => ASSOC_RESP_FIXED_LEN,
        _ => 0,
    };
    if body.len() < fixed {
        return None;
    }
    IeIter::new(&body[fixed..])
        .flatten()
        .find(|ie| ie.id == id)
        .map(|ie| ie.body)
}

/// Build an open-system authentication request (transaction sequence 1).
pub fn build_auth_request(
    buf: &mut [u8],
    source: [u8; 6],
    bssid: [u8; 6],
) -> Result<usize, FrameError> {
    let mut writer = FrameWriter::new(buf);
    writer.write_mgmt_header(SUBTYPE_AUTH, bssid, source, bssid)?;
    writer.write_u16(AUTH_ALG_OPEN)?;
    writer.write_u16(AUTH_SEQ_REQUEST)?;
    writer.write_u16(STATUS_SUCCESS)?;
    Ok(writer.len())
}

/// Build an open-system authentication response (transaction sequence 2)
/// with `status` as the outcome.
pub fn build_auth_response(
    buf: &mut [u8],
    destination: [u8; 6],
    bssid: [u8; 6],
    status: u16,
) -> Result<usize, FrameError> {
    let mut writer = FrameWriter::new(buf);
    writer.write_mgmt_header(SUBTYPE_AUTH, destination, bssid, bssid)?;
    writer.write_u16(AUTH_ALG_OPEN)?;
    writer.write_u16(AUTH_SEQ_RESPONSE)?;
    writer.write_u16(status)?;
    Ok(writer.len())
}

/// Build an association request carrying the SSID and supported-rates
/// elements.
pub fn build_assoc_request(
    buf: &mut [u8],
    source: [u8; 6],
    bssid: [u8; 6],
    ssid: &[u8],
    capability: u16,
) -> Result<usize, FrameError> {
    if ssid.len() > SSID_MAX_LEN {
        return Err(FrameError::SsidTooLong);
    }
    let mut writer = FrameWriter::new(buf);
    writer.write_mgmt_header(SUBTYPE_ASSOC_REQ, bssid, source, bssid)?;
    writer.write_u16(capability)?;
    // Listen interval 0: this station has no power-save dormancy.
    writer.write_u16(0)?;
    writer.write_ie(IE_SSID, ssid)?;
    writer.write_ie(IE_SUPPORTED_RATES, &PROBE_RATES)?;
    Ok(writer.len())
}

/// Build an association response. The rates element is only included on
/// success; a refusal carries the status code and no association id.
pub fn build_assoc_response(
    buf: &mut [u8],
    destination: [u8; 6],
    bssid: [u8; 6],
    capability: u16,
    status: u16,
    aid: u16,
) -> Result<usize, FrameError> {
    let mut writer = FrameWriter::new(buf);
    writer.write_mgmt_header(SUBTYPE_ASSOC_RESP, destination, bssid, bssid)?;
    writer.write_u16(capability)?;
    writer.write_u16(status)?;
    writer.write_u16(aid)?;
    if status == STATUS_SUCCESS {
        writer.write_ie(IE_SUPPORTED_RATES, &PROBE_RATES)?;
    }
    Ok(writer.len())
}

/// Build a deauthentication frame.
pub fn build_deauth(
    buf: &mut [u8],
    destination: [u8; 6],
    source: [u8; 6],
    bssid: [u8; 6],
    reason: u16,
) -> Result<usize, FrameError> {
    build_reason_frame(buf, SUBTYPE_DEAUTH, destination, source, bssid, reason)
}

/// Build a disassociation frame.
///
/// No production sender yet: [`super::disconnect`] sends deauthentication
/// (which tears down the authentication state as well); this is the codec's
/// other half, exercised by the unit tests.
#[allow(dead_code)]
pub fn build_disassoc(
    buf: &mut [u8],
    destination: [u8; 6],
    source: [u8; 6],
    bssid: [u8; 6],
    reason: u16,
) -> Result<usize, FrameError> {
    build_reason_frame(buf, SUBTYPE_DISASSOC, destination, source, bssid, reason)
}

fn build_reason_frame(
    buf: &mut [u8],
    subtype: u8,
    destination: [u8; 6],
    source: [u8; 6],
    bssid: [u8; 6],
    reason: u16,
) -> Result<usize, FrameError> {
    let mut writer = FrameWriter::new(buf);
    writer.write_mgmt_header(subtype, destination, source, bssid)?;
    writer.write_u16(reason)?;
    Ok(writer.len())
}

// -- Data frames (802.11 §9.3.2.1, Table 9-26) ------------------------------
//
// The data frame is the one that carries user traffic. On an infrastructure
// BSS the two directions are distinguished by the ToDS/FromDS bits:
//
//   station -> AP : ToDS=1, FromDS=0  addr1=BSSID addr2=SA addr3=DA
//   AP -> station : ToDS=0, FromDS=1  addr1=DA    addr2=BSSID addr3=SA
//
// The body of an unencrypted data frame is LLC/SNAP (RFC 1042): 0xAA 0xAA
// 0x03, the 3-byte OUI, the 2-byte ethertype (big-endian), then the payload -
// the same L3 payload an Ethernet frame carries after its 14-byte header.
// So an Ethernet frame converts to a data frame by dropping its header into
// the 802.11 address fields and moving the ethertype into LLC/SNAP.

/// LLC/SNAP header before a data frame's payload (RFC 1042): DSAP/SSAP
/// 0xAA, control 0x03, the 3-byte OUI and the 2-byte ethertype.
pub const LLC_SNAP_LEN: usize = 8;
/// The LLC/SNAP prefix up to the ethertype (Ethernet OUI).
pub const LLC_SNAP_OUI: [u8; 6] = [0xaa, 0xaa, 0x03, 0x00, 0x00, 0x00];
/// Ethertype of IPv4.
pub const ETHERTYPE_IPV4: u16 = 0x0800;
/// Ethertype of ARP.
pub const ETHERTYPE_ARP: u16 = 0x0806;

/// Parsed 802.11 data-frame header: the 24 fixed bytes plus the optional
/// address-4, QoS control and HT control fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DataHeader {
    pub fc: u16,
    /// Receiver address (addr1).
    pub addr1: [u8; 6],
    /// Transmitter address (addr2).
    pub addr2: [u8; 6],
    /// Address 3: BSSID/DA/SA depending on the DS bits.
    pub addr3: [u8; 6],
    /// Address 4: only in WDS frames (ToDS and FromDS both set).
    pub addr4: Option<[u8; 6]>,
    pub seq: u16,
    /// Bytes of header actually present (includes the QoS/HT fields): the
    /// offset of the frame body.
    pub len: usize,
}

impl DataHeader {
    pub fn to_ds(&self) -> bool {
        self.fc & FC_FLAG_TO_DS != 0
    }

    pub fn from_ds(&self) -> bool {
        self.fc & FC_FLAG_FROM_DS != 0
    }

    /// Protected frame bit: the body is ciphertext, not LLC/SNAP.
    pub fn protected(&self) -> bool {
        self.fc & FC_FLAG_PROTECTED != 0
    }

    /// Destination address (DA) from the DS bits (Table 9-26).
    pub fn destination(&self) -> [u8; 6] {
        match (self.to_ds(), self.from_ds()) {
            (false, false) | (false, true) => self.addr1,
            (true, false) | (true, true) => self.addr3,
        }
    }

    /// Source address (SA) from the DS bits (Table 9-26).
    pub fn source(&self) -> [u8; 6] {
        match (self.to_ds(), self.from_ds()) {
            (true, true) => self.addr4.unwrap_or([0u8; 6]),
            (false, true) => self.addr3,
            (false, false) | (true, false) => self.addr2,
        }
    }
}

/// Parse the common data header. Rejects non-data frames and protocol
/// versions other than 0; the body is left to the caller.
pub fn parse_data_header(frame: &[u8]) -> Result<DataHeader, FrameError> {
    if frame.len() < DATA_HEADER_LEN {
        return Err(FrameError::TooShort);
    }
    let fc = u16::from_le_bytes([frame[0], frame[1]]);
    if fc & 0x3 != u16::from(PROTOCOL_VERSION) || frame_type(fc) != TYPE_DATA {
        return Err(FrameError::NotData);
    }
    let to_ds = fc & FC_FLAG_TO_DS != 0;
    let from_ds = fc & FC_FLAG_FROM_DS != 0;
    let mut len = DATA_HEADER_LEN;
    if to_ds && from_ds {
        len += ADDR4_LEN;
    }
    // QoS data subtypes are 8..=15: bit 3 of the subtype selects them.
    if frame_subtype(fc) & 0x8 != 0 {
        len += QOS_CONTROL_LEN;
        if fc & FC_FLAG_ORDER != 0 {
            len += HT_CONTROL_LEN;
        }
    }
    if frame.len() < len {
        return Err(FrameError::TooShort);
    }
    Ok(DataHeader {
        fc,
        addr1: addr_at(frame, 4),
        addr2: addr_at(frame, 10),
        addr3: addr_at(frame, 16),
        addr4: if to_ds && from_ds {
            Some(addr_at(frame, 24))
        } else {
            None
        },
        seq: u16::from_le_bytes([frame[22], frame[23]]),
        len,
    })
}

/// A parsed data frame: its header and body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DataFrame<'a> {
    pub header: DataHeader,
    /// Frame body: LLC/SNAP followed by the payload (unencrypted frames).
    pub body: &'a [u8],
}

/// Parse a data frame into header plus body.
pub fn parse_data_frame(frame: &[u8]) -> Result<DataFrame<'_>, FrameError> {
    let header = parse_data_header(frame)?;
    Ok(DataFrame {
        header,
        body: &frame[header.len..],
    })
}

/// Split a data-frame body into `(ethertype, payload)`. `None` when the
/// body is not RFC 1042 LLC/SNAP (a protected frame's ciphertext, or a
/// non-SNAP protocol such as 802.11 management over LLC).
pub fn parse_llc_snap(body: &[u8]) -> Option<(u16, &[u8])> {
    if body.len() < LLC_SNAP_LEN || body[..6] != LLC_SNAP_OUI {
        return None;
    }
    Some((u16::from_be_bytes([body[6], body[7]]), &body[8..]))
}

/// The address fields of a data frame to build, tagged by their meaning.
/// The tag fixes the ToDS/FromDS bits (802.11 §9.3.2.1 Table 9-26).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DataAddressing {
    /// ToDS=1, FromDS=0: a station sending to its AP. addr1=BSSID,
    /// addr2=source station, addr3=destination.
    ToAp {
        bssid: [u8; 6],
        source: [u8; 6],
        destination: [u8; 6],
    },
    /// ToDS=0, FromDS=1: the AP sending to a station. addr1=destination,
    /// addr2=BSSID, addr3=source.
    FromAp {
        bssid: [u8; 6],
        source: [u8; 6],
        destination: [u8; 6],
    },
}

impl DataAddressing {
    /// The DS flag bits this addressing writes into frame control.
    pub fn fc_flags(self) -> u16 {
        match self {
            DataAddressing::ToAp { .. } => FC_FLAG_TO_DS,
            DataAddressing::FromAp { .. } => FC_FLAG_FROM_DS,
        }
    }

    /// The header addresses in wire order: (addr1, addr2, addr3).
    pub fn addresses(self) -> ([u8; 6], [u8; 6], [u8; 6]) {
        match self {
            DataAddressing::ToAp {
                bssid,
                source,
                destination,
            } => (bssid, source, destination),
            DataAddressing::FromAp {
                bssid,
                source,
                destination,
            } => (destination, bssid, source),
        }
    }
}

/// Build one unencrypted data frame: header, LLC/SNAP carrying
/// `ethertype`, then `payload`. Returns the frame length.
pub fn build_data_frame(
    buf: &mut [u8],
    addressing: DataAddressing,
    ethertype: u16,
    payload: &[u8],
) -> Result<usize, FrameError> {
    let (addr1, addr2, addr3) = addressing.addresses();
    let fc = (u16::from(SUBTYPE_DATA) << 4) | (u16::from(TYPE_DATA) << 2) | addressing.fc_flags();
    let mut writer = FrameWriter::new(buf);
    writer.write_u16(fc)?;
    writer.write_u16(0)?; // duration
    writer.write_bytes(&addr1)?;
    writer.write_bytes(&addr2)?;
    writer.write_bytes(&addr3)?;
    writer.write_u16(0)?; // sequence control
    writer.write_bytes(&LLC_SNAP_OUI)?;
    writer.write_bytes(&ethertype.to_be_bytes())?;
    writer.write_bytes(payload)?;
    Ok(writer.len())
}

/// An Ethernet frame's fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EthernetFrame<'a> {
    pub destination: [u8; 6],
    pub source: [u8; 6],
    pub ethertype: u16,
    pub payload: &'a [u8],
}

/// Parse an Ethernet II frame (no FCS).
pub fn parse_ethernet(frame: &[u8]) -> Result<EthernetFrame<'_>, FrameError> {
    if frame.len() < ETHERNET_HEADER_LEN {
        return Err(FrameError::TooShort);
    }
    Ok(EthernetFrame {
        destination: addr_at(frame, 0),
        source: addr_at(frame, 6),
        ethertype: u16::from_be_bytes([frame[12], frame[13]]),
        payload: &frame[ETHERNET_HEADER_LEN..],
    })
}

/// Write an Ethernet II frame. Returns the frame length.
pub fn write_ethernet(
    buf: &mut [u8],
    destination: [u8; 6],
    source: [u8; 6],
    ethertype: u16,
    payload: &[u8],
) -> Result<usize, FrameError> {
    let mut writer = FrameWriter::new(buf);
    writer.write_bytes(&destination)?;
    writer.write_bytes(&source)?;
    writer.write_bytes(&ethertype.to_be_bytes())?;
    writer.write_bytes(payload)?;
    Ok(writer.len())
}

/// Encapsulate one Ethernet frame for transmission to the AP: ToDS=1,
/// addr1=BSSID, addr2=station, addr3=the Ethernet destination.
pub fn ethernet_to_data(
    buf: &mut [u8],
    station: [u8; 6],
    bssid: [u8; 6],
    ethernet: &[u8],
) -> Result<usize, FrameError> {
    let eth = parse_ethernet(ethernet)?;
    build_data_frame(
        buf,
        DataAddressing::ToAp {
            bssid,
            source: station,
            destination: eth.destination,
        },
        eth.ethertype,
        eth.payload,
    )
}

/// The AP-side counterpart: encapsulate one Ethernet frame as a FromDS
/// frame, addr1=Ethernet destination, addr2=BSSID, addr3=Ethernet source.
pub fn ap_ethernet_to_data(
    buf: &mut [u8],
    bssid: [u8; 6],
    ethernet: &[u8],
) -> Result<usize, FrameError> {
    let eth = parse_ethernet(ethernet)?;
    build_data_frame(
        buf,
        DataAddressing::FromAp {
            bssid,
            source: eth.source,
            destination: eth.destination,
        },
        eth.ethertype,
        eth.payload,
    )
}

/// Convert one received data frame to an Ethernet frame: destination and
/// source from the DS-bit address table, ethertype from LLC/SNAP.
///
/// Protected frames are [`FrameError::Unsupported`]: this driver has no
/// key management or cipher, so it can never hand up a decrypted frame.
pub fn data_to_ethernet(frame: &[u8], out: &mut [u8]) -> Result<usize, FrameError> {
    let data = parse_data_frame(frame)?;
    if data.header.protected() {
        return Err(FrameError::Unsupported);
    }
    let (ethertype, payload) = parse_llc_snap(data.body).ok_or(FrameError::BadElement)?;
    write_ethernet(
        out,
        data.header.destination(),
        data.header.source(),
        ethertype,
        payload,
    )
}

/// Internet checksum (RFC 1071) as used by IPv4, ICMP, UDP and TCP: the
/// one's complement of the one's complement sum of the 16-bit big-endian
/// words, a trailing odd byte padded with zero.
pub fn internet_checksum(data: &[u8]) -> u16 {
    let mut sum = 0u32;
    let mut chunks = data.chunks_exact(2);
    for chunk in &mut chunks {
        sum += u32::from(u16::from_be_bytes([chunk[0], chunk[1]]));
    }
    if let [last] = chunks.remainder() {
        sum += u32::from(*last) << 8;
    }
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

#[cfg(test)]
mod tests {
    use super::*;

    const AP: [u8; 6] = [0x02, 0x11, 0x22, 0x33, 0x44, 0x55];
    const STA: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x01];

    /// Build a beacon with the fixed fields and the given IEs.
    fn beacon(extra: &[(u8, &[u8])]) -> ([u8; MAX_MGMT_FRAME], usize) {
        let mut buf = [0u8; MAX_MGMT_FRAME];
        let mut w = FrameWriter::new(&mut buf);
        w.write_mgmt_header(SUBTYPE_BEACON, BROADCAST, AP, AP)
            .unwrap();
        w.write_u64(0x1234).unwrap();
        w.write_u16(100).unwrap();
        w.write_u16(CAPABILITY_ESS).unwrap();
        for &(id, body) in extra {
            w.write_ie(id, body).unwrap();
        }
        let len = w.len();
        (buf, len)
    }

    #[test]
    fn probe_request_roundtrip() {
        let mut buf = [0u8; MAX_MGMT_FRAME];
        let len = build_probe_request(&mut buf, STA, None).unwrap();
        let hdr = parse_mgmt_header(&buf[..len]).unwrap();
        assert_eq!(frame_type(hdr.fc), TYPE_MANAGEMENT);
        assert_eq!(frame_subtype(hdr.fc), SUBTYPE_PROBE_REQ);
        assert_eq!(hdr.addr1, BROADCAST);
        assert_eq!(hdr.addr2, STA);
        assert_eq!(hdr.addr3, BROADCAST);
        assert_eq!(find_ie(&buf[..len], IE_SSID), Some(&b""[..]));
        assert_eq!(
            find_ie(&buf[..len], IE_SUPPORTED_RATES),
            Some(&PROBE_RATES[..])
        );
    }

    #[test]
    fn probe_request_directed_carries_ssid() {
        let mut buf = [0u8; MAX_MGMT_FRAME];
        let len = build_probe_request(&mut buf, STA, Some(b"DragOS")).unwrap();
        assert_eq!(find_ie(&buf[..len], IE_SSID), Some(&b"DragOS"[..]));
    }

    #[test]
    fn probe_request_rejects_long_ssid_and_short_buffer() {
        let mut buf = [0u8; MAX_MGMT_FRAME];
        assert_eq!(
            build_probe_request(&mut buf, STA, Some(&[0u8; SSID_MAX_LEN + 1])),
            Err(FrameError::SsidTooLong)
        );
        let mut tiny = [0u8; MGMT_HEADER_LEN + 4];
        assert_eq!(
            build_probe_request(&mut tiny, STA, None),
            Err(FrameError::BufferTooSmall)
        );
    }

    #[test]
    fn beacon_decodes_ies() {
        let rsn = [1u8, 0, 0, 0x0f, 0xac, 4];
        let (buf, len) = beacon(&[
            (IE_SSID, b"TestNet"),
            (IE_DS_PARAMETER, &[6]),
            (IE_SUPPORTED_RATES, &[0x82, 0x84]),
            (IE_TIM, &[1, 2, 0x04, 0x00]),
            (IE_RSN, &rsn),
        ]);
        let bss = parse_bss_frame(&buf[..len]).unwrap();
        assert_eq!(bss.bssid, AP);
        assert_eq!(bss.ssid.as_bytes(), b"TestNet");
        assert_eq!(bss.channel, Some(6));
        assert_eq!(bss.beacon_interval, 100);
        assert_eq!(bss.rates.as_slice(), &[0x82, 0x84]);
        assert_eq!(bss.dtim_period, Some(2));
        assert!(bss.rsn && bss.privacy && !bss.wpa);
        assert!(!bss.is_open());
    }

    #[test]
    fn beacon_open_and_wpa() {
        let (buf, len) = beacon(&[(IE_SSID, b"Open")]);
        let bss = parse_bss_frame(&buf[..len]).unwrap();
        assert!(bss.is_open());
        let wpa = [0x00u8, 0x50, 0xf2, 0x01, 0x01, 0x00];
        let (buf, len) = beacon(&[(IE_VENDOR, &wpa)]);
        let bss = parse_bss_frame(&buf[..len]).unwrap();
        assert!(bss.wpa && bss.privacy && !bss.rsn);
    }

    #[test]
    fn truncated_ie_is_bad_element() {
        let (buf, len) = beacon(&[(IE_SSID, b"X")]);
        // Chop the last byte: the SSID element now claims one body byte too many.
        let bss = parse_bss_frame(&buf[..len - 1]);
        assert_eq!(bss, Err(FrameError::BadElement));
    }

    #[test]
    fn rejects_short_non_mgmt_and_non_bss() {
        assert_eq!(parse_mgmt_header(&[0u8; 10]), Err(FrameError::TooShort));
        let mut data = [0u8; MGMT_HEADER_LEN];
        data[0] = 0x08; // type data
        assert_eq!(parse_mgmt_header(&data), Err(FrameError::NotManagement));
        let mut probe = [0u8; MGMT_HEADER_LEN];
        probe[0] = 0x40; // probe request
        assert_eq!(parse_bss_frame(&probe), Err(FrameError::NotBss));
    }

    #[test]
    fn ssid_too_long_in_frame() {
        let mut buf = [0u8; MAX_MGMT_FRAME];
        let mut w = FrameWriter::new(&mut buf);
        w.write_mgmt_header(SUBTYPE_PROBE_RESP, STA, AP, AP)
            .unwrap();
        w.write_u64(0).unwrap();
        w.write_u16(100).unwrap();
        w.write_u16(CAPABILITY_ESS).unwrap();
        // Hand-write an over-long SSID element (33 bytes) since write_ie
        // accepts any u8 length and Ssid::new is what rejects it.
        w.write_ie(IE_SSID, &[b'a'; SSID_MAX_LEN + 1]).unwrap();
        let len = w.len();
        assert_eq!(parse_bss_frame(&buf[..len]), Err(FrameError::SsidTooLong));
    }

    #[test]
    fn ie_iter_stops_on_truncation() {
        let raw = [IE_SSID, 2, b'a', b'b', IE_RSN, 5, 0];
        let mut it = IeIter::new(&raw);
        assert_eq!(
            it.next(),
            Some(Ok(Ie {
                id: IE_SSID,
                body: b"ab"
            }))
        );
        assert_eq!(it.next(), Some(Err(FrameError::BadElement)));
        assert_eq!(it.next(), None);
    }

    #[test]
    fn ssid_escaping() {
        let ssid = Ssid::new(b"a\x00b").unwrap();
        let mut out = alloc::string::String::new();
        ssid.write_escaped(&mut out).unwrap();
        assert_eq!(out, "a\\x00b");
    }

    #[test]
    fn auth_request_roundtrip() {
        let mut buf = [0u8; MAX_MGMT_FRAME];
        let len = build_auth_request(&mut buf, STA, AP).unwrap();
        let hdr = parse_mgmt_header(&buf[..len]).unwrap();
        assert_eq!(frame_subtype(hdr.fc), SUBTYPE_AUTH);
        assert_eq!(hdr.addr1, AP);
        assert_eq!(hdr.addr2, STA);
        assert_eq!(hdr.addr3, AP);
        let auth = parse_auth(&buf[..len]).unwrap();
        assert_eq!(
            auth,
            AuthBody {
                algorithm: AUTH_ALG_OPEN,
                sequence: AUTH_SEQ_REQUEST,
                status: STATUS_SUCCESS,
            }
        );
    }

    #[test]
    fn auth_response_roundtrip() {
        let mut buf = [0u8; MAX_MGMT_FRAME];
        let len = build_auth_response(&mut buf, STA, AP, STATUS_AUTH_ALG_UNSUPPORTED).unwrap();
        let auth = parse_auth(&buf[..len]).unwrap();
        assert_eq!(auth.algorithm, AUTH_ALG_OPEN);
        assert_eq!(auth.sequence, AUTH_SEQ_RESPONSE);
        assert_eq!(auth.status, STATUS_AUTH_ALG_UNSUPPORTED);
    }

    #[test]
    fn assoc_request_roundtrip() {
        let mut buf = [0u8; MAX_MGMT_FRAME];
        let len = build_assoc_request(&mut buf, STA, AP, b"DragOS-Open", CAPABILITY_ESS).unwrap();
        let hdr = parse_mgmt_header(&buf[..len]).unwrap();
        assert_eq!(frame_subtype(hdr.fc), SUBTYPE_ASSOC_REQ);
        assert_eq!(hdr.addr1, AP);
        assert_eq!(hdr.addr2, STA);
        let req = parse_assoc_request(&buf[..len]).unwrap();
        assert_eq!(req.capability, CAPABILITY_ESS);
        assert_eq!(req.listen_interval, 0);
        assert_eq!(req.ssid.as_bytes(), b"DragOS-Open");
        assert_eq!(req.rates.as_slice(), &PROBE_RATES);
        // The SSID element follows the 4 fixed bytes, not the BSS fields.
        assert_eq!(find_ie(&buf[..len], IE_SSID), Some(&b"DragOS-Open"[..]));
    }

    #[test]
    fn assoc_response_roundtrip() {
        let mut buf = [0u8; MAX_MGMT_FRAME];
        let len = build_assoc_response(&mut buf, STA, AP, CAPABILITY_ESS, 0, 0xc001).unwrap();
        let resp = parse_assoc_response(&buf[..len]).unwrap();
        assert_eq!(resp.capability, CAPABILITY_ESS);
        assert_eq!(resp.status, STATUS_SUCCESS);
        assert_eq!(resp.aid, 0xc001);
        assert!(find_ie(&buf[..len], IE_SUPPORTED_RATES).is_some());

        let len =
            build_assoc_response(&mut buf, STA, AP, CAPABILITY_ESS, STATUS_INVALID_IE, 0).unwrap();
        let resp = parse_assoc_response(&buf[..len]).unwrap();
        assert_eq!(resp.status, STATUS_INVALID_IE);
        assert_eq!(resp.aid, 0);
        assert_eq!(find_ie(&buf[..len], IE_SUPPORTED_RATES), None);
    }

    #[test]
    fn deauth_and_disassoc_roundtrip() {
        let mut buf = [0u8; MAX_MGMT_FRAME];
        let len = build_deauth(&mut buf, AP, STA, AP, REASON_DEAUTH_LEAVING).unwrap();
        let hdr = parse_mgmt_header(&buf[..len]).unwrap();
        assert_eq!(frame_subtype(hdr.fc), SUBTYPE_DEAUTH);
        assert_eq!(
            parse_reason_frame(&buf[..len]).unwrap(),
            ReasonBody {
                reason: REASON_DEAUTH_LEAVING
            }
        );
        let len = build_disassoc(&mut buf, AP, STA, AP, REASON_DISASSOC_LEAVING).unwrap();
        let hdr = parse_mgmt_header(&buf[..len]).unwrap();
        assert_eq!(frame_subtype(hdr.fc), SUBTYPE_DISASSOC);
        assert_eq!(
            parse_reason_frame(&buf[..len]).unwrap().reason,
            REASON_DISASSOC_LEAVING
        );
    }

    #[test]
    fn assoc_frame_parsers_reject_wrong_subtype_and_truncation() {
        let mut buf = [0u8; MAX_MGMT_FRAME];
        let len = build_probe_request(&mut buf, STA, None).unwrap();
        assert_eq!(parse_auth(&buf[..len]), Err(FrameError::NotSubtype));
        assert_eq!(
            parse_assoc_request(&buf[..len]),
            Err(FrameError::NotSubtype)
        );
        assert_eq!(
            parse_assoc_response(&buf[..len]),
            Err(FrameError::NotSubtype)
        );
        assert_eq!(parse_reason_frame(&buf[..len]), Err(FrameError::NotSubtype));
        // A correctly-typed but body-less authentication frame is TooShort.
        let mut short = [0u8; MGMT_HEADER_LEN];
        FrameWriter::new(&mut short)
            .write_mgmt_header(SUBTYPE_AUTH, STA, AP, AP)
            .unwrap();
        assert_eq!(parse_auth(&short), Err(FrameError::TooShort));

        let len = build_assoc_request(&mut buf, STA, AP, b"X", CAPABILITY_ESS).unwrap();
        // Chop the last byte: the rates element now overruns the frame.
        assert_eq!(
            parse_assoc_request(&buf[..len - 1]),
            Err(FrameError::BadElement)
        );
        assert_eq!(
            build_assoc_request(&mut buf, STA, AP, &[0u8; SSID_MAX_LEN + 1], 0),
            Err(FrameError::SsidTooLong)
        );
    }

    const DEST: [u8; 6] = [0x02, 0xbb, 0x00, 0x00, 0x00, 0x07];
    const IP_PAYLOAD: [u8; 20] = [
        0x45, 0, 0, 20, 0, 0, 0, 0, 64, 1, 0, 0, 10, 0, 2, 15, 10, 0, 2, 2,
    ];

    #[test]
    fn data_frame_roundtrip_station_to_ap() {
        let mut eth = [0u8; 64];
        let eth_len =
            write_ethernet(&mut eth, DEST, STA, ETHERTYPE_IPV4, &IP_PAYLOAD).unwrap();

        let mut frame = [0u8; MAX_DATA_FRAME];
        let len = ethernet_to_data(&mut frame, STA, AP, &eth[..eth_len]).unwrap();
        let data = parse_data_frame(&frame[..len]).unwrap();
        assert_eq!(frame_type(data.header.fc), TYPE_DATA);
        assert_eq!(frame_subtype(data.header.fc), SUBTYPE_DATA);
        assert!(data.header.to_ds() && !data.header.from_ds());
        assert_eq!(data.header.addr1, AP, "addr1 is the BSSID for ToDS");
        assert_eq!(data.header.addr2, STA, "addr2 is the source");
        assert_eq!(data.header.addr3, DEST, "addr3 is the destination");
        assert_eq!(data.header.destination(), DEST);
        assert_eq!(data.header.source(), STA);
        assert_eq!(data.header.len, DATA_HEADER_LEN);
        let (ethertype, payload) = parse_llc_snap(data.body).unwrap();
        assert_eq!(ethertype, ETHERTYPE_IPV4);
        assert_eq!(payload, &IP_PAYLOAD);

        let mut out = [0u8; MAX_ETHERNET_FRAME];
        let out_len = data_to_ethernet(&frame[..len], &mut out).unwrap();
        assert_eq!(&out[..out_len], &eth[..eth_len]);
    }

    #[test]
    fn data_frame_from_ap_maps_addresses() {
        let station = [0x02, 0x00, 0x00, 0x00, 0x00, 0x09];
        let peer = [0x02, 0xcc, 0x00, 0x00, 0x00, 0x08];
        let mut eth = [0u8; 64];
        let eth_len = write_ethernet(&mut eth, station, peer, ETHERTYPE_ARP, &[0u8; 28]).unwrap();
        let mut frame = [0u8; MAX_DATA_FRAME];
        let len = ap_ethernet_to_data(&mut frame, AP, &eth[..eth_len]).unwrap();
        let data = parse_data_frame(&frame[..len]).unwrap();
        assert!(!data.header.to_ds() && data.header.from_ds());
        assert_eq!(data.header.addr1, station, "addr1 is the destination");
        assert_eq!(data.header.addr2, AP, "addr2 is the BSSID");
        assert_eq!(data.header.addr3, peer, "addr3 is the source");
        assert_eq!(data.header.destination(), station);
        assert_eq!(data.header.source(), peer);
    }

    #[test]
    fn wds_frame_parses_address4() {
        let mut buf = [0u8; MAX_DATA_FRAME];
        let mut w = FrameWriter::new(&mut buf);
        let fc = (u16::from(SUBTYPE_DATA) << 4)
            | (u16::from(TYPE_DATA) << 2)
            | FC_FLAG_TO_DS
            | FC_FLAG_FROM_DS;
        w.write_u16(fc).unwrap();
        w.write_u16(0).unwrap();
        w.write_bytes(&[0x11; 6]).unwrap(); // addr1
        w.write_bytes(&[0x22; 6]).unwrap(); // addr2
        w.write_bytes(&[0x33; 6]).unwrap(); // addr3
        w.write_u16(0).unwrap(); // sequence control
        w.write_bytes(&[0x44; 6]).unwrap(); // addr4
        w.write_bytes(&LLC_SNAP_OUI).unwrap();
        w.write_bytes(&ETHERTYPE_IPV4.to_be_bytes()).unwrap();
        w.write_bytes(&[0xaa; 8]).unwrap();
        let len = w.len();
        let data = parse_data_frame(&buf[..len]).unwrap();
        assert_eq!(data.header.addr4, Some([0x44; 6]));
        assert_eq!(data.header.destination(), [0x33; 6]);
        assert_eq!(data.header.source(), [0x44; 6]);
        assert_eq!(data.header.len, DATA_HEADER_LEN + ADDR4_LEN);
        let mut out = [0u8; MAX_ETHERNET_FRAME];
        let out_len = data_to_ethernet(&buf[..len], &mut out).unwrap();
        assert_eq!(&out[..6], &[0x33; 6]);
        assert_eq!(&out[6..12], &[0x44; 6]);
        assert_eq!(out_len, ETHERNET_HEADER_LEN + 8);
    }

    #[test]
    fn qos_data_header_skips_qos_control() {
        let mut buf = [0u8; MAX_DATA_FRAME];
        let mut w = FrameWriter::new(&mut buf);
        let fc = (8u16 << 4) | (u16::from(TYPE_DATA) << 2) | FC_FLAG_TO_DS;
        w.write_u16(fc).unwrap();
        w.write_u16(0).unwrap();
        w.write_bytes(&AP).unwrap();
        w.write_bytes(&STA).unwrap();
        w.write_bytes(&[0x02; 6]).unwrap();
        w.write_u16(0).unwrap();
        w.write_u16(0).unwrap(); // QoS control
        w.write_bytes(&LLC_SNAP_OUI).unwrap();
        w.write_bytes(&ETHERTYPE_IPV4.to_be_bytes()).unwrap();
        w.write_bytes(&[1, 2, 3]).unwrap();
        let len = w.len();
        let data = parse_data_frame(&buf[..len]).unwrap();
        assert_eq!(data.header.len, DATA_HEADER_LEN + QOS_CONTROL_LEN);
        assert_eq!(parse_llc_snap(data.body).unwrap(), (ETHERTYPE_IPV4, &[1u8, 2, 3][..]));
    }

    #[test]
    fn data_parser_rejects_wrong_type_truncation_and_protected() {
        let mut mgmt = [0u8; MGMT_HEADER_LEN];
        FrameWriter::new(&mut mgmt)
            .write_mgmt_header(SUBTYPE_BEACON, BROADCAST, AP, AP)
            .unwrap();
        assert_eq!(parse_data_header(&mgmt), Err(FrameError::NotData));
        assert_eq!(parse_data_header(&[0u8; 10]), Err(FrameError::TooShort));
        // A header claiming address 4 (both DS bits) but only 24 bytes long.
        let mut short = [0u8; DATA_HEADER_LEN];
        short[0] = ((SUBTYPE_DATA << 4) | (TYPE_DATA << 2)) as u8;
        short[1] = 0x03; // ToDS | FromDS
        assert_eq!(parse_data_header(&short), Err(FrameError::TooShort));

        // Protected frame: the body is ciphertext, never handed up.
        let mut frame = [0u8; MAX_DATA_FRAME];
        let mut w = FrameWriter::new(&mut frame);
        let fc = (u16::from(SUBTYPE_DATA) << 4)
            | (u16::from(TYPE_DATA) << 2)
            | FC_FLAG_TO_DS
            | FC_FLAG_PROTECTED;
        w.write_u16(fc).unwrap();
        w.write_u16(0).unwrap();
        w.write_bytes(&AP).unwrap();
        w.write_bytes(&STA).unwrap();
        w.write_bytes(&DEST).unwrap();
        w.write_u16(0).unwrap();
        w.write_bytes(&[0xde, 0xad]).unwrap();
        let len = w.len();
        let mut out = [0u8; MAX_ETHERNET_FRAME];
        assert_eq!(
            data_to_ethernet(&frame[..len], &mut out),
            Err(FrameError::Unsupported)
        );

        // Unprotected but not LLC/SNAP.
        let mut w = FrameWriter::new(&mut frame);
        let fc = (u16::from(SUBTYPE_DATA) << 4) | (u16::from(TYPE_DATA) << 2) | FC_FLAG_TO_DS;
        w.write_u16(fc).unwrap();
        w.write_u16(0).unwrap();
        w.write_bytes(&AP).unwrap();
        w.write_bytes(&STA).unwrap();
        w.write_bytes(&DEST).unwrap();
        w.write_u16(0).unwrap();
        w.write_bytes(&[0x01, 0x02]).unwrap();
        let len = w.len();
        assert_eq!(
            data_to_ethernet(&frame[..len], &mut out),
            Err(FrameError::BadElement)
        );

        // A frame too short to hold its Ethernet header.
        assert_eq!(
            write_ethernet(&mut out, DEST, STA, ETHERTYPE_IPV4, &[]),
            Ok(ETHERNET_HEADER_LEN)
        );
        assert_eq!(parse_ethernet(&out[..4]), Err(FrameError::TooShort));
    }

    #[test]
    fn internet_checksum_matches_rfc1071_example() {
        // RFC 1071 §3 worked example.
        let header = [0x00u8, 0x01, 0xf2, 0x03, 0xf4, 0xf5, 0xf6, 0xf7];
        assert_eq!(internet_checksum(&header), 0x220d);
        // A buffer carrying its own checksum sums to zero.
        let mut with_checksum = [0u8; 10];
        with_checksum[..8].copy_from_slice(&header);
        with_checksum[8..].copy_from_slice(&0x220du16.to_be_bytes());
        assert_eq!(internet_checksum(&with_checksum), 0);
        assert_eq!(internet_checksum(&[]), 0xffff);
    }
}
