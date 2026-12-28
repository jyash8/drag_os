//! USB Mass Storage (MSC) — SCSI transparent command set over CBW/CSW.
//!
//! Boot-time enumeration probe (INQUIRY / TEST UNIT READY / READ
//! CAPACITY(10), then a LUN scan) + one registered `MscBlock` per attached
//! LUN, exposed to userspace as `/dev/sd<a>` (see fs::vfs::UsbBlockDevice).
//! Transfers are synchronous polls under the XHCI lock, mirroring
//! `ctrl_xfer`. The registry lock order is MSC_BLOCKS -> XHCI; probe-time
//! registration copies params out of the XHCI lock scope first
//! (`xhci::take_msc_params`), so the inverted order is never taken.
//!
//! Multi-LUN: a BOT device may expose several logical units behind one
//! interface (one pair of bulk pipes). LUN 0 is probed at attach; further
//! LUNs are scanned at registration time (`scan_extra_luns`, where the
//! interface number is known) and one `MscBlock` is registered per LUN.
//! `MSC_BLOCKS` is held for a whole command, so LUNs sharing a pipe pair
//! can never interleave a CBW/CSW exchange.
//!
//! Commands are READ(10)/WRITE(10) while the whole range fits the 32-bit
//! LBA space; READ(16)/WRITE(16) is used once `lba + count` leaves it or
//! the device reported more than 2^32 blocks (READ CAPACITY(16) after a
//! saturated READ CAPACITY(10)). Sector sizes 512, 2048 and 4096 are
//! accepted; the per-command chunk is byte-based (one xHCI TRB, 64 KiB).
//!
//! Protocol: USB Mass Storage Class Bulk-Only Transport (BOT) 1.0 — every
//! command is a 31-byte CBW OUT, an optional data stage, and a 13-byte CSW
//! IN. A CSW with non-zero status gets a REQUEST SENSE so the trace names
//! the device-side reason instead of just "csw status". A failed exchange
//! (transport error, bad/short CSW, phase error) runs BOT §5.3.4 reset
//! recovery once before the single retry: Bulk-Only Mass Storage Reset
//! (class request, wIndex = interface) + CLEAR_FEATURE(ENDPOINT_HALT) on
//! both bulk pipes + host-side ring rewind.

use alloc::vec::Vec;

use crate::sync::spinlock::SpinLock;
use crate::drivers::block::BlockDevice;

use super::xhci::{self, MscParams, Xhci};

// BOT §5.1/§5.2 signatures: the on-wire bytes are "USBC"/"USBS", which read
// back as these u32 values little-endian (same constants as Linux
// US_BULK_CB_SIGN/US_BULK_CS_SIGN).
const CBW_SIG: u32 = 0x4342_5355; // dCBWSignature 0x43425355
const CSW_SIG: u32 = 0x5342_5355; // dCSWSignature 0x53425355

const CBW_LEN: usize = 31;
const CSW_LEN: usize = 13;

// BOT §5.2 dCSWStatus values.
const CSW_PASSED: u8 = 0;
const CSW_FAILED: u8 = 1;
const CSW_PHASE_ERROR: u8 = 2;

// SCSI opcodes (SPC-4 / SBC-3) used on this path.
const SCSI_TEST_UNIT_READY: u8 = 0x00;
const SCSI_REQUEST_SENSE: u8 = 0x03;
const SCSI_INQUIRY: u8 = 0x12;
const SCSI_READ_CAPACITY10: u8 = 0x25;
const SCSI_READ10: u8 = 0x28;
const SCSI_WRITE10: u8 = 0x2A;
const SCSI_SYNC_CACHE10: u8 = 0x35;
const SCSI_READ16: u8 = 0x88;
const SCSI_WRITE16: u8 = 0x8A;
/// READ CAPACITY(16) is a SERVICE ACTION IN(16) command: opcode 0x9E with
/// service action 0x10 in the low 5 bits of CDB byte 1 (SBC-3 §5.15).
const SCSI_READ_CAPACITY16: u8 = 0x9E;
const READ_CAPACITY16_SA: u8 = 0x10;

/// Highest LUN a BOT CBW can address (bCBWLUN is 4 bits, BOT §5.1).
const MAX_LUN: u8 = 15;

/// Largest data stage for one command: the xHCI NORMAL TRB 17-bit length
/// field caps a single `bulk_xfer` at 64 KiB (`BULK_MAX_TRB_BYTES`,
/// xhci.rs), and the driver issues one TRB per phase. The per-command
/// sector count is this divided by the sector size, so it stays 128 for
/// 512-byte sectors (the old fixed value) and drops to 32/16 for
/// 2048/4096-byte sectors.
const MAX_CMD_BYTES: usize = 65_536;

/// READ(10)/WRITE(10) address at most 2^32 sectors: a 32-bit LBA plus a
/// 16-bit transfer count. A device whose capacity reaches this (READ
/// CAPACITY(10) saturates at 0xFFFFFFFF) or a request that crosses it is
/// serviced with READ(16)/WRITE(16) instead.
const READ10_MAX_SECTORS: u64 = 1 << 32;

/// Sense data is 18 bytes for the fixed-format response (SPC-4 §4.5.3).
const SENSE_LEN: usize = 18;

/// Build a 31-byte Command Block Wrapper (BOT §5.1). `None` for a CDB
/// outside 1..=16 bytes (bCBWCBLength is 4 bits and the CB field is 16).
fn build_cbw(tag: u32, lun: u8, cdb: &[u8], data_in: bool, data_len: usize) -> Option<[u8; CBW_LEN]> {
    if cdb.is_empty() || cdb.len() > 16 {
        return None;
    }
    let mut cbw = [0u8; CBW_LEN];
    cbw[0..4].copy_from_slice(&CBW_SIG.to_le_bytes());
    cbw[4..8].copy_from_slice(&tag.to_le_bytes());
    cbw[8..12].copy_from_slice(&(data_len as u32).to_le_bytes());
    cbw[12] = if data_in { 0x80 } else { 0x00 }; // bmCBWFlags bit 7 = IN
    cbw[13] = lun & 0x0F; // bCBWLUN
    cbw[14] = cdb.len() as u8; // bCBWCBLength
    cbw[15..15 + cdb.len()].copy_from_slice(cdb);
    Some(cbw)
}

/// Parsed Command Status Wrapper (BOT §5.2).
struct Csw {
    tag: u32,
    residue: u32,
    status: u8,
}

/// Parse a 13-byte CSW. `None` means the signature did not match: the
/// device is out of sync and the caller must reset the bulk pipes rather
/// than trust any field.
fn parse_csw(raw: &[u8; CSW_LEN]) -> Option<Csw> {
    let sig = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
    if sig != CSW_SIG {
        return None;
    }
    Some(Csw {
        tag: u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]),
        residue: u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]),
        status: raw[12],
    })
}

/// One CBW -> optional data -> CSW exchange over a caller-supplied bulk
/// transport. `out_dci` carries the CBW (and data-out), `in_dci` the CSW
/// (and data-in). Returns the data bytes transferred; a CSW with non-zero
/// status is an error so the caller can fetch sense data.
fn scsi_exchange(
    tag: u32,
    lun: u8,
    cdb: &[u8],
    data_in: bool,
    data: &mut [u8],
    out_dci: u32,
    in_dci: u32,
    bulk: &mut dyn FnMut(u32, bool, &mut [u8]) -> Result<usize, &'static str>,
) -> Result<usize, &'static str> {
    let mut cbw = build_cbw(tag, lun, cdb, data_in, data.len()).ok_or("cdb length")?;
    bulk(out_dci, false, &mut cbw).map_err(|_| "cbw out")?;

    let mut got = 0usize;
    let mut data_err: Option<&'static str> = None;
    if !data.is_empty() {
        match bulk(if data_in { in_dci } else { out_dci }, data_in, data) {
            Ok(n) => got = n,
            // The CSW is still read below: the device may report the real
            // reason (and the pipe state) even when the data stage failed.
            Err(e) => data_err = Some(e),
        }
    }

    let mut raw = [0u8; CSW_LEN];
    let csw_got = bulk(in_dci, true, &mut raw).map_err(|_| "csw in")?;
    // A short CSW bulk-IN leaves stale bytes in `raw` that can parse as a
    // valid signature/tag: treat it as the device being out of sync.
    if csw_got != CSW_LEN {
        return Err("csw short");
    }
    let csw = parse_csw(&raw).ok_or("csw signature")?;
    if csw.tag != tag {
        return Err("csw tag");
    }
    if let Some(e) = data_err {
        return Err(e);
    }
    // A passed CSW can still carry a residue when the device moved less
    // than requested; trust the smaller of TRB and CSW accounting for IN,
    // and treat any residue on OUT as bytes the device never consumed.
    if !data.is_empty() {
        if data_in {
            let xfer = data.len().saturating_sub(csw.residue as usize);
            if got > xfer {
                got = xfer;
            }
        } else if csw.residue != 0 {
            return Err("csw residue on data-out");
        }
    }
    match csw.status {
        CSW_PASSED => Ok(got),
        CSW_FAILED => Err("csw status failed"),
        CSW_PHASE_ERROR => Err("csw phase error"),
        _ => Err("csw status invalid"),
    }
}

/// REQUEST SENSE after a failed CSW and log the decoded fixed-format sense
/// (SPC-4: response code, sense key, ASC/ASCQ). Best effort: a failed sense
/// transfer is logged as such, never escalated.
fn log_sense(
    tag: u32,
    lun: u8,
    out_dci: u32,
    in_dci: u32,
    bulk: &mut dyn FnMut(u32, bool, &mut [u8]) -> Result<usize, &'static str>,
) {
    let mut sense = [0u8; SENSE_LEN];
    let cdb = [SCSI_REQUEST_SENSE, 0, 0, 0, SENSE_LEN as u8, 0];
    // Bound the call first: the sense buffer is mutably borrowed by the
    // exchange and read only afterwards.
    let res = scsi_exchange(tag, lun, &cdb, true, &mut sense, out_dci, in_dci, bulk);
    match res {
        Ok(_) => crate::dprintln!(
            "[USB-MSC] sense response={:#x} key={:#x} asc={:#x} ascq={:#x}",
            sense[0] & 0x7F,
            sense[2] & 0x0F,
            sense[12],
            sense[13]
        ),
        Err(e) => crate::dprintln!("[USB-MSC] REQUEST SENSE failed: {}", e),
    }
}

/// BOT §5.3.4 reset recovery after a failed exchange (bad/short CSW,
/// phase error, stalled pipe): Bulk-Only Mass Storage Reset, then
/// CLEAR_FEATURE(ENDPOINT_HALT) on both bulk endpoints, then rewind the
/// host-side rings. Each xhci call takes the XHCI lock and drops it, so this
/// preserves the registry lock order MSC_BLOCKS (caller) -> XHCI; XHCI is
/// never held across the next step, and never held while MSC_BLOCKS is
/// taken here (this function takes no registry lock).
fn bot_reset(slot: u8, iface: u8, in_dci: u32, out_dci: u32) {
    // wIndex for an endpoint-addressed standard request is the endpoint
    // address, not the DCI: DCI = 2 * endpoint number + direction bit
    // (1 = IN), so invert that.
    let in_addr = ((in_dci >> 1) as u8) | 0x80;
    let out_addr = (out_dci >> 1) as u8;

    // bmRequestType 0x21 = class, interface recipient, host-to-device.
    // bRequest 0xFF = Bulk-Only Mass Storage Reset (BOT §3.1).
    if !xhci::ctrl_xfer_sync(slot, 0x21, 0xFF, 0, iface as u16, 0, &mut []) {
        crate::dprintln!("[USB-MSC] slot {}: BOT bulk-only reset failed", slot);
    }
    // bmRequestType 0x02 = standard, endpoint recipient, host-to-device;
    // bRequest 0x01 = CLEAR_FEATURE; wValue 0 = ENDPOINT_HALT (USB 2.0 §9.4).
    for addr in [in_addr, out_addr] {
        if !xhci::ctrl_xfer_sync(slot, 0x02, 0x01, 0, addr as u16, 0, &mut []) {
            crate::dprintln!(
                "[USB-MSC] slot {}: CLEAR_FEATURE(halt) ep {:#04x} failed",
                slot,
                addr
            );
        }
    }
    // Device-side pipes are unhalted; the host rings still point past the
    // stale TRBs of the failed transfer, so STOP + SET_DEQ each one.
    xhci::reset_ep_sync(slot, in_dci);
    xhci::reset_ep_sync(slot, out_dci);
}

/// One SCSI command on the enumeration path (`&mut Xhci`, XHCI lock already
/// held by the caller: init_controller's local controller).
fn probe_cmd(
    hc: &mut Xhci,
    slot: u8,
    in_dci: u32,
    out_dci: u32,
    lun: u8,
    tag: u32,
    cdb: &[u8],
    data_in: bool,
    data: &mut [u8],
) -> Result<usize, &'static str> {
    let mut bulk = |dci: u32, dir_in: bool, buf: &mut [u8]| hc.bulk_xfer(slot, dci, dir_in, buf);
    scsi_exchange(tag, lun, cdb, data_in, data, out_dci, in_dci, &mut bulk)
}

/// Sector sizes the block path accepts: 512 (USB sticks/disks), 2048
/// (optical media and 2Kn devices) and 4096 (4Kn disks). Anything else is
/// rejected at probe with a log line rather than silently mis-addressed.
fn sector_size_supported(size: u32) -> bool {
    matches!(size, 512 | 2048 | 4096)
}

/// READ CAPACITY(10) on `lun`, upgraded to READ CAPACITY(16) when the
/// 10-byte response saturates at last_lba = 0xFFFFFFFF (SBC-3: the value is
/// a sentinel meaning ">= 2 TiB, use the 16-byte command"; on a CD it means
/// "read the full medium"). The 16-byte response carries a 64-bit last LBA
/// and the block length, so a > 2 TiB device gets its real capacity instead
/// of the old 2 TiB clamp. If READ CAPACITY(16) fails the clamp is kept (the
/// device is still usable in the READ(10) space). `bulk` is the caller's
/// transport (probe: under XHCI; registration: `bulk_xfer_sync`). Returns
/// (capacity in sectors, logical block size), or None on failure.
fn read_capacity(
    slot: u8,
    lun: u8,
    out_dci: u32,
    in_dci: u32,
    next_tag: &mut dyn FnMut() -> u32,
    bulk: &mut dyn FnMut(u32, bool, &mut [u8]) -> Result<usize, &'static str>,
) -> Option<(u64, u32)> {
    // READ CAPACITY(10) — full 10-byte CDB; 8-byte response (last LBA +
    // block length).
    let mut cap = [0u8; 8];
    let cap_cdb = [SCSI_READ_CAPACITY10, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    match scsi_exchange(next_tag(), lun, &cap_cdb, true, &mut cap, out_dci, in_dci, &mut *bulk) {
        Ok(n) if n == cap.len() => {}
        Ok(n) => {
            crate::dprintln!(
                "[USB-MSC] slot {} lun {}: READ CAPACITY(10) short data {}/8",
                slot,
                lun,
                n
            );
            return None;
        }
        Err(e) => {
            crate::dprintln!(
                "[USB-MSC] slot {} lun {}: READ CAPACITY(10) failed: {}",
                slot,
                lun,
                e
            );
            return None;
        }
    }
    let last_lba = u32::from_be_bytes([cap[0], cap[1], cap[2], cap[3]]) as u64;
    let mut sector_size = u32::from_be_bytes([cap[4], cap[5], cap[6], cap[7]]);
    let capacity;
    if last_lba == u32::MAX as u64 {
        // SERVICE ACTION IN(16): READ CAPACITY(16), 32-byte response
        // (8-byte last LBA, 4-byte block length, ...).
        let mut cap16 = [0u8; 32];
        let mut cdb16 = [0u8; 16];
        cdb16[0] = SCSI_READ_CAPACITY16;
        cdb16[1] = READ_CAPACITY16_SA;
        cdb16[10..14].copy_from_slice(&(cap16.len() as u32).to_be_bytes());
        match scsi_exchange(next_tag(), lun, &cdb16, true, &mut cap16, out_dci, in_dci, &mut *bulk) {
            Ok(n) if n == cap16.len() => {
                let last = u64::from_be_bytes([
                    cap16[0], cap16[1], cap16[2], cap16[3], cap16[4], cap16[5], cap16[6],
                    cap16[7],
                ]);
                sector_size =
                    u32::from_be_bytes([cap16[8], cap16[9], cap16[10], cap16[11]]);
                match last.checked_add(1) {
                    Some(c) => capacity = c,
                    None => {
                        crate::dprintln!(
                            "[USB-MSC] slot {} lun {}: READ CAPACITY(16) last LBA overflow",
                            slot,
                            lun
                        );
                        return None;
                    }
                }
            }
            Ok(n) => {
                crate::dprintln!(
                    "[USB-MSC] slot {} lun {}: READ CAPACITY(16) short data {}/32; clamping to {} sectors",
                    slot,
                    lun,
                    n,
                    READ10_MAX_SECTORS
                );
                capacity = READ10_MAX_SECTORS;
            }
            Err(e) => {
                crate::dprintln!(
                    "[USB-MSC] slot {} lun {}: READ CAPACITY(16) failed: {}; clamping to {} sectors",
                    slot,
                    lun,
                    e,
                    READ10_MAX_SECTORS
                );
                capacity = READ10_MAX_SECTORS;
            }
        }
    } else {
        capacity = last_lba + 1;
    }
    // Defensive: capacity 0 would silently turn every read/write into a
    // no-op (or, with the range check, reject everything).
    if capacity == 0 {
        crate::dprintln!(
            "[USB-MSC] slot {} lun {}: READ CAPACITY reported zero capacity",
            slot,
            lun
        );
        return None;
    }
    if !sector_size_supported(sector_size) {
        crate::dprintln!(
            "[USB-MSC] slot {} lun {}: unsupported sector size {} (512/2048/4096 only)",
            slot,
            lun,
            sector_size
        );
        return None;
    }
    Some((capacity, sector_size))
}

/// Enumeration probe on LUN 0: INQUIRY (log-only), TEST UNIT READY (bounded
/// retries, REQUEST SENSE on failure), READ CAPACITY(10)/(16). Further LUNs
/// are scanned at registration time (`scan_extra_luns`, where the interface
/// number is known); this returns the LUN 0 params for xhci's (single-param)
/// `MscParams` path.
pub fn probe(hc: &mut Xhci, slot: u8, in_dci: u32, out_dci: u32) -> Option<MscParams> {
    let mut tag: u32 = 1;
    let mut next_tag = || {
        let t = tag;
        tag = tag.wrapping_add(1);
        t
    };

    // INQUIRY (36 bytes) on LUN 0 — failure tolerated, identity is log-only.
    let mut inq = [0u8; 36];
    let inq_cdb = [SCSI_INQUIRY, 0, 0, 0, inq.len() as u8, 0];
    let inq_res = probe_cmd(hc, slot, in_dci, out_dci, 0, next_tag(), &inq_cdb, true, &mut inq);
    match inq_res {
        Ok(_) => crate::dprintln!(
            "[USB-MSC] slot {} inquiry: type={:#x} vendor={:?} product={:?}",
            slot,
            inq[0],
            core::str::from_utf8(&inq[8..16]).unwrap_or("?"),
            core::str::from_utf8(&inq[16..32]).unwrap_or("?")
        ),
        Err(e) => crate::dprintln!("[USB-MSC] slot {}: INQUIRY failed: {}", slot, e),
    }

    // TEST UNIT READY on LUN 0 with bounded retries: a freshly attached
    // device may answer "unit attention / becoming ready" once. Each
    // failure fetches sense so the log names the device-side state.
    let tur = [SCSI_TEST_UNIT_READY, 0, 0, 0, 0, 0];
    let mut ready = false;
    for attempt in 0..3 {
        let tur_res = probe_cmd(hc, slot, in_dci, out_dci, 0, next_tag(), &tur, false, &mut []);
        match tur_res {
            Ok(_) => {
                ready = true;
                break;
            }
            Err(e) => {
                crate::dprintln!(
                    "[USB-MSC] slot {}: TEST UNIT READY attempt {} failed: {}",
                    slot,
                    attempt + 1,
                    e
                );
                let sense_tag = next_tag();
                let mut bulk =
                    |dci: u32, dir_in: bool, buf: &mut [u8]| hc.bulk_xfer(slot, dci, dir_in, buf);
                log_sense(sense_tag, 0, out_dci, in_dci, &mut bulk);
            }
        }
    }
    if !ready {
        crate::dprintln!("[USB-MSC] slot {}: device never became ready", slot);
        return None;
    }

    let (capacity, sector_size) = {
        let mut bulk = |dci: u32, dir_in: bool, buf: &mut [u8]| hc.bulk_xfer(slot, dci, dir_in, buf);
        read_capacity(slot, 0, out_dci, in_dci, &mut next_tag, &mut bulk)?
    };
    crate::dprintln!(
        "[USB-MSC] slot {} lun 0: TUR ok cap={} sectors x {}B",
        slot,
        capacity,
        sector_size
    );

    Some(MscParams {
        // attach_msc (xhci.rs) knows the interface from the config
        // descriptor and must overwrite this before storing the params;
        // BOT reset recovery's class request uses it as wIndex.
        iface: 0,
        in_dci,
        out_dci,
        capacity,
        sector_size,
    })
}

pub struct MscBlock {
    slot: u8,
    /// LUN this entry addresses (bCBWLUN). One `MscBlock` per LUN; all LUNs
    /// of a device share `slot`, `iface` and the two bulk pipes, and
    /// `MSC_BLOCKS` serializes whole commands so they never interleave.
    lun: u8,
    /// USB interface number of the mass-storage function (wIndex of the BOT
    /// reset class request). From `MscParams.iface`.
    iface: u8,
    in_dci: u32,
    out_dci: u32,
    capacity: u64, // sectors
    sector_size: u32,
    tag: u32,
    /// Tombstone set when the device is detached. The entry keeps its index
    /// so open fds keep a stable identity, but every access fails cleanly.
    dead: bool,
}

impl MscBlock {
    /// Validate a whole READ/WRITE request (`sector` + `count` is the
    /// exclusive end LBA) before any command is issued. A request that runs
    /// past the end of the device is rejected up front: otherwise a probe
    /// reading past EOF either gets a partial transfer followed by a
    /// device-side error, or stale buffer bytes that look like success.
    fn check_range(&self, sector: u64, count: u64) -> Result<(), &'static str> {
        let end = sector.checked_add(count).ok_or("lba range overflow")?;
        if end > self.capacity {
            return Err("beyond device capacity");
        }
        Ok(())
    }

    /// Build the READ/WRITE CDB for one chunk. READ(10)/WRITE(10) while the
    /// chunk stays inside the 32-bit LBA space and the device fits it;
    /// READ(16)/WRITE(16) (8-byte LBA at CDB 2..10, 2-byte count at 10..12)
    /// once `lba + count` crosses 2^32 or the device reported more than
    /// 2^32 blocks. Returns the CDB and its used length (10 or 16).
    fn rw_cdb(&self, op10: u8, op16: u8, lba: u64, count: u16) -> ([u8; 16], usize) {
        let use16 = self.capacity > READ10_MAX_SECTORS
            || lba.saturating_add(count as u64) > u32::MAX as u64;
        let mut cdb = [0u8; 16];
        if use16 {
            cdb[0] = op16;
            cdb[2..10].copy_from_slice(&lba.to_be_bytes());
            cdb[10..12].copy_from_slice(&count.to_be_bytes());
            (cdb, 16)
        } else {
            cdb[0] = op10;
            cdb[2..6].copy_from_slice(&(lba as u32).to_be_bytes());
            cdb[7..9].copy_from_slice(&count.to_be_bytes());
            (cdb, 10)
        }
    }

    /// Sectors per command for this device's sector size: one 64 KiB TRB.
    fn chunk_sectors(&self) -> usize {
        (MAX_CMD_BYTES / self.sector_size as usize).max(1)
    }

    /// One SCSI command via the lock-taking xHCI wrappers, with sense
    /// logging and a single BOT reset recovery + retry on any
    /// transport/CSW failure. Holds MSC_BLOCKS (caller) -> XHCI (per
    /// transfer); the recovery's control requests and ring rewinds each take
    /// and drop XHCI in turn, never the registry.
    fn scsi_locked(
        &mut self,
        cdb: &[u8],
        data_in: bool,
        data: &mut [u8],
    ) -> Result<usize, &'static str> {
        let slot = self.slot;
        let lun = self.lun;
        let iface = self.iface;
        let in_dci = self.in_dci;
        let out_dci = self.out_dci;
        let mut last_err = "scsi failed";
        for attempt in 0..2 {
            self.tag = self.tag.wrapping_add(1);
            let tag = self.tag;
            let attempt_res = {
                let mut bulk = |dci: u32, dir_in: bool, buf: &mut [u8]| {
                    xhci::bulk_xfer_sync(slot, dci, dir_in, buf)
                };
                scsi_exchange(tag, lun, cdb, data_in, data, out_dci, in_dci, &mut bulk).and_then(|got| {
                    // Runtime path only moves whole sectors: a short data
                    // phase under a good CSW is a transport error worth the
                    // reset+retry, not silent success with a garbage tail.
                    if !data.is_empty() && got != data.len() {
                        Err("short data")
                    } else {
                        Ok(got)
                    }
                })
            };
            match attempt_res {
                Ok(n) => return Ok(n),
                Err(e) => {
                    last_err = e;
                    crate::dprintln!(
                        "[USB-MSC] slot {} lun {} cmd {:#04x} attempt {} failed: {}",
                        slot,
                        lun,
                        cdb.first().copied().unwrap_or(0),
                        attempt + 1,
                        e
                    );
                    if e.starts_with("csw") {
                        let mut bulk = |dci: u32, dir_in: bool, buf: &mut [u8]| {
                            xhci::bulk_xfer_sync(slot, dci, dir_in, buf)
                        };
                        log_sense(tag, lun, out_dci, in_dci, &mut bulk);
                    }
                    if attempt == 0 {
                        // After a stall/phase error the device is out of
                        // sync and both pipes may be halted: full BOT reset
                        // recovery (class reset + clear halt + ring rewind)
                        // before the one retry.
                        bot_reset(slot, iface, in_dci, out_dci);
                    }
                }
            }
        }
        Err(last_err)
    }
}

impl BlockDevice for MscBlock {
    fn read_sector(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), &'static str> {
        self.read_sectors(sector, buf)
    }

    fn write_sector(&mut self, sector: u64, data: &[u8]) -> Result<(), &'static str> {
        self.write_sectors(sector, data)
    }

    fn read_sectors(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), &'static str> {
        let sec = self.sector_size as usize;
        if buf.len() % sec != 0 {
            return Err("buffer size not a multiple of sector size");
        }
        let count = (buf.len() / sec) as u64;
        if let Err(e) = self.check_range(sector, count) {
            crate::dprintln!(
                "[USB-MSC] slot {} lun {}: READ lba={} cnt={} cap={} rejected: {}",
                self.slot,
                self.lun,
                sector,
                count,
                self.capacity,
                e
            );
            return Err(e);
        }
        let max = self.chunk_sectors();
        let mut rem = buf.len() / sec;
        let mut lba = sector;
        let mut off = 0usize;
        while rem > 0 {
            let cnt = rem.min(max);
            let (cdb, cdb_len) = self.rw_cdb(SCSI_READ10, SCSI_READ16, lba, cnt as u16);
            self.scsi_locked(&cdb[..cdb_len], true, &mut buf[off..off + cnt * sec])?;
            lba += cnt as u64;
            off += cnt * sec;
            rem -= cnt;
        }
        Ok(())
    }

    fn write_sectors(&mut self, sector: u64, data: &[u8]) -> Result<(), &'static str> {
        let sec = self.sector_size as usize;
        if data.len() % sec != 0 {
            return Err("buffer size not a multiple of sector size");
        }
        let count = (data.len() / sec) as u64;
        // Range-check before the scratch allocation and before any command:
        // a past-EOF write must not issue a device command nor a cache flush.
        if let Err(e) = self.check_range(sector, count) {
            crate::dprintln!(
                "[USB-MSC] slot {} lun {}: WRITE lba={} cnt={} cap={} rejected: {}",
                self.slot,
                self.lun,
                sector,
                count,
                self.capacity,
                e
            );
            return Err(e);
        }
        // bulk_xfer takes &mut [u8]; bounce through a scratch buffer sized
        // for the largest chunk (one 64 KiB TRB).
        let mut scratch = alloc::vec![0u8; MAX_CMD_BYTES];
        let max = self.chunk_sectors();
        let mut rem = data.len() / sec;
        let mut lba = sector;
        let mut off = 0usize;
        while rem > 0 {
            let cnt = rem.min(max);
            let nbytes = cnt * sec;
            scratch[..nbytes].copy_from_slice(&data[off..off + nbytes]);
            let (cdb, cdb_len) = self.rw_cdb(SCSI_WRITE10, SCSI_WRITE16, lba, cnt as u16);
            self.scsi_locked(&cdb[..cdb_len], false, &mut scratch[..nbytes])?;
            lba += cnt as u64;
            off += nbytes;
            rem -= cnt;
        }
        // Push host-cached writes to the medium: BOT has no other barrier,
        // so unplug or close would otherwise drop them. Zeroed LBA/count
        // means the whole device (SBC-3).
        let flush = [SCSI_SYNC_CACHE10, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        self.scsi_locked(&flush, false, &mut [])?;
        Ok(())
    }

    fn capacity(&self) -> u64 {
        self.capacity
    }

    fn sector_size(&self) -> usize {
        self.sector_size as usize
    }
}

/// Registered MSC block devices, one entry per LUN, in registration order
/// (`/dev/sd<a>` index: LUNs of a device are registered consecutively, LUN 0
/// first). Callers hold this lock for a whole transfer; the lock order is
/// MSC_BLOCKS -> XHCI (registration copies params out of XHCI first).
pub static MSC_BLOCKS: SpinLock<Vec<MscBlock>> = SpinLock::new(Vec::new());

pub fn exists(index: usize) -> bool {
    MSC_BLOCKS.lock().get(index).map(|d| !d.dead).unwrap_or(false)
}

pub fn capacity_bytes(index: usize) -> usize {
    MSC_BLOCKS
        .lock()
        .get(index)
        .filter(|d| !d.dead)
        .map(|d| (d.capacity * d.sector_size as u64) as usize)
        .unwrap_or(0)
}

pub fn read_at(index: usize, offset: usize, buf: &mut [u8]) -> Result<usize, &'static str> {
    let mut devs = MSC_BLOCKS.lock();
    let dev = devs
        .get_mut(index)
        .filter(|d| !d.dead)
        .ok_or("no such sd device")?;
    let cap_bytes = (dev.capacity * dev.sector_size as u64) as usize;
    if offset >= cap_bytes {
        return Ok(0);
    }
    let want = buf.len().min(cap_bytes - offset);
    let sec = dev.sector_size as u64;
    let first_sector = (offset as u64) / sec;
    let in_sector = (offset as u64) % sec;
    if in_sector == 0 && want as u64 % sec == 0 {
        dev.read_sectors(first_sector, &mut buf[..want])?;
        return Ok(want);
    }
    // Sector-bounce path for unaligned head/tail.
    let mut done = 0usize;
    let mut bounce = alloc::vec![0u8; sec as usize];
    let mut sector = first_sector;
    let mut skip = in_sector as usize;
    while done < want {
        dev.read_sector(sector, &mut bounce)?;
        let avail = (sec as usize) - skip;
        let take = avail.min(want - done);
        buf[done..done + take].copy_from_slice(&bounce[skip..skip + take]);
        done += take;
        skip = 0;
        sector += 1;
    }
    Ok(want)
}

pub fn write_at(index: usize, offset: usize, buf: &[u8]) -> Result<usize, &'static str> {
    let mut devs = MSC_BLOCKS.lock();
    let dev = devs
        .get_mut(index)
        .filter(|d| !d.dead)
        .ok_or("no such sd device")?;
    let cap_bytes = (dev.capacity * dev.sector_size as u64) as usize;
    if offset >= cap_bytes {
        return Ok(0);
    }
    let want = buf.len().min(cap_bytes - offset);
    let sec = dev.sector_size as u64;
    let first_sector = (offset as u64) / sec;
    let in_sector = (offset as u64) % sec;
    if in_sector == 0 && want as u64 % sec == 0 {
        dev.write_sectors(first_sector, &buf[..want])?;
        return Ok(want);
    }
    // Read-modify-write the unaligned head/tail sectors.
    let mut bounce = alloc::vec![0u8; sec as usize];
    let mut sector = first_sector;
    let mut skip = in_sector as usize;
    let mut done = 0usize;
    while done < want {
        let avail = (sec as usize) - skip;
        let take = avail.min(want - done);
        if skip != 0 || take != sec as usize {
            dev.read_sector(sector, &mut bounce)?;
        }
        bounce[skip..skip + take].copy_from_slice(&buf[done..done + take]);
        dev.write_sector(sector, &bounce)?;
        done += take;
        skip = 0;
        sector += 1;
    }
    Ok(want)
}

/// Tombstone matching registry entries. The entry identity is (slot, LUN);
/// `only_lun` restricts the match to one LUN, `None` covers every LUN of the
/// slot (whole-device detach). Entries are never removed: open fds hold the
/// index and compacting the Vec would alias a future device onto them.
fn tombstone_locked(devs: &mut [MscBlock], slot: u8, only_lun: Option<u8>) -> Vec<usize> {
    let mut removed = Vec::new();
    for (i, d) in devs.iter_mut().enumerate() {
        if d.slot == slot && !d.dead && only_lun.map(|l| l == d.lun).unwrap_or(true) {
            d.dead = true;
            removed.push(i);
            crate::dprintln!(
                "[USB-MSC] unregistered /dev/sd{} slot={} lun={} (disconnected)",
                (b'a' + i as u8) as char,
                slot,
                d.lun
            );
        }
    }
    removed
}

/// Tombstone one LUN of a device (targeted detach). Returns whether a live
/// entry matched. Called with no locks held.
pub fn unregister_lun(slot: u8, lun: u8) -> bool {
    let removed = {
        let mut devs = MSC_BLOCKS.lock();
        let before = devs.iter().filter(|d| d.slot == slot && d.lun == lun && !d.dead).count();
        let removed = tombstone_locked(&mut devs, slot, Some(lun));
        if before == 0 { return false; }
        removed
    };
    for idx in removed {
        crate::drivers::block::remove_usb_disk(idx);
    }
    true
}

/// Tombstone every registry entry of a detached slot (all its LUNs).
/// Called from `service_hotplug` AFTER the XHCI guard is dropped: the lock
/// order is MSC_BLOCKS -> XHCI, so XHCI must never be held here.
pub fn unregister_slot(slot: u8) {
    let removed = {
        let mut devs = MSC_BLOCKS.lock();
        tombstone_locked(&mut devs, slot, None)
    };
    for idx in removed {
        crate::drivers::block::remove_usb_disk(idx);
    }
}

/// Probe LUNs 1.. beyond LUN 0 of a freshly enumerated mass-storage device
/// and collect (LUN, capacity sectors, sector size) per ready LUN.
///
/// Runs in registration context: process context with NO locks held. Each
/// transfer takes the XHCI lock internally (`ctrl_xfer_sync` /
/// `bulk_xfer_sync`), and the registry lock is not held, so the documented
/// MSC_BLOCKS -> XHCI order is respected. GET MAX LUN (wIndex = the real
/// interface from `MscParams`) caps the scan; when it fails (stall or
/// unsupported) all 15 BOT-addressable LUNs are scanned instead. A LUN is
/// accepted only after TEST UNIT READY + READ CAPACITY succeed, and the
/// first failure ends the scan (LUNs are contiguous).
fn scan_extra_luns(slot: u8, p: &MscParams, out: &mut Vec<(u8, u64, u32)>) {
    let mut max_lun = MAX_LUN;
    let mut get_max = [0u8; 1];
    if xhci::ctrl_xfer_sync(slot, 0xA1, 0xFE, 0, p.iface as u16, 1, &mut get_max) {
        max_lun = get_max[0].min(MAX_LUN);
        crate::dprintln!("[USB-MSC] slot {}: GET MAX LUN = {}", slot, max_lun);
    } else {
        crate::dprintln!(
            "[USB-MSC] slot {}: GET MAX LUN failed; scanning LUN 1..={}",
            slot,
            MAX_LUN
        );
    }
    let mut tag: u32 = 1;
    let mut next_tag = || {
        let t = tag;
        tag = tag.wrapping_add(1);
        t
    };
    let tur = [SCSI_TEST_UNIT_READY, 0, 0, 0, 0, 0];
    for lun in 1..=max_lun {
        let mut bulk =
            |dci: u32, dir_in: bool, buf: &mut [u8]| xhci::bulk_xfer_sync(slot, dci, dir_in, buf);
        if let Err(e) = scsi_exchange(
            next_tag(),
            lun,
            &tur,
            false,
            &mut [],
            p.out_dci,
            p.in_dci,
            &mut bulk,
        ) {
            crate::dprintln!(
                "[USB-MSC] slot {}: LUN {} absent (TEST UNIT READY: {}); scan stops",
                slot,
                lun,
                e
            );
            let sense_tag = next_tag();
            log_sense(sense_tag, lun, p.out_dci, p.in_dci, &mut bulk);
            break;
        }
        match read_capacity(slot, lun, p.out_dci, p.in_dci, &mut next_tag, &mut bulk) {
            Some((cap, sec)) => {
                crate::dprintln!(
                    "[USB-MSC] slot {}: LUN {} ready cap={} sectors x {}B",
                    slot,
                    lun,
                    cap,
                    sec
                );
                out.push((lun, cap, sec));
            }
            None => {
                crate::dprintln!(
                    "[USB-MSC] slot {}: LUN {} failed READ CAPACITY; scan stops",
                    slot,
                    lun
                );
                break;
            }
        }
    }
}

/// Drain pending enumeration params out of the XHCI lock scope, probe the
/// extra LUNs of each device, and push registry entries. Call with NO locks
/// held (init_controller after the XHCI store; service_hotplug after
/// dropping its guard).
///
/// Registration order defines the `/dev/sd<a>` letters: device by device in
/// the drain order, and for each device LUN 0 first, then LUN 1..max. So
/// device 1 with 2 LUNs is sda/sdb and device 2 starts at sdc.
pub fn register_pending_from_xhci() {
    for (slot, p) in xhci::take_msc_params() {
        let mut extras: Vec<(u8, u64, u32)> = Vec::new();
        scan_extra_luns(slot, &p, &mut extras);
        let mut registered: Vec<(usize, u8, u64, u32)> = Vec::new();
        let mut devs = MSC_BLOCKS.lock();
        devs.push(MscBlock {
            slot,
            lun: 0,
            iface: p.iface,
            in_dci: p.in_dci,
            out_dci: p.out_dci,
            capacity: p.capacity,
            sector_size: p.sector_size,
            tag: 0,
            dead: false,
        });
        registered.push((devs.len() - 1, 0, p.capacity, p.sector_size));
        for (lun, cap, sec) in extras {
            devs.push(MscBlock {
                slot,
                lun,
                iface: p.iface,
                in_dci: p.in_dci,
                out_dci: p.out_dci,
                capacity: cap,
                sector_size: sec,
                tag: 0,
                dead: false,
            });
            registered.push((devs.len() - 1, lun, cap, sec));
        }
        drop(devs);
        for (idx, lun, cap, sec) in registered {
            // /dev/sd<a> nodes only resolve for a-z (fs/mod.rs); past that
            // the registry entry exists but userspace cannot name it.
            if idx > (b'z' - b'a') as usize {
                crate::dprintln!(
                    "[USB-MSC] WARNING: registry index {} is beyond 'z'; no /dev node",
                    idx
                );
            }
            crate::dprintln!(
                "[USB-MSC] registered /dev/sd{} slot={} lun={} cap={} sectors x {}B",
                (b'a' + idx as u8) as char,
                slot,
                lun,
                cap,
                sec
            );
            crate::drivers::block::register_usb_disk(idx, cap, sec);
        }
    }
}
