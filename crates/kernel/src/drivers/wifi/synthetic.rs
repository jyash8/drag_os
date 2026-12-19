//! Synthetic 802.11 medium: a deterministic set of fake APs so the scan and
//! association paths can run end to end without radio hardware (the
//! `testcam` precedent in `drivers/media`).
//!
//! # The switch
//!
//! There is no build feature for this. [`available`] is a runtime gate:
//! the medium is used only in harness boots ([`crate::BOOT_TEST_MODE`] or
//! the `/test_mode` root-fs marker), never in an interactive boot, where a
//! fake scan result would be indistinguishable from a real one.
//!
//! The medium answers probe requests with probe responses built by
//! [`super::ieee80211::FrameWriter`] - the same wire format the parser
//! reads back, so a scan exercises the real codec, not a shortcut. One AP
//! deliberately emits a truncated information element to exercise the
//! malformed-frame path, one is hidden (wildcard probes get an empty
//! SSID), and one never answers at all.
//!
//! It also answers authentication (open system) and association requests:
//! open-network APs complete the join, while an AP advertising
//! confidentiality refuses the association with `STATUS_INVALID_IE` - the
//! status a hostapd-class AP sends when the RSN element it requires is
//! missing - because this station implements no WPA/RSN handshake.
//!
//! # Data path
//!
//! The medium also carries 802.11 data frames ([`DataRadio`]): an open AP
//! answers a ToDS frame from a station with a FromDS frame carrying the
//! Ethernet reply. The fake AP is a host, not a bridge: it answers ARP for
//! its own IPv4 address ([`AP_IPV4`]) and ICMP echo requests addressed to
//! it (so a test can ping it through the medium), and forwards nothing
//! else. Secured APs refuse data frames - there is no cipher here.

use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;

use super::ieee80211::{self, EthernetFrame, FrameWriter, MAX_DATA_FRAME, MAX_MGMT_FRAME, MgmtHeader};
use super::scan::{DataRadio, MgmtRadio, RxData, RxMgmt};
use crate::errno::{EINVAL, EOPNOTSUPP, Errno};

/// Maximum probe responses queued per transmit; deeper than the AP count.
pub const MAX_PENDING: usize = 16;
/// Maximum data frames queued per transmit (a reply per request today).
pub const MAX_PENDING_DATA: usize = 8;

/// IPv4 address the fake AP answers for (ARP and ICMP): the QEMU
/// user-mode gateway address, so it is on-link for the interface's
/// 10.0.2.15/24 configuration. In a harness boot the fake AP shadows the
/// real gateway while wlan0 is associated - that is the point of the test.
pub const AP_IPV4: [u8; 4] = [10, 0, 2, 2];

const ARP_LEN: usize = 28;
const ARP_OP_REQUEST: u16 = 1;
const ARP_OP_REPLY: u16 = 2;
const IPPROTO_ICMP: u8 = 1;
const ICMP_ECHO_REQUEST: u8 = 8;
const ICMP_ECHO_REPLY: u8 = 0;

/// Association id handed out by the fake APs: the two high bits are set
/// per 802.11 §9.4.1.5, the low bits are the station index.
const ASSOC_AID: u16 = 0xc001;

const CAP_ESS: u16 = ieee80211::CAPABILITY_ESS;
const CAP_PRIVACY: u16 = ieee80211::CAPABILITY_PRIVACY;

const RATES: [u8; 8] = [0x82, 0x84, 0x8b, 0x96, 0x0c, 0x12, 0x18, 0x24];

/// A minimal RSN element body (version 1, CCMP group/pairwise, PSK AKM):
/// the parser only cares that it is present, but a real-shaped body keeps
/// the fixture honest.
const RSN_BODY: [u8; 20] = [
    0x01, 0x00, // version
    0x00, 0x0f, 0xac, 0x04, // group cipher: CCMP
    0x01, 0x00, // pairwise count
    0x00, 0x0f, 0xac, 0x04, // pairwise: CCMP
    0x01, 0x00, // AKM count
    0x00, 0x0f, 0xac, 0x02, // AKM: PSK
    0x00, 0x00, // capabilities
];

/// One fake access point.
struct SyntheticAp {
    bssid: [u8; 6],
    ssid: &'static [u8],
    channel: u8,
    capability: u16,
    beacon_interval: u16,
    rssi_dbm: i8,
    /// Advertise an RSN element (and the privacy capability bit).
    rsn: bool,
    /// Answer wildcard probes with an empty SSID, directed ones with `ssid`.
    hidden: bool,
    /// Emit a truncated vendor IE after the valid elements.
    malformed: bool,
    /// Answer probe requests at all (false: beacon-only AP).
    responds: bool,
}

const APS: &[SyntheticAp] = &[
    SyntheticAp {
        bssid: [0x02, 0xaa, 0x00, 0x00, 0x00, 0x01],
        ssid: b"DragOS-Open",
        channel: 6,
        capability: CAP_ESS,
        beacon_interval: 100,
        rssi_dbm: -42,
        rsn: false,
        hidden: false,
        malformed: false,
        responds: true,
    },
    SyntheticAp {
        bssid: [0x02, 0xaa, 0x00, 0x00, 0x00, 0x02],
        ssid: b"DragOS-Secure",
        channel: 11,
        capability: CAP_ESS | CAP_PRIVACY,
        beacon_interval: 100,
        rssi_dbm: -61,
        rsn: true,
        hidden: false,
        malformed: false,
        responds: true,
    },
    SyntheticAp {
        bssid: [0x02, 0xaa, 0x00, 0x00, 0x00, 0x03],
        ssid: b"DragOS-Hidden",
        channel: 1,
        capability: CAP_ESS,
        beacon_interval: 100,
        rssi_dbm: -83,
        rsn: false,
        hidden: true,
        malformed: false,
        responds: true,
    },
    SyntheticAp {
        bssid: [0x02, 0xaa, 0x00, 0x00, 0x00, 0x04],
        ssid: b"DragOS-Broken",
        channel: 36,
        capability: CAP_ESS,
        beacon_interval: 100,
        rssi_dbm: -74,
        rsn: false,
        hidden: false,
        malformed: true,
        responds: true,
    },
    SyntheticAp {
        bssid: [0x02, 0xaa, 0x00, 0x00, 0x00, 0x05],
        ssid: b"DragOS-Silent",
        channel: 44,
        capability: CAP_ESS,
        beacon_interval: 100,
        rssi_dbm: -90,
        rsn: false,
        hidden: false,
        malformed: false,
        responds: false,
    },
];

/// Is this a harness boot? Same gate as `drivers/media/testcam.rs`: the
/// loader's test flag can be missed by QEMU's prebuilt ESP, so the root-fs
/// `/test_mode` marker (written by the harness before every test) is the
/// reliable second signal.
fn harness_boot() -> bool {
    if crate::BOOT_TEST_MODE.load(Ordering::Relaxed) {
        return true;
    }
    crate::fs::lookup("test_mode").is_some()
}

/// True when the synthetic medium may be used (harness boot only).
pub fn available() -> bool {
    harness_boot()
}

/// The synthetic medium: a queue of management responses produced by the
/// fake AP set. One instance per exchange; no global state.
pub struct SyntheticRadio {
    pending: VecDeque<RxMgmt>,
    pending_data: VecDeque<RxData>,
    probe_requests: u32,
    auth_requests: u32,
    assoc_requests: u32,
}

impl SyntheticRadio {
    pub fn new() -> Self {
        Self {
            pending: VecDeque::new(),
            pending_data: VecDeque::new(),
            probe_requests: 0,
            auth_requests: 0,
            assoc_requests: 0,
        }
    }

    /// Probe requests this medium has accepted. Test-only: the production
    /// scan reports its own counters ([`super::scan::ScanStats`]).
    #[cfg(test)]
    pub fn probe_requests(&self) -> u32 {
        self.probe_requests
    }

    fn push(&mut self, frame: &[u8], rssi_dbm: i8) {
        if frame.len() > MAX_MGMT_FRAME || self.pending.len() >= MAX_PENDING {
            return;
        }
        let mut rx = RxMgmt {
            buf: [0u8; MAX_MGMT_FRAME],
            len: frame.len(),
            rssi_dbm,
        };
        rx.buf[..frame.len()].copy_from_slice(frame);
        self.pending.push_back(rx);
    }

    fn ap_by_bssid(bssid: [u8; 6]) -> Option<&'static SyntheticAp> {
        APS.iter().find(|ap| ap.bssid == bssid)
    }

    /// Probe request: every matching AP queues a probe response.
    fn handle_probe(&mut self, frame: &[u8], header: MgmtHeader) {
        self.probe_requests += 1;
        let requested = ieee80211::find_ie(frame, ieee80211::IE_SSID).unwrap_or(&[]);
        for ap in APS {
            if !ap.responds {
                continue;
            }
            if !requested.is_empty() && requested != ap.ssid {
                continue;
            }
            let hide_ssid = ap.hidden && requested.is_empty();
            let mut buf = [0u8; MAX_MGMT_FRAME];
            if let Ok(len) = build_probe_response(&mut buf, ap, header.addr2, hide_ssid) {
                self.push(&buf[..len], ap.rssi_dbm);
            }
        }
    }

    /// Authentication request: open system, sequence 1, is answered by
    /// sequence 2. An RSN AP still authenticates openly - confidentiality
    /// starts after association - so only the algorithm/sequence is checked.
    fn handle_auth(&mut self, frame: &[u8], header: MgmtHeader) -> Result<(), Errno> {
        self.auth_requests += 1;
        let Some(ap) = Self::ap_by_bssid(header.addr1) else {
            // No AP at that address: nobody answers.
            return Ok(());
        };
        if !ap.responds {
            return Ok(());
        }
        let body = ieee80211::parse_auth(frame).map_err(|_| EINVAL)?;
        let status = if body.algorithm != ieee80211::AUTH_ALG_OPEN {
            ieee80211::STATUS_AUTH_ALG_UNSUPPORTED
        } else if body.sequence != ieee80211::AUTH_SEQ_REQUEST {
            ieee80211::STATUS_UNSPECIFIED_FAILURE
        } else {
            ieee80211::STATUS_SUCCESS
        };
        let mut buf = [0u8; MAX_MGMT_FRAME];
        if let Ok(len) = ieee80211::build_auth_response(&mut buf, header.addr2, ap.bssid, status) {
            self.push(&buf[..len], ap.rssi_dbm);
        }
        Ok(())
    }

    /// Association request: an open-network AP accepts; an AP that
    /// advertises confidentiality refuses, because this station cannot run
    /// the 4-way handshake. The refusal carries the code a hostapd-class AP
    /// sends when the RSN element is missing from the request.
    fn handle_assoc(&mut self, frame: &[u8], header: MgmtHeader) -> Result<(), Errno> {
        self.assoc_requests += 1;
        let Some(ap) = Self::ap_by_bssid(header.addr1) else {
            return Ok(());
        };
        if !ap.responds {
            return Ok(());
        }
        ieee80211::parse_assoc_request(frame).map_err(|_| EINVAL)?;
        let secured = ap.rsn || ap.capability & CAP_PRIVACY != 0;
        let (status, aid) = if secured {
            (ieee80211::STATUS_INVALID_IE, 0)
        } else {
            (ieee80211::STATUS_SUCCESS, ASSOC_AID)
        };
        let mut buf = [0u8; MAX_MGMT_FRAME];
        if let Ok(len) = ieee80211::build_assoc_response(
            &mut buf,
            header.addr2,
            ap.bssid,
            ap.capability,
            status,
            aid,
        ) {
            self.push(&buf[..len], ap.rssi_dbm);
        }
        Ok(())
    }

    fn push_data(&mut self, frame: &[u8], rssi_dbm: i8) {
        if frame.len() > MAX_DATA_FRAME || self.pending_data.len() >= MAX_PENDING_DATA {
            return;
        }
        let mut rx = RxData {
            buf: [0u8; MAX_DATA_FRAME],
            len: frame.len(),
            rssi_dbm,
        };
        rx.buf[..frame.len()].copy_from_slice(frame);
        self.pending_data.push_back(rx);
    }

    /// Data frame from a station: the addressed open AP answers with the
    /// Ethernet reply (ARP/ICMP for itself), encapsulated FromDS. A frame
    /// to an unknown or silent AP is accepted and unanswered; a secured AP
    /// refuses because no cipher exists.
    fn handle_data(&mut self, frame: &[u8]) -> Result<(), Errno> {
        let data = ieee80211::parse_data_frame(frame).map_err(|_| EINVAL)?;
        let header = data.header;
        if header.protected() {
            // No key management or cipher: never pretend it was delivered.
            return Err(EOPNOTSUPP);
        }
        // Only the station-to-AP direction is modelled (ToDS, no FromDS).
        if !header.to_ds() || header.from_ds() {
            return Ok(());
        }
        let Some(ap) = Self::ap_by_bssid(header.addr1) else {
            return Ok(());
        };
        if !ap.responds {
            return Ok(());
        }
        if ap.rsn || ap.capability & CAP_PRIVACY != 0 {
            return Err(EOPNOTSUPP);
        }
        let Some((ethertype, payload)) = ieee80211::parse_llc_snap(data.body) else {
            return Ok(());
        };
        let eth = EthernetFrame {
            destination: header.destination(),
            source: header.source(),
            ethertype,
            payload,
        };
        let Some(reply) = ap_answer(ap, &eth) else {
            return Ok(());
        };
        let mut buf = [0u8; MAX_DATA_FRAME];
        if let Ok(len) = ieee80211::ap_ethernet_to_data(&mut buf, ap.bssid, &reply) {
            self.push_data(&buf[..len], ap.rssi_dbm);
        }
        Ok(())
    }
}

impl Default for SyntheticRadio {
    fn default() -> Self {
        Self::new()
    }
}

impl MgmtRadio for SyntheticRadio {
    fn transmit(&mut self, frame: &[u8]) -> Result<(), Errno> {
        let header = ieee80211::parse_mgmt_header(frame).map_err(|_| EINVAL)?;
        match ieee80211::frame_subtype(header.fc) {
            ieee80211::SUBTYPE_PROBE_REQ => {
                self.handle_probe(frame, header);
                Ok(())
            }
            ieee80211::SUBTYPE_AUTH => self.handle_auth(frame, header),
            ieee80211::SUBTYPE_ASSOC_REQ => self.handle_assoc(frame, header),
            ieee80211::SUBTYPE_DEAUTH | ieee80211::SUBTYPE_DISASSOC => {
                // The medium keeps no per-station state, so a leave frame
                // needs no answer; it must still be well-formed to be
                // accepted. `disconnect` relies on this being honest.
                ieee80211::parse_reason_frame(frame).map_err(|_| EINVAL)?;
                Ok(())
            }
            // Only the management exchanges above exist; anything else is
            // refused, never faked.
            _ => Err(EOPNOTSUPP),
        }
    }

    fn receive(&mut self) -> Option<RxMgmt> {
        self.pending.pop_front()
    }
}

impl DataRadio for SyntheticRadio {
    fn transmit_data(&mut self, frame: &[u8]) -> Result<(), Errno> {
        self.handle_data(frame)
    }

    fn receive_data(&mut self) -> Option<RxData> {
        self.pending_data.pop_front()
    }
}

/// Build one probe response for `ap`, addressed to `client`.
fn build_probe_response(
    buf: &mut [u8],
    ap: &SyntheticAp,
    client: [u8; 6],
    hide_ssid: bool,
) -> Result<usize, ieee80211::FrameError> {
    let mut w = FrameWriter::new(buf);
    w.write_mgmt_header(ieee80211::SUBTYPE_PROBE_RESP, client, ap.bssid, ap.bssid)?;
    w.write_u64(0)?; // timestamp
    w.write_u16(ap.beacon_interval)?;
    w.write_u16(ap.capability)?;
    w.write_ie(ieee80211::IE_SSID, if hide_ssid { &[] } else { ap.ssid })?;
    w.write_ie(ieee80211::IE_SUPPORTED_RATES, &RATES)?;
    w.write_ie(ieee80211::IE_DS_PARAMETER, &[ap.channel])?;
    w.write_ie(ieee80211::IE_TIM, &[1, 2, 0x04, 0x00])?;
    if ap.rsn {
        w.write_ie(ieee80211::IE_RSN, &RSN_BODY)?;
    }
    if ap.malformed {
        // Deliberate truncation: the IE header claims 255 body bytes and
        // only one follows, so the parser must reject the frame.
        w.write_u8(ieee80211::IE_VENDOR)?;
        w.write_u8(0xff)?;
        w.write_u8(0x00)?;
    }
    Ok(w.len())
}

/// What the fake AP answers for one received Ethernet frame: an ARP reply
/// for its own IPv4 address, or an ICMP echo reply for a request addressed
/// to it. `None` for anything else - it is a host, not a bridge, so no
/// frame is forwarded or blindly echoed.
fn ap_answer(ap: &SyntheticAp, eth: &EthernetFrame<'_>) -> Option<Vec<u8>> {
    match eth.ethertype {
        ieee80211::ETHERTYPE_ARP => arp_answer(ap, eth),
        ieee80211::ETHERTYPE_IPV4 => icmp_answer(ap, eth),
        _ => None,
    }
}

/// Answer an ARP request for [`AP_IPV4`] (RFC 826): the reply is addressed
/// to the requester with the AP's hardware and protocol addresses.
fn arp_answer(ap: &SyntheticAp, eth: &EthernetFrame<'_>) -> Option<Vec<u8>> {
    let p = eth.payload;
    // htype Ethernet, ptype IPv4, hlen 6, plen 4, opcode request.
    if p.len() < ARP_LEN
        || u16::from_be_bytes([p[0], p[1]]) != 1
        || u16::from_be_bytes([p[2], p[3]]) != ieee80211::ETHERTYPE_IPV4
        || p[4] != 6
        || p[5] != 4
        || u16::from_be_bytes([p[6], p[7]]) != ARP_OP_REQUEST
    {
        return None;
    }
    if [p[24], p[25], p[26], p[27]] != AP_IPV4 {
        return None;
    }
    let mut reply = [0u8; ARP_LEN];
    reply[0..2].copy_from_slice(&1u16.to_be_bytes());
    reply[2..4].copy_from_slice(&ieee80211::ETHERTYPE_IPV4.to_be_bytes());
    reply[4] = 6;
    reply[5] = 4;
    reply[6..8].copy_from_slice(&ARP_OP_REPLY.to_be_bytes());
    reply[8..14].copy_from_slice(&ap.bssid);
    reply[14..18].copy_from_slice(&AP_IPV4);
    reply[18..24].copy_from_slice(&p[8..14]); // requester hardware address
    reply[24..28].copy_from_slice(&p[14..18]); // requester protocol address
    let mut out = [0u8; ieee80211::MAX_ETHERNET_FRAME];
    let len = ieee80211::write_ethernet(
        &mut out,
        eth.source,
        ap.bssid,
        ieee80211::ETHERTYPE_ARP,
        &reply,
    )
    .ok()?;
    Some(out[..len].to_vec())
}

/// Answer an ICMP echo request addressed to [`AP_IPV4`]: swap the IPv4
/// addresses, turn the request into a reply and recompute both checksums.
fn icmp_answer(ap: &SyntheticAp, eth: &EthernetFrame<'_>) -> Option<Vec<u8>> {
    let ip = eth.payload;
    if ip.len() < 20 || ip[0] >> 4 != 4 {
        return None;
    }
    let ihl = usize::from(ip[0] & 0x0f) * 4;
    if ihl < 20 || ip.len() < ihl + 8 || ip[9] != IPPROTO_ICMP {
        return None;
    }
    let total = usize::from(u16::from_be_bytes([ip[2], ip[3]])).min(ip.len());
    if total < ihl + 8 {
        return None;
    }
    if [ip[16], ip[17], ip[18], ip[19]] != AP_IPV4 {
        return None;
    }
    let icmp = &ip[ihl..total];
    if icmp[0] != ICMP_ECHO_REQUEST || icmp[1] != 0 {
        return None;
    }

    // IPv4 header: same options, addresses swapped, fresh TTL and checksum.
    let mut out_ip = ip[..ihl].to_vec();
    out_ip[8] = 64;
    out_ip[12..16].copy_from_slice(&ip[16..20]);
    out_ip[16..20].copy_from_slice(&ip[12..16]);
    out_ip[10] = 0;
    out_ip[11] = 0;
    let csum = ieee80211::internet_checksum(&out_ip);
    out_ip[10..12].copy_from_slice(&csum.to_be_bytes());

    // ICMP: echo reply, recomputed checksum over id/sequence/data too.
    let mut out_icmp = icmp.to_vec();
    out_icmp[0] = ICMP_ECHO_REPLY;
    out_icmp[2] = 0;
    out_icmp[3] = 0;
    let csum = ieee80211::internet_checksum(&out_icmp);
    out_icmp[2..4].copy_from_slice(&csum.to_be_bytes());

    let mut payload = out_ip;
    payload.extend_from_slice(&out_icmp);
    let mut out = [0u8; ieee80211::MAX_ETHERNET_FRAME];
    let len = ieee80211::write_ethernet(
        &mut out,
        eth.source,
        ap.bssid,
        ieee80211::ETHERTYPE_IPV4,
        &payload,
    )
    .ok()?;
    Some(out[..len].to_vec())
}

#[cfg(test)]
mod tests {
    use super::super::scan::{ScanTable, scan_once};
    use super::*;

    const STA: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x01];

    fn scan(ssid: Option<&[u8]>) -> ScanTable {
        let mut radio = SyntheticRadio::new();
        let mut table = ScanTable::new();
        scan_once(&mut radio, STA, ssid, &mut table).unwrap();
        table
    }

    #[test]
    fn wildcard_probe_hides_the_hidden_ssid() {
        let table = scan(None);
        let hidden = table
            .iter()
            .find(|r| r.bss.bssid == APS[2].bssid)
            .expect("hidden AP answered");
        assert!(hidden.bss.ssid.is_empty());
    }

    #[test]
    fn directed_probe_reveals_the_hidden_ssid() {
        let table = scan(Some(b"DragOS-Hidden"));
        assert_eq!(table.len(), 1);
        let found = table.get(0).unwrap();
        assert_eq!(found.bss.ssid.as_bytes(), b"DragOS-Hidden");
        assert_eq!(found.bss.channel, Some(1));
    }

    #[test]
    fn silent_ap_never_answers() {
        let table = scan(None);
        assert!(
            table.iter().all(|r| r.bss.bssid != APS[4].bssid),
            "beacon-only AP has no probe response in this medium"
        );
    }

    #[test]
    fn secure_ap_advertises_rsn_and_privacy() {
        let table = scan(None);
        let secure = table
            .iter()
            .find(|r| r.bss.bssid == APS[1].bssid)
            .expect("secure AP answered");
        assert!(secure.bss.rsn && secure.bss.privacy);
        assert_eq!(secure.rssi_dbm, -61);
        assert_eq!(secure.bss.channel, Some(11));
    }

    #[test]
    fn non_probe_frames_are_refused() {
        let mut radio = SyntheticRadio::new();
        let mut buf = [0u8; MAX_MGMT_FRAME];
        let mut w = FrameWriter::new(&mut buf);
        w.write_mgmt_header(
            ieee80211::SUBTYPE_PROBE_RESP,
            APS[0].bssid,
            STA,
            APS[0].bssid,
        )
        .unwrap();
        let len = w.len();
        assert_eq!(radio.transmit(&buf[..len]), Err(EOPNOTSUPP));
        assert_eq!(radio.probe_requests, 0);
    }

    fn auth(radio: &mut SyntheticRadio, bssid: [u8; 6]) -> Option<RxMgmt> {
        let mut buf = [0u8; MAX_MGMT_FRAME];
        let len = ieee80211::build_auth_request(&mut buf, STA, bssid).unwrap();
        radio.transmit(&buf[..len]).unwrap();
        radio.receive()
    }

    fn assoc(radio: &mut SyntheticRadio, ap: &SyntheticAp, ssid: &[u8]) -> Option<RxMgmt> {
        let mut buf = [0u8; MAX_MGMT_FRAME];
        let len = ieee80211::build_assoc_request(
            &mut buf,
            STA,
            ap.bssid,
            ssid,
            ieee80211::CAPABILITY_ESS,
        )
        .unwrap();
        radio.transmit(&buf[..len]).unwrap();
        radio.receive()
    }

    #[test]
    fn open_ap_completes_auth_and_assoc() {
        let ap = &APS[0];
        let mut radio = SyntheticRadio::new();
        let rx = auth(&mut radio, ap.bssid).expect("auth response");
        let auth_body = ieee80211::parse_auth(&rx.buf[..rx.len]).unwrap();
        assert_eq!(auth_body.algorithm, ieee80211::AUTH_ALG_OPEN);
        assert_eq!(auth_body.sequence, ieee80211::AUTH_SEQ_RESPONSE);
        assert_eq!(auth_body.status, ieee80211::STATUS_SUCCESS);

        let rx = assoc(&mut radio, ap, ap.ssid).expect("assoc response");
        let assoc_body = ieee80211::parse_assoc_response(&rx.buf[..rx.len]).unwrap();
        assert_eq!(assoc_body.status, ieee80211::STATUS_SUCCESS);
        assert_eq!(assoc_body.aid, ASSOC_AID);
        assert_eq!(radio.auth_requests, 1);
        assert_eq!(radio.assoc_requests, 1);
    }

    #[test]
    fn rsn_ap_refuses_assoc_but_authenticates() {
        let ap = &APS[1];
        let mut radio = SyntheticRadio::new();
        let rx = auth(&mut radio, ap.bssid).expect("open auth is pre-security");
        assert_eq!(
            ieee80211::parse_auth(&rx.buf[..rx.len]).unwrap().status,
            ieee80211::STATUS_SUCCESS
        );
        let rx = assoc(&mut radio, ap, ap.ssid).expect("assoc response");
        let assoc_body = ieee80211::parse_assoc_response(&rx.buf[..rx.len]).unwrap();
        assert_eq!(assoc_body.status, ieee80211::STATUS_INVALID_IE);
        assert_eq!(assoc_body.aid, 0);
    }

    #[test]
    fn unsupported_auth_algorithm_and_sequence_are_refused() {
        let ap = &APS[0];
        let mut radio = SyntheticRadio::new();
        for (algorithm, sequence, status) in [
            (1u16, 1u16, ieee80211::STATUS_AUTH_ALG_UNSUPPORTED),
            (0, 3, ieee80211::STATUS_UNSPECIFIED_FAILURE),
        ] {
            let mut buf = [0u8; MAX_MGMT_FRAME];
            let mut w = FrameWriter::new(&mut buf);
            w.write_mgmt_header(ieee80211::SUBTYPE_AUTH, ap.bssid, STA, ap.bssid)
                .unwrap();
            w.write_u16(algorithm).unwrap();
            w.write_u16(sequence).unwrap();
            w.write_u16(0).unwrap();
            let len = w.len();
            radio.transmit(&buf[..len]).unwrap();
            let rx = radio.receive().expect("auth response");
            assert_eq!(
                ieee80211::parse_auth(&rx.buf[..rx.len]).unwrap().status,
                status
            );
        }
    }

    #[test]
    fn unknown_bssid_gets_no_answer() {
        let mut radio = SyntheticRadio::new();
        assert!(auth(&mut radio, [0x02, 0x00, 0x00, 0x00, 0x00, 0xff]).is_none());
    }

    #[test]
    fn leave_frames_are_accepted() {
        let ap = &APS[0];
        let mut radio = SyntheticRadio::new();
        let mut buf = [0u8; MAX_MGMT_FRAME];
        let len = ieee80211::build_deauth(
            &mut buf,
            ap.bssid,
            STA,
            ap.bssid,
            ieee80211::REASON_DEAUTH_LEAVING,
        )
        .unwrap();
        assert_eq!(radio.transmit(&buf[..len]), Ok(()));
        let len = ieee80211::build_disassoc(
            &mut buf,
            ap.bssid,
            STA,
            ap.bssid,
            ieee80211::REASON_DISASSOC_LEAVING,
        )
        .unwrap();
        assert_eq!(radio.transmit(&buf[..len]), Ok(()));
        assert!(radio.receive().is_none());
    }

    const STATION_IPV4: [u8; 4] = [10, 0, 2, 15];

    /// One ARP request for `target_ip` from `requester` as an Ethernet frame.
    fn arp_request(requester: [u8; 6], target_ip: [u8; 4]) -> ([u8; 64], usize) {
        let mut arp = [0u8; ARP_LEN];
        arp[0..2].copy_from_slice(&1u16.to_be_bytes());
        arp[2..4].copy_from_slice(&ieee80211::ETHERTYPE_IPV4.to_be_bytes());
        arp[4] = 6;
        arp[5] = 4;
        arp[6..8].copy_from_slice(&ARP_OP_REQUEST.to_be_bytes());
        arp[8..14].copy_from_slice(&requester);
        arp[14..18].copy_from_slice(&STATION_IPV4);
        arp[24..28].copy_from_slice(&target_ip);
        let mut eth = [0u8; 64];
        let len = ieee80211::write_ethernet(
            &mut eth,
            ieee80211::BROADCAST,
            requester,
            ieee80211::ETHERTYPE_ARP,
            &arp,
        )
        .unwrap();
        (eth, len)
    }

    /// One ICMP echo request to the AP as an Ethernet frame.
    fn icmp_echo_request(station: [u8; 6], ap: [u8; 6]) -> ([u8; 128], usize) {
        let mut icmp = [0u8; 16];
        icmp[0] = ICMP_ECHO_REQUEST;
        icmp[4..6].copy_from_slice(&0x1234u16.to_be_bytes());
        icmp[6..8].copy_from_slice(&1u16.to_be_bytes());
        icmp[8..16].copy_from_slice(b"dragos!!");
        let csum = ieee80211::internet_checksum(&icmp);
        icmp[2..4].copy_from_slice(&csum.to_be_bytes());

        let mut ip = [0u8; 20];
        ip[0] = 0x45;
        ip[2..4].copy_from_slice(&36u16.to_be_bytes());
        ip[8] = 64;
        ip[9] = IPPROTO_ICMP;
        ip[12..16].copy_from_slice(&STATION_IPV4);
        ip[16..20].copy_from_slice(&AP_IPV4);
        let csum = ieee80211::internet_checksum(&ip);
        ip[10..12].copy_from_slice(&csum.to_be_bytes());

        let mut payload = Vec::new();
        payload.extend_from_slice(&ip);
        payload.extend_from_slice(&icmp);
        let mut eth = [0u8; 128];
        let len = ieee80211::write_ethernet(
            &mut eth,
            ap,
            station,
            ieee80211::ETHERTYPE_IPV4,
            &payload,
        )
        .unwrap();
        (eth, len)
    }

    /// Send one Ethernet frame as a ToDS data frame and return the Ethernet
    /// answer, if the AP gives one.
    fn exchange(
        radio: &mut SyntheticRadio,
        station: [u8; 6],
        bssid: [u8; 6],
        eth: &[u8],
    ) -> Option<Vec<u8>> {
        let mut frame = [0u8; MAX_DATA_FRAME];
        let len = ieee80211::ethernet_to_data(&mut frame, station, bssid, eth).unwrap();
        radio.transmit_data(&frame[..len]).unwrap();
        let rx = radio.receive_data()?;
        let mut out = [0u8; ieee80211::MAX_ETHERNET_FRAME];
        let out_len = ieee80211::data_to_ethernet(&rx.buf[..rx.len], &mut out).unwrap();
        Some(out[..out_len].to_vec())
    }

    #[test]
    fn open_ap_answers_arp_and_icmp_for_its_address() {
        let ap = &APS[0];
        let mut radio = SyntheticRadio::new();

        let (eth, len) = arp_request(STA, AP_IPV4);
        let reply = exchange(&mut radio, STA, ap.bssid, &eth[..len]).expect("ARP reply");
        let arp = ieee80211::parse_ethernet(&reply).unwrap();
        assert_eq!(arp.destination, STA);
        assert_eq!(arp.source, ap.bssid);
        assert_eq!(arp.ethertype, ieee80211::ETHERTYPE_ARP);
        assert_eq!(
            u16::from_be_bytes([arp.payload[6], arp.payload[7]]),
            ARP_OP_REPLY
        );
        assert_eq!(&arp.payload[8..14], &ap.bssid);
        assert_eq!(&arp.payload[14..18], &AP_IPV4);
        assert_eq!(&arp.payload[18..24], &STA);
        assert_eq!(&arp.payload[24..28], &STATION_IPV4);

        let (eth, len) = icmp_echo_request(STA, ap.bssid);
        let reply = exchange(&mut radio, STA, ap.bssid, &eth[..len]).expect("ICMP reply");
        let eth = ieee80211::parse_ethernet(&reply).unwrap();
        assert_eq!(eth.destination, STA);
        assert_eq!(eth.source, ap.bssid);
        let ip = eth.payload;
        assert_eq!(ip[0] >> 4, 4);
        assert_eq!([ip[12], ip[13], ip[14], ip[15]], AP_IPV4, "source is the AP");
        assert_eq!([ip[16], ip[17], ip[18], ip[19]], STATION_IPV4);
        let ihl = usize::from(ip[0] & 0x0f) * 4;
        assert_eq!(ieee80211::internet_checksum(&ip[..ihl]), 0);
        let icmp = &ip[ihl..];
        assert_eq!(icmp[0], ICMP_ECHO_REPLY);
        assert_eq!(ieee80211::internet_checksum(icmp), 0);
    }

    #[test]
    fn secured_ap_refuses_data_and_unknown_ap_is_silent() {
        let mut radio = SyntheticRadio::new();
        let (eth, len) = arp_request(STA, AP_IPV4);
        let mut frame = [0u8; MAX_DATA_FRAME];

        let flen = ieee80211::ethernet_to_data(&mut frame, STA, APS[1].bssid, &eth[..len]).unwrap();
        assert_eq!(radio.transmit_data(&frame[..flen]), Err(EOPNOTSUPP));
        assert!(radio.receive_data().is_none());

        let unknown = [0x02, 0xff, 0x00, 0x00, 0x00, 0x01];
        let flen = ieee80211::ethernet_to_data(&mut frame, STA, unknown, &eth[..len]).unwrap();
        assert_eq!(radio.transmit_data(&frame[..flen]), Ok(()));
        assert!(radio.receive_data().is_none());
    }

    #[test]
    fn protected_data_frames_are_refused() {
        let mut radio = SyntheticRadio::new();
        let mut buf = [0u8; MAX_DATA_FRAME];
        let mut w = FrameWriter::new(&mut buf);
        let fc = (u16::from(ieee80211::SUBTYPE_DATA) << 4)
            | (u16::from(ieee80211::TYPE_DATA) << 2)
            | ieee80211::FC_FLAG_TO_DS
            | ieee80211::FC_FLAG_PROTECTED;
        w.write_u16(fc).unwrap();
        w.write_u16(0).unwrap();
        w.write_bytes(&APS[0].bssid).unwrap();
        w.write_bytes(&STA).unwrap();
        w.write_bytes(&[0x02; 6]).unwrap();
        w.write_u16(0).unwrap();
        w.write_bytes(&[0xde, 0xad, 0xbe, 0xef]).unwrap();
        let len = w.len();
        assert_eq!(radio.transmit_data(&buf[..len]), Err(EOPNOTSUPP));
    }
}
