//! USB Mass Storage (MSC) — SCSI transparent command set over CBW/CSW.
//!
//! Boot-time enumeration probe (INQUIRY / TEST UNIT READY / READ
//! CAPACITY(10)) + a registered `MscBlock` per attached device, exposed to
//! userspace as `/dev/sd<a>` (see fs::vfs::UsbBlockDevice). Transfers are
//! synchronous polls under the XHCI lock, mirroring `ctrl_xfer`. The
//! registry lock order is MSC_BLOCKS -> XHCI; probe-time registration copies
//! params out of the XHCI lock scope first (`xhci::take_msc_params`), so the
//! inverted order is never taken.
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

use crate::arch::sync::spinlock::SpinLock;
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

/// LUN addressed by every command. The class driver is single-LUN: QEMU
/// usb-storage exposes LUN 0, and nothing here enumerates further LUNs.
const LUN: u8 = 0;

/// Sectors per READ(10)/WRITE(10): 128 * 512 = 64 KiB, the largest single
/// xHCI NORMAL TRB `bulk_xfer` accepts (it rejects larger buffers).
const MAX_SECTORS_PER_CMD: usize = 128;

/// READ(10)/WRITE(10) address at most 2^32 sectors: a 32-bit LBA plus a
/// 16-bit transfer count. Capacity is clamped to this at probe and every
/// request range is checked against it before a command is issued.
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
    cdb: &[u8],
    data_in: bool,
    data: &mut [u8],
    out_dci: u32,
    in_dci: u32,
    bulk: &mut dyn FnMut(u32, bool, &mut [u8]) -> Result<usize, &'static str>,
) -> Result<usize, &'static str> {
    let mut cbw = build_cbw(tag, LUN, cdb, data_in, data.len()).ok_or("cdb length")?;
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
    out_dci: u32,
    in_dci: u32,
    bulk: &mut dyn FnMut(u32, bool, &mut [u8]) -> Result<usize, &'static str>,
) {
    let mut sense = [0u8; SENSE_LEN];
    let cdb = [SCSI_REQUEST_SENSE, 0, 0, 0, SENSE_LEN as u8, 0];
    // Bound the call first: the sense buffer is mutably borrowed by the
    // exchange and read only afterwards.
    let res = scsi_exchange(tag, &cdb, true, &mut sense, out_dci, in_dci, bulk);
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
    tag: u32,
    cdb: &[u8],
    data_in: bool,
    data: &mut [u8],
) -> Result<usize, &'static str> {
    let mut bulk = |dci: u32, dir_in: bool, buf: &mut [u8]| hc.bulk_xfer(slot, dci, dir_in, buf);
    scsi_exchange(tag, cdb, data_in, data, out_dci, in_dci, &mut bulk)
}

/// Enumeration probe: INQUIRY (log-only), TEST UNIT READY (bounded retries,
/// REQUEST SENSE on failure), READ CAPACITY(10). 512-byte sectors only.
pub fn probe(hc: &mut Xhci, slot: u8, in_dci: u32, out_dci: u32) -> Option<MscParams> {
    let mut tag: u32 = 1;
    let mut next_tag = || {
        let t = tag;
        tag = tag.wrapping_add(1);
        t
    };

    // INQUIRY (36 bytes) — failure tolerated, identity is log-only.
    let mut inq = [0u8; 36];
    let inq_cdb = [SCSI_INQUIRY, 0, 0, 0, inq.len() as u8, 0];
    let inq_res = probe_cmd(hc, slot, in_dci, out_dci, next_tag(), &inq_cdb, true, &mut inq);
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

    // TEST UNIT READY with bounded retries: a freshly attached device may
    // answer "unit attention / becoming ready" once. Each failure fetches
    // sense so the log names the device-side state.
    let tur = [SCSI_TEST_UNIT_READY, 0, 0, 0, 0, 0];
    let mut ready = false;
    for attempt in 0..3 {
        let tur_res = probe_cmd(hc, slot, in_dci, out_dci, next_tag(), &tur, false, &mut []);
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
                log_sense(sense_tag, out_dci, in_dci, &mut bulk);
            }
        }
    }
    if !ready {
        crate::dprintln!("[USB-MSC] slot {}: device never became ready", slot);
        return None;
    }

    // READ CAPACITY(10) — full 10-byte CDB; 8-byte response (last LBA +
    // block length).
    let mut cap = [0u8; 8];
    let cap_cdb = [SCSI_READ_CAPACITY10, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let cap_res = probe_cmd(hc, slot, in_dci, out_dci, next_tag(), &cap_cdb, true, &mut cap);
    match cap_res {
        Ok(n) if n == cap.len() => {}
        Ok(n) => {
            crate::dprintln!("[USB-MSC] slot {}: READ CAPACITY short data {}/8", slot, n);
            return None;
        }
        Err(e) => {
            crate::dprintln!("[USB-MSC] slot {}: READ CAPACITY failed: {}", slot, e);
            return None;
        }
    }
    let last_lba = u32::from_be_bytes([cap[0], cap[1], cap[2], cap[3]]) as u64;
    let sector_size = u32::from_be_bytes([cap[4], cap[5], cap[6], cap[7]]);
    if sector_size != 512 {
        crate::dprintln!(
            "[USB-MSC] slot {}: unsupported sector size {} (512 only)",
            slot,
            sector_size
        );
        return None;
    }
    // READ CAPACITY(10) reports the LAST addressable LBA. 0xFFFFFFFF is its
    // saturation sentinel ("use READ CAPACITY(16)"; on a CD it means "read
    // the full medium"). Compute in u64 so last_lba + 1 can never wrap to 0,
    // and clamp to the READ(10) address space: this driver cannot issue an
    // LBA >= 2^32 anyway, so a larger claim could only turn into device-side
    // failures for a real 2 TiB+ disk.
    let capacity = if last_lba == u32::MAX as u64 {
        crate::dprintln!(
            "[USB-MSC] slot {}: READ CAPACITY(10) saturated (last_lba=0xFFFFFFFF); clamping to {} sectors",
            slot,
            READ10_MAX_SECTORS
        );
        READ10_MAX_SECTORS
    } else {
        last_lba + 1
    };
    // Defensive: u64 arithmetic cannot wrap for a u32 last_lba, but capacity
    // 0 would silently turn every read/write into a no-op (or, with the range
    // check, reject everything). Keep the zero case explicit so a future
    // narrowing back to u32 arithmetic cannot register an empty device.
    if capacity == 0 {
        crate::dprintln!("[USB-MSC] slot {}: READ CAPACITY reported zero capacity", slot);
        return None;
    }
    crate::dprintln!(
        "[USB-MSC] slot {}: TUR ok cap={} sectors x {}B",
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
    /// Validate a whole READ(10)/WRITE(10) request (`sector` + `count` is
    /// the exclusive end LBA) before any command is issued. A request that
    /// runs past the end of the device is rejected up front: otherwise a
    /// probe reading past EOF either gets a partial transfer followed by a
    /// device-side error, or stale buffer bytes that look like success.
    fn check_range(&self, sector: u64, count: u64) -> Result<(), &'static str> {
        let end = sector.checked_add(count).ok_or("lba range overflow")?;
        if end > self.capacity {
            return Err("beyond device capacity");
        }
        // The CDB encodes a 32-bit LBA. capacity is clamped to the READ(10)
        // space at probe, so this only bites if a future READ CAPACITY(16)
        // path widens capacity without also moving to READ(16)/WRITE(16).
        if end > READ10_MAX_SECTORS {
            return Err("lba beyond READ(10) range");
        }
        Ok(())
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
                scsi_exchange(tag, cdb, data_in, data, out_dci, in_dci, &mut bulk).and_then(|got| {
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
                        "[USB-MSC] slot {} cmd {:#04x} attempt {} failed: {}",
                        slot,
                        cdb.first().copied().unwrap_or(0),
                        attempt + 1,
                        e
                    );
                    if e.starts_with("csw") {
                        let mut bulk = |dci: u32, dir_in: bool, buf: &mut [u8]| {
                            xhci::bulk_xfer_sync(slot, dci, dir_in, buf)
                        };
                        log_sense(tag, out_dci, in_dci, &mut bulk);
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
                "[USB-MSC] slot {}: READ(10) lba={} cnt={} cap={} rejected: {}",
                self.slot,
                sector,
                count,
                self.capacity,
                e
            );
            return Err(e);
        }
        let mut rem = buf.len() / sec;
        let mut lba = sector;
        let mut off = 0usize;
        while rem > 0 {
            let cnt = rem.min(MAX_SECTORS_PER_CMD);
            // READ(10) carries a 32-bit LBA; check_range already proved the
            // whole request fits, so this can never truncate here.
            let lba32 = u32::try_from(lba).map_err(|_| "lba beyond READ(10) range")?;
            let mut cdb = [0u8; 10];
            cdb[0] = SCSI_READ10;
            cdb[2..6].copy_from_slice(&lba32.to_be_bytes());
            cdb[7..9].copy_from_slice(&(cnt as u16).to_be_bytes());
            self.scsi_locked(&cdb, true, &mut buf[off..off + cnt * sec])?;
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
                "[USB-MSC] slot {}: WRITE(10) lba={} cnt={} cap={} rejected: {}",
                self.slot,
                sector,
                count,
                self.capacity,
                e
            );
            return Err(e);
        }
        // bulk_xfer takes &mut [u8]; bounce through a scratch buffer.
        let mut scratch = alloc::vec![0u8; MAX_SECTORS_PER_CMD * sec];
        let mut rem = data.len() / sec;
        let mut lba = sector;
        let mut off = 0usize;
        while rem > 0 {
            let cnt = rem.min(MAX_SECTORS_PER_CMD);
            let nbytes = cnt * sec;
            scratch[..nbytes].copy_from_slice(&data[off..off + nbytes]);
            let lba32 = u32::try_from(lba).map_err(|_| "lba beyond WRITE(10) range")?;
            let mut cdb = [0u8; 10];
            cdb[0] = SCSI_WRITE10;
            cdb[2..6].copy_from_slice(&lba32.to_be_bytes());
            cdb[7..9].copy_from_slice(&(cnt as u16).to_be_bytes());
            self.scsi_locked(&cdb, false, &mut scratch[..nbytes])?;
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

/// Registered MSC block devices, in registration order (`/dev/sd<a>` index).
/// Callers hold this lock for a whole transfer; the lock order is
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

/// Tombstone every registry entry for a detached slot. Called from
/// `service_hotplug` AFTER the XHCI guard is dropped: the lock order is
/// MSC_BLOCKS -> XHCI, so XHCI must never be held here. Entries are never
/// removed: open fds hold the index and compacting the Vec would alias a
/// future device onto them.
pub fn unregister_slot(slot: u8) {
    let mut devs = MSC_BLOCKS.lock();
    for (i, d) in devs.iter_mut().enumerate() {
        if d.slot == slot && !d.dead {
            d.dead = true;
            crate::dprintln!(
                "[USB-MSC] unregistered /dev/sd{} slot={} (disconnected)",
                (b'a' + i as u8) as char,
                slot
            );
        }
    }
}

/// Drain pending enumeration params out of the XHCI lock scope and push
/// registry entries. Call with NO locks held (init_controller after the
/// XHCI store; service_hotplug after dropping its guard).
pub fn register_pending_from_xhci() {
    let pending = xhci::take_msc_params();
    for (slot, p) in pending {
        let mut devs = MSC_BLOCKS.lock();
        devs.push(MscBlock {
            slot,
            iface: p.iface,
            in_dci: p.in_dci,
            out_dci: p.out_dci,
            capacity: p.capacity,
            sector_size: p.sector_size,
            tag: 0,
            dead: false,
        });
        let idx = devs.len() - 1;
        drop(devs);
        crate::dprintln!(
            "[USB-MSC] registered /dev/sd{} slot={} cap={} sectors",
            (b'a' + idx as u8) as char,
            slot,
            p.capacity
        );
    }
}
