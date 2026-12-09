//! USB Mass Storage (MSC) — SCSI transparent command set over CBW/CSW.
//!
//! Slice 1: boot-time enumeration probe (INQUIRY / TEST UNIT READY /
//! READ CAPACITY(10)) + a registered `MscBlock` per attached device,
//! exposed to userspace as `/dev/sd<a>` (see fs::vfs::UsbBlockDevice).
//! Transfers are synchronous polls under the XHCI lock, mirroring
//! `ctrl_xfer`. The registry lock order is MSC_BLOCKS -> XHCI; probe-time
//! registration copies params out of the XHCI lock scope first
//! (`xhci::take_msc_params`), so the inverted order is never taken.

use alloc::vec::Vec;

use crate::arch::sync::spinlock::SpinLock;
use crate::drivers::block::BlockDevice;

use super::xhci::{self, MscParams, Xhci};

const CBW_SIG: u32 = 0x4342_5355; // "USBC"
const CSW_SIG: u32 = 0x5342_5355; // "USBS"

fn build_cbw(tag: u32, cdb: &[u8], data_in: bool, data_len: usize) -> [u8; 31] {
    let mut cbw = [0u8; 31];
    cbw[0..4].copy_from_slice(&CBW_SIG.to_le_bytes());
    cbw[4..8].copy_from_slice(&tag.to_le_bytes());
    cbw[8..12].copy_from_slice(&(data_len as u32).to_le_bytes());
    cbw[12] = if data_in { 0x80 } else { 0x00 };
    cbw[14] = cdb.len().min(16) as u8;
    let n = cdb.len().min(16);
    cbw[15..15 + n].copy_from_slice(&cdb[..n]);
    cbw
}

fn check_csw(csw: &[u8; 13], tag: u32) -> bool {
    u32::from_le_bytes([csw[0], csw[1], csw[2], csw[3]]) == CSW_SIG
        && u32::from_le_bytes([csw[4], csw[5], csw[6], csw[7]]) == tag
        && csw[12] == 0
}

/// One CBW/data/CSW exchange against `&mut Xhci` (enumeration probe path,
/// XHCI lock already held by the caller).
fn scsi_cmd_probe(
    hc: &mut Xhci,
    slot: u8,
    in_dci: u32,
    out_dci: u32,
    tag: u32,
    cdb: &[u8],
    data_in: bool,
    data: &mut [u8],
) -> Result<usize, &'static str> {
    let mut cbw = build_cbw(tag, cdb, data_in, data.len());
    hc.bulk_xfer(slot, out_dci, false, &mut cbw)?;
    let mut got = 0usize;
    if !data.is_empty() {
        match hc.bulk_xfer(
            slot,
            if data_in { in_dci } else { out_dci },
            data_in,
            data,
        ) {
            Ok(n) => got = n,
            Err(_) => { /* CSW read below still attempted, Ferrite-style */ }
        }
    }
    let mut csw = [0u8; 13];
    hc.bulk_xfer(slot, in_dci, true, &mut csw).map_err(|_| "csw xfer")?;
    if !check_csw(&csw, tag) {
        return Err("csw status");
    }
    Ok(got)
}

/// Enumeration probe: INQUIRY (log-only), TEST UNIT READY with one
/// REQUEST SENSE retry, READ CAPACITY(10). 512-byte sectors only.
pub fn probe(hc: &mut Xhci, slot: u8, in_dci: u32, out_dci: u32) -> Option<MscParams> {
    let mut tag: u32 = 1;
    let mut next_tag = || {
        let t = tag;
        tag = tag.wrapping_add(1);
        t
    };

    // INQUIRY (36 bytes) — failure tolerated, identity is log-only.
    let mut inq = [0u8; 36];
    let tur_tag = next_tag();
    let _ = scsi_cmd_probe(hc, slot, in_dci, out_dci, tur_tag, &[0x12, 0, 0, 0, 36, 0], true, &mut inq);
    crate::dprintln!(
        "[USB-MSC] slot {} inquiry: type={:#x} vendor={:?} product={:?}",
        slot,
        inq[0],
        core::str::from_utf8(&inq[8..16]).unwrap_or("?"),
        core::str::from_utf8(&inq[16..32]).unwrap_or("?")
    );

    // TEST UNIT READY, one REQUEST SENSE + retry on failure.
    let tur = [0x00u8, 0, 0, 0, 0, 0];
    if scsi_cmd_probe(hc, slot, in_dci, out_dci, next_tag(), &tur, true, &mut []).is_err() {
        let mut sense = [0u8; 18];
        let _ = scsi_cmd_probe(hc, slot, in_dci, out_dci, next_tag(), &[0x03, 0, 0, 0, 18, 0], true, &mut sense);
        if scsi_cmd_probe(hc, slot, in_dci, out_dci, next_tag(), &tur, true, &mut []).is_err() {
            crate::dprintln!("[USB-MSC] slot {}: TEST UNIT READY failed", slot);
            return None;
        }
    }

    // READ CAPACITY(10).
    let mut cap = [0u8; 8];
    scsi_cmd_probe(hc, slot, in_dci, out_dci, next_tag(), &[0x25, 0, 0, 0, 0, 0, 0, 0], true, &mut cap)
        .ok()?;
    let last_lba = u32::from_be_bytes([cap[0], cap[1], cap[2], cap[3]]) as u64;
    let sector_size = u32::from_be_bytes([cap[4], cap[5], cap[6], cap[7]]);
    if sector_size != 512 {
        crate::dprintln!(
            "[USB-MSC] slot {}: unsupported sector size {} (slice 1: 512 only)",
            slot,
            sector_size
        );
        return None;
    }
    crate::dprintln!(
        "[USB-MSC] slot {}: TUR ok cap={} sectors x {}B",
        slot,
        last_lba + 1,
        sector_size
    );
    Some(MscParams {
        iface: 0, // filled by caller (xhci attach_msc knows the interface)
        in_dci,
        out_dci,
        capacity: last_lba + 1,
        sector_size,
    })
}

pub struct MscBlock {
    slot: u8,
    in_dci: u32,
    out_dci: u32,
    capacity: u64, // sectors
    sector_size: u32,
    tag: u32,
}

impl MscBlock {
    /// One SCSI command via the lock-taking xHCI wrappers, with a single
    /// endpoint-reset + retry on any transport/CSW failure.
    fn scsi_locked(
        &mut self,
        cdb: &[u8],
        data_in: bool,
        data: &mut [u8],
    ) -> Result<usize, &'static str> {
        let mut last_err = "scsi failed";
        for attempt in 0..2 {
            self.tag = self.tag.wrapping_add(1);
            let tag = self.tag;
            let mut cbw = build_cbw(tag, cdb, data_in, data.len());
            let attempt_res = (|| -> Result<usize, &'static str> {
                xhci::bulk_xfer_sync(self.slot, self.out_dci, false, &mut cbw)?;
                let mut got = 0usize;
                if !data.is_empty() {
                    match xhci::bulk_xfer_sync(
                        self.slot,
                        if data_in { self.in_dci } else { self.out_dci },
                        data_in,
                        data,
                    ) {
                        Ok(n) => got = n,
                        Err(_) => { /* CSW still attempted below */ }
                    }
                }
                let mut csw = [0u8; 13];
                xhci::bulk_xfer_sync(self.slot, self.in_dci, true, &mut csw)
                    .map_err(|_| "csw xfer")?;
                if !check_csw(&csw, tag) {
                    return Err("csw status");
                }
                // Runtime path only moves whole sectors: a short data
                // phase under a good CSW is a transport error worth the
                // reset+retry, not silent success with a garbage tail.
                if data_in && got != data.len() {
                    return Err("short read");
                }
                Ok(got)
            })();
            match attempt_res {
                Ok(n) => return Ok(n),
                Err(e) => {
                    last_err = e;
                    if attempt == 0 {
                        xhci::reset_ep_sync(self.slot, self.in_dci);
                        xhci::reset_ep_sync(self.slot, self.out_dci);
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
        let mut rem = buf.len() / sec;
        let mut lba = sector;
        let mut off = 0usize;
        while rem > 0 {
            let cnt = rem.min(128);
            let mut cdb = [0u8; 10];
            cdb[0] = 0x28; // READ(10)
            cdb[2..6].copy_from_slice(&(lba as u32).to_be_bytes());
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
        // bulk_xfer takes &mut [u8]; bounce through a scratch buffer.
        let mut scratch = alloc::vec![0u8; 128 * sec];
        let mut rem = data.len() / sec;
        let mut lba = sector;
        let mut off = 0usize;
        while rem > 0 {
            let cnt = rem.min(128);
            let nbytes = cnt * sec;
            scratch[..nbytes].copy_from_slice(&data[off..off + nbytes]);
            let mut cdb = [0u8; 10];
            cdb[0] = 0x2A; // WRITE(10)
            cdb[2..6].copy_from_slice(&(lba as u32).to_be_bytes());
            cdb[7..9].copy_from_slice(&(cnt as u16).to_be_bytes());
            self.scsi_locked(&cdb, false, &mut scratch[..nbytes])?;
            lba += cnt as u64;
            off += nbytes;
            rem -= cnt;
        }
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
    MSC_BLOCKS.lock().len() > index
}

pub fn capacity_bytes(index: usize) -> usize {
    MSC_BLOCKS
        .lock()
        .get(index)
        .map(|d| (d.capacity * d.sector_size as u64) as usize)
        .unwrap_or(0)
}

pub fn read_at(index: usize, offset: usize, buf: &mut [u8]) -> Result<usize, &'static str> {
    let mut devs = MSC_BLOCKS.lock();
    let dev = devs.get_mut(index).ok_or("no such sd device")?;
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
    let dev = devs.get_mut(index).ok_or("no such sd device")?;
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

/// Drain pending enumeration params out of the XHCI lock scope and push
/// registry entries. Call with NO locks held (init_controller after the
/// XHCI store; service_hotplug after dropping its guard).
pub fn register_pending_from_xhci() {
    let pending = xhci::take_msc_params();
    for (slot, p) in pending {
        let mut devs = MSC_BLOCKS.lock();
        devs.push(MscBlock {
            slot,
            in_dci: p.in_dci,
            out_dci: p.out_dci,
            capacity: p.capacity,
            sector_size: p.sector_size,
            tag: 0,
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
