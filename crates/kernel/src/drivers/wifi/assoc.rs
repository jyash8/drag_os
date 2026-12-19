//! 802.11 association engine: open-system authentication then association
//! over the same [`MgmtRadio`] a scan uses.
//!
//! The engine is radio-agnostic: [`super::synthetic`] is the test double used
//! in harness boots, and a real driver's management-frame path would
//! implement the same trait once the firmware transport exists.
//!
//! The exchange is the two-step join every infrastructure station performs:
//!
//! 1. authentication: open system, algorithm 0, transaction sequence
//!    1 (request) answered by sequence 2 with a status code,
//! 2. association: the SSID and rate set go out, the AP answers with its
//!    capability word, a status code and (on success) an association id.
//!
//! Both steps are bounded drains: a radio that never stops producing frames
//! cannot wedge the exchange, and an AP that never answers is a timeout, not
//! a hang.

use super::ieee80211::{self, BssInfo, FrameError, MAX_MGMT_FRAME};
use super::scan::MgmtRadio;
use crate::errno::{EACCES, EINVAL, ETIMEDOUT, Errno};

/// Frames one step drains at most while waiting for its response.
pub const MAX_RX_FRAMES_PER_STEP: usize = 16;

/// Why an association exchange failed. Each variant is a distinct caller
/// decision; [`AssocError::errno`] is the userspace-visible mapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AssocError {
    /// The radio refused a frame (the underlying errno is kept).
    Radio(Errno),
    /// A frame could not be built (SSID too long, buffer too small, ...).
    Frame(FrameError),
    /// The AP did not answer an expected step within the drain bound.
    NoResponse,
    /// The AP answered with a non-zero status code (802.11 Table 9-92).
    Refused(u16),
}

impl AssocError {
    /// The errno an interface call reports for this failure.
    pub fn errno(&self) -> Errno {
        match self {
            AssocError::Radio(e) => *e,
            AssocError::Frame(_) => EINVAL,
            AssocError::NoResponse => ETIMEDOUT,
            AssocError::Refused(_) => EACCES,
        }
    }
}

/// Result of one completed exchange.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AssocOutcome {
    /// Association id assigned by the AP (the two high bits are set).
    pub aid: u16,
    /// Capability information from the association response.
    pub capability: u16,
    /// Frames drained across both steps.
    pub frames_received: u32,
}

/// Run open-system authentication followed by association with `bss` on
/// `radio`.
///
/// Frames that do not belong to the step (other subtypes, other addresses,
/// unparsable bytes) are skipped, not fatal; only the AP's status code, a
/// radio refusal or a missing answer fail the exchange.
pub fn associate_once(
    radio: &mut dyn MgmtRadio,
    source: [u8; 6],
    bss: &BssInfo,
) -> Result<AssocOutcome, AssocError> {
    let mut frames_received = 0u32;
    let mut buf = [0u8; MAX_MGMT_FRAME];

    // Step 1: open-system authentication.
    let len =
        ieee80211::build_auth_request(&mut buf, source, bss.bssid).map_err(AssocError::Frame)?;
    radio.transmit(&buf[..len]).map_err(AssocError::Radio)?;
    let auth = drain_for(radio, &mut frames_received, |frame| {
        let header = ieee80211::parse_mgmt_header(frame).ok()?;
        if ieee80211::frame_subtype(header.fc) != ieee80211::SUBTYPE_AUTH
            || header.addr1 != source
            || header.addr2 != bss.bssid
        {
            return None;
        }
        let body = ieee80211::parse_auth(frame).ok()?;
        if body.sequence != ieee80211::AUTH_SEQ_RESPONSE {
            return None;
        }
        Some(body)
    })
    .ok_or(AssocError::NoResponse)?;
    if auth.status != ieee80211::STATUS_SUCCESS {
        return Err(AssocError::Refused(auth.status));
    }

    // Step 2: association.
    let len = ieee80211::build_assoc_request(
        &mut buf,
        source,
        bss.bssid,
        bss.ssid.as_bytes(),
        ieee80211::CAPABILITY_ESS,
    )
    .map_err(AssocError::Frame)?;
    radio.transmit(&buf[..len]).map_err(AssocError::Radio)?;
    let assoc = drain_for(radio, &mut frames_received, |frame| {
        let header = ieee80211::parse_mgmt_header(frame).ok()?;
        if ieee80211::frame_subtype(header.fc) != ieee80211::SUBTYPE_ASSOC_RESP
            || header.addr1 != source
            || header.addr2 != bss.bssid
        {
            return None;
        }
        ieee80211::parse_assoc_response(frame).ok()
    })
    .ok_or(AssocError::NoResponse)?;
    if assoc.status != ieee80211::STATUS_SUCCESS {
        return Err(AssocError::Refused(assoc.status));
    }

    Ok(AssocOutcome {
        aid: assoc.aid,
        capability: assoc.capability,
        frames_received,
    })
}

/// Drain at most [`MAX_RX_FRAMES_PER_STEP`] frames, returning the first one
/// `want` accepts. Frames `want` rejects are skipped, not fatal.
fn drain_for<T>(
    radio: &mut dyn MgmtRadio,
    frames_received: &mut u32,
    mut want: impl FnMut(&[u8]) -> Option<T>,
) -> Option<T> {
    for _ in 0..MAX_RX_FRAMES_PER_STEP {
        let rx = radio.receive()?;
        *frames_received += 1;
        let len = rx.len.min(MAX_MGMT_FRAME);
        if let Some(found) = want(&rx.buf[..len]) {
            return Some(found);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::super::scan::{ScanTable, scan_once};
    use super::super::synthetic::SyntheticRadio;
    use super::*;
    use crate::errno::EOPNOTSUPP;

    const STA: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x01];

    /// Scan for `ssid` on a fresh medium and return the radio plus the
    /// stored BSS, keeping the scan's pending queue drained.
    fn scanned(ssid: &[u8]) -> (SyntheticRadio, BssInfo) {
        let mut radio = SyntheticRadio::new();
        let mut table = ScanTable::new();
        scan_once(&mut radio, STA, Some(ssid), &mut table).unwrap();
        let bss = table
            .iter()
            .find(|result| result.bss.ssid.as_bytes() == ssid)
            .expect("AP answered the directed probe")
            .bss;
        (radio, bss)
    }

    fn unknown_bss() -> BssInfo {
        BssInfo {
            bssid: [0x02, 0xaa, 0x00, 0x00, 0x00, 0xff],
            ssid: ieee80211::Ssid::EMPTY,
            channel: None,
            beacon_interval: 100,
            capability: ieee80211::CAPABILITY_ESS,
            privacy: false,
            rsn: false,
            wpa: false,
            rates: ieee80211::Rates::EMPTY,
            dtim_period: None,
        }
    }

    #[test]
    fn associates_with_the_open_ap() {
        let (mut radio, bss) = scanned(b"DragOS-Open");
        let outcome = associate_once(&mut radio, STA, &bss).unwrap();
        assert_eq!(
            outcome.aid & 0xc000,
            0xc000,
            "the two high AID bits are set on success"
        );
        assert_ne!(outcome.aid & 0x3fff, 0);
        assert_eq!(
            outcome.capability & ieee80211::CAPABILITY_ESS,
            ieee80211::CAPABILITY_ESS
        );
        assert!(outcome.frames_received >= 2, "auth + assoc responses");
    }

    #[test]
    fn rsn_ap_refuses_the_association() {
        let (mut radio, bss) = scanned(b"DragOS-Secure");
        assert!(bss.privacy && bss.rsn);
        let err = associate_once(&mut radio, STA, &bss).unwrap_err();
        assert_eq!(err, AssocError::Refused(ieee80211::STATUS_INVALID_IE));
        assert_eq!(err.errno(), EACCES);
    }

    #[test]
    fn unknown_bssid_is_a_timeout() {
        let mut radio = SyntheticRadio::new();
        let err = associate_once(&mut radio, STA, &unknown_bss()).unwrap_err();
        assert_eq!(err, AssocError::NoResponse);
        assert_eq!(err.errno(), ETIMEDOUT);
    }

    #[test]
    fn radio_refusal_is_propagated() {
        struct Refusing;
        impl MgmtRadio for Refusing {
            fn transmit(&mut self, _frame: &[u8]) -> Result<(), Errno> {
                Err(EOPNOTSUPP)
            }
            fn receive(&mut self) -> Option<super::super::scan::RxMgmt> {
                None
            }
        }
        let err = associate_once(&mut Refusing, STA, &unknown_bss()).unwrap_err();
        assert_eq!(err, AssocError::Radio(EOPNOTSUPP));
        assert_eq!(err.errno(), EOPNOTSUPP);
    }
}
