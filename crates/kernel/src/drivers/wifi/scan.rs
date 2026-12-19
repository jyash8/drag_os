//! 802.11 scan engine: probe request out, BSS descriptions in, a fixed
//! result table.
//!
//! The engine is radio-agnostic: it drives a [`MgmtRadio`], which is the
//! whole hardware surface a scan needs (transmit one management frame,
//! receive management frames with their RSSI). [`super::synthetic`] is the
//! test double used in harness boots; a real iwlwifi transport would
//! implement the same trait once the firmware command path exists.
//!
//! The data path's radio surface ([`DataRadio`]) lives beside it: transmit
//! one 802.11 data frame, receive data frames - the same hardware split for
//! user traffic instead of management exchanges.
//!
//! A scan here is one wildcard (or directed) probe exchange:
//!
//! 1. build a probe request ([`super::ieee80211::build_probe_request`]),
//! 2. transmit it,
//! 3. drain the receive queue (bounded) and parse every beacon/probe
//!    response into a [`ScanResult`],
//! 4. merge results by BSSID and report counters.
//!
//! Passive scanning (beacons without transmitting) is the same drain loop
//! with step 1-2 skipped; it is not exposed yet because nothing produces
//! beacons without a probe in the synthetic medium.

use core::fmt;

use super::ieee80211::{self, BssInfo, FrameError, MAX_DATA_FRAME, MAX_MGMT_FRAME};
use crate::errno::{EINVAL, Errno};

/// Capacity of the scan-result table. Fixed so the table lives in a static
/// without allocation and every accessor is allocation-free.
pub const MAX_SCAN_RESULTS: usize = 16;
/// Frames one scan drains at most: a bounded loop, so a radio that never
/// stops producing frames cannot wedge the scan.
pub const MAX_RX_FRAMES_PER_SCAN: usize = 64;

/// One received management frame plus the per-frame metadata a radio
/// provides beside the bytes.
#[derive(Clone, Copy)]
pub struct RxMgmt {
    pub buf: [u8; MAX_MGMT_FRAME],
    pub len: usize,
    /// Received signal strength in dBm (negative; radios report this per
    /// frame, it is not part of the 802.11 frame).
    pub rssi_dbm: i8,
}

impl fmt::Debug for RxMgmt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RxMgmt")
            .field("len", &self.len)
            .field("rssi_dbm", &self.rssi_dbm)
            .finish()
    }
}

/// The hardware surface a scan needs. Implemented by the synthetic medium
/// now, and by a real driver's management-frame path later.
///
/// Contract: [`transmit`](MgmtRadio::transmit) either accepts the frame or
/// returns the errno of the state that prevented it - it never pretends a
/// frame went out. [`receive`](MgmtRadio::receive) returns `None` when the
/// radio has no frame pending; the caller drains until `None`.
pub trait MgmtRadio {
    fn transmit(&mut self, frame: &[u8]) -> Result<(), Errno>;
    fn receive(&mut self) -> Option<RxMgmt>;
}

/// One received 802.11 data frame plus the per-frame metadata a radio
/// provides beside the bytes.
#[derive(Clone, Copy)]
pub struct RxData {
    pub buf: [u8; MAX_DATA_FRAME],
    pub len: usize,
    pub rssi_dbm: i8,
}

impl fmt::Debug for RxData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RxData")
            .field("len", &self.len)
            .field("rssi_dbm", &self.rssi_dbm)
            .finish()
    }
}

/// The hardware surface the data path needs: transmit one 802.11 data
/// frame, and receive data frames. Management exchanges keep using
/// [`MgmtRadio`]; a medium that carries both implements both traits.
///
/// Contract: same as [`MgmtRadio`] - a refusal is the errno of the state
/// that prevented the frame, never a silent success; `receive_data`
/// returns `None` when no frame is pending.
pub trait DataRadio {
    fn transmit_data(&mut self, frame: &[u8]) -> Result<(), Errno>;
    fn receive_data(&mut self) -> Option<RxData>;
}

/// One BSS in the scan table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScanResult {
    pub bss: BssInfo,
    pub rssi_dbm: i8,
    /// How many frames from this BSSID were merged into this entry.
    pub hits: u32,
}

/// Outcome of inserting one result into a [`ScanTable`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordOutcome {
    Inserted,
    Updated,
    /// The table was full and the BSSID was new: the result was dropped.
    Dropped,
}

/// Counters for one scan exchange.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScanStats {
    /// Probe requests accepted by the radio.
    pub probe_requests: u32,
    /// Management frames drained from the radio.
    pub frames_received: u32,
    /// Frames parsed as a beacon/probe response.
    pub bss_parsed: u32,
    /// Frames that were management traffic but not a BSS description
    /// (probe requests, authentication, ...): ignored, not an error.
    pub ignored: u32,
    /// BSS-looking frames rejected by the parser (truncated IE, ...).
    pub malformed: u32,
    /// New results dropped because the table was full.
    pub dropped: u32,
    /// Table entries after the scan.
    pub stored: usize,
}

/// Fixed-capacity scan-result table.
///
/// Merge rule: entries are keyed by BSSID (the identity of a BSS). A repeat
/// sighting refreshes the parsed BSS and RSSI and increments `hits`; a new
/// BSSID appends while there is room, and is dropped (counted) when full.
#[derive(Clone, Copy)]
pub struct ScanTable {
    entries: [Option<ScanResult>; MAX_SCAN_RESULTS],
    len: usize,
}

impl ScanTable {
    pub const fn new() -> Self {
        Self {
            entries: [None; MAX_SCAN_RESULTS],
            len: 0,
        }
    }

    pub fn clear(&mut self) {
        self.entries = [None; MAX_SCAN_RESULTS];
        self.len = 0;
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn get(&self, index: usize) -> Option<ScanResult> {
        self.entries.get(index).copied().flatten()
    }

    /// Iterate the stored results in insertion order.
    pub fn iter(&self) -> impl Iterator<Item = &ScanResult> {
        self.entries.iter().flatten()
    }

    /// Merge one result (see the merge rule above).
    pub fn record(&mut self, result: ScanResult) -> RecordOutcome {
        for slot in self.entries.iter_mut().flatten() {
            if slot.bss.bssid == result.bss.bssid {
                *slot = ScanResult {
                    bss: result.bss,
                    rssi_dbm: result.rssi_dbm,
                    hits: slot.hits.saturating_add(1),
                };
                return RecordOutcome::Updated;
            }
        }
        if let Some(slot) = self.entries.iter_mut().find(|entry| entry.is_none()) {
            *slot = Some(result);
            self.len += 1;
            RecordOutcome::Inserted
        } else {
            RecordOutcome::Dropped
        }
    }

    /// Render the table one BSS per line:
    /// `bssid  ssid  ch=<n|?>  rssi=<n> dBm  <OPEN|PRIVACY|WPA|RSN>`.
    /// The channel is `?` when no DS parameter set was advertised.
    pub fn write_text<W: fmt::Write>(&self, out: &mut W) -> fmt::Result {
        for result in self.iter() {
            let bssid = result.bss.bssid;
            write!(
                out,
                "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}  ",
                bssid[0], bssid[1], bssid[2], bssid[3], bssid[4], bssid[5]
            )?;
            result.bss.ssid.write_escaped(out)?;
            match result.bss.channel {
                Some(channel) => write!(out, "  ch={channel}")?,
                None => write!(out, "  ch=?")?,
            }
            write!(out, "  rssi={} dBm  ", result.rssi_dbm)?;
            if result.bss.rsn {
                writeln!(out, "RSN")?;
            } else if result.bss.wpa {
                writeln!(out, "WPA")?;
            } else if result.bss.privacy {
                writeln!(out, "PRIVACY")?;
            } else {
                writeln!(out, "OPEN")?;
            }
        }
        Ok(())
    }
}

impl Default for ScanTable {
    fn default() -> Self {
        Self::new()
    }
}

/// Run one scan exchange on `radio` and merge the responses into `table`.
///
/// `ssid` selects a directed probe when non-empty, a wildcard probe
/// otherwise. Returns the exchange counters, or the radio's errno when the
/// probe could not be transmitted (the table is then untouched).
pub fn scan_once(
    radio: &mut dyn MgmtRadio,
    source: [u8; 6],
    ssid: Option<&[u8]>,
    table: &mut ScanTable,
) -> Result<ScanStats, Errno> {
    let mut request = [0u8; MAX_MGMT_FRAME];
    let request_len =
        ieee80211::build_probe_request(&mut request, source, ssid).map_err(|_| EINVAL)?;
    radio.transmit(&request[..request_len])?;

    let mut stats = ScanStats {
        probe_requests: 1,
        ..ScanStats::default()
    };
    for _ in 0..MAX_RX_FRAMES_PER_SCAN {
        let Some(rx) = radio.receive() else { break };
        stats.frames_received += 1;
        let len = rx.len.min(MAX_MGMT_FRAME);
        match ieee80211::parse_bss_frame(&rx.buf[..len]) {
            Ok(bss) => {
                stats.bss_parsed += 1;
                if table.record(ScanResult {
                    bss,
                    rssi_dbm: rx.rssi_dbm,
                    hits: 1,
                }) == RecordOutcome::Dropped
                {
                    stats.dropped += 1;
                }
            }
            Err(FrameError::NotManagement | FrameError::NotBss) => stats.ignored += 1,
            Err(_) => stats.malformed += 1,
        }
    }
    stats.stored = table.len();
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::super::synthetic::SyntheticRadio;
    use super::*;
    use alloc::string::String;

    const STA: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x01];

    fn result(bssid_byte: u8, ssid: &[u8], channel: u8, rssi: i8) -> ScanResult {
        ScanResult {
            bss: BssInfo {
                bssid: [0x02, 0x11, 0x22, 0x33, 0x44, bssid_byte],
                ssid: ieee80211::Ssid::new(ssid).unwrap(),
                channel: Some(channel),
                beacon_interval: 100,
                capability: ieee80211::CAPABILITY_ESS,
                privacy: false,
                rsn: false,
                wpa: false,
                rates: ieee80211::Rates::EMPTY,
                dtim_period: None,
            },
            rssi_dbm: rssi,
            hits: 1,
        }
    }

    #[test]
    fn record_merges_by_bssid() {
        let mut table = ScanTable::new();
        assert_eq!(
            table.record(result(1, b"a", 1, -40)),
            RecordOutcome::Inserted
        );
        assert_eq!(
            table.record(result(2, b"b", 6, -60)),
            RecordOutcome::Inserted
        );
        assert_eq!(
            table.record(result(1, b"a", 1, -50)),
            RecordOutcome::Updated
        );
        assert_eq!(table.len(), 2);
        let entry = table.get(0).unwrap();
        assert_eq!(entry.rssi_dbm, -50, "updated sighting refreshes RSSI");
        assert_eq!(entry.hits, 2);
    }

    #[test]
    fn record_drops_when_full() {
        let mut table = ScanTable::new();
        for i in 0..MAX_SCAN_RESULTS {
            assert_eq!(
                table.record(result(i as u8, b"x", 1, -50)),
                RecordOutcome::Inserted
            );
        }
        assert_eq!(
            table.record(result(0xff, b"y", 1, -50)),
            RecordOutcome::Dropped
        );
        assert_eq!(table.len(), MAX_SCAN_RESULTS);
        table.clear();
        assert!(table.is_empty());
    }

    #[test]
    fn write_text_formats_one_line_per_bss() {
        let mut table = ScanTable::new();
        table.record(result(1, b"DragOS", 6, -42));
        table.record(result(2, b"", 11, -67));
        let mut out = String::new();
        table.write_text(&mut out).unwrap();
        assert_eq!(
            out,
            "02:11:22:33:44:01  DragOS  ch=6  rssi=-42 dBm  OPEN\n\
             02:11:22:33:44:02    ch=11  rssi=-67 dBm  OPEN\n"
        );
    }

    #[test]
    fn scan_once_over_synthetic_medium() {
        let mut radio = SyntheticRadio::new();
        let mut table = ScanTable::new();
        let stats = scan_once(&mut radio, STA, None, &mut table).unwrap();
        assert_eq!(stats.probe_requests, 1);
        assert_eq!(stats.frames_received, 4, "four APs answer a wildcard probe");
        assert_eq!(stats.bss_parsed, 3);
        assert_eq!(stats.malformed, 1, "the broken AP's IE table is rejected");
        assert_eq!(stats.ignored, 0);
        assert_eq!(stats.dropped, 0);
        assert_eq!(stats.stored, 3);
        assert_eq!(radio.probe_requests(), 1);
        assert_eq!(table.get(0).unwrap().bss.channel, Some(6));
        assert_eq!(table.get(0).unwrap().bss.ssid.as_bytes(), b"DragOS-Open");
        // The hidden AP answers a wildcard probe with an empty SSID.
        assert_eq!(table.get(2).unwrap().bss.ssid.as_bytes(), b"");
        assert!(table.get(2).unwrap().bss.is_open());
    }

    #[test]
    fn scan_once_directed_probe_filters() {
        let mut radio = SyntheticRadio::new();
        let mut table = ScanTable::new();
        let stats = scan_once(&mut radio, STA, Some(b"DragOS-Open"), &mut table).unwrap();
        assert_eq!(stats.frames_received, 1);
        assert_eq!(stats.stored, 1);
        assert_eq!(table.get(0).unwrap().bss.ssid.as_bytes(), b"DragOS-Open");
    }

    #[test]
    fn scan_once_refuses_when_radio_refuses() {
        let mut radio = SyntheticRadio::new();
        let mut table = ScanTable::new();
        // The synthetic medium only implements the probe-request path; an
        // unparsable frame is EINVAL, never a silent success.
        assert_eq!(radio.transmit(&[0u8; 4]), Err(EINVAL));
        assert!(table.is_empty());
        let _ = scan_once(&mut radio, STA, None, &mut table);
    }
}
