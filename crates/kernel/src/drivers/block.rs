//! Block device trait and persistent multi-disk registry (VirtIO-blk, AHCI
//! SATA, NVMe, USB MSC and MBR/GPT partitions).

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::ffi::c_int;

use crate::sync::spinlock::SpinLock;

pub trait BlockDevice: Send {
    /// Read a single 512-byte sector at the specified LBA.
    fn read_sector(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), &'static str>;

    /// Write a single 512-byte sector at the specified LBA.
    fn write_sector(&mut self, sector: u64, data: &[u8]) -> Result<(), &'static str>;

    /// Read multiple 512-byte sectors starting at `sector`.
    /// `buf.len()` must be a multiple of `sector_size()`.
    fn read_sectors(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), &'static str> {
        let sec_sz = self.sector_size();
        if buf.len() % sec_sz != 0 {
            return Err("buffer size not a multiple of sector size");
        }
        let count = buf.len() / sec_sz;
        for i in 0..count {
            let offset = i * sec_sz;
            self.read_sector(sector + i as u64, &mut buf[offset..offset + sec_sz])?;
        }
        Ok(())
    }

    /// Write multiple 512-byte sectors starting at `sector`.
    /// `data.len()` must be a multiple of `sector_size()`.
    fn write_sectors(&mut self, sector: u64, data: &[u8]) -> Result<(), &'static str> {
        let sec_sz = self.sector_size();
        if data.len() % sec_sz != 0 {
            return Err("data size not a multiple of sector size");
        }
        let count = data.len() / sec_sz;
        for i in 0..count {
            let offset = i * sec_sz;
            self.write_sector(sector + i as u64, &data[offset..offset + sec_sz])?;
        }
        Ok(())
    }

    /// Total capacity in 512-byte sectors.
    fn capacity(&self) -> u64;

    /// Sector size in bytes (defaults to 512).
    fn sector_size(&self) -> usize {
        512
    }
}

/// Logical block size exposed through `/dev` and used by all filesystems.
pub const LOGICAL_SECTOR_SIZE: usize = 512;

/// Partition slice: translates sector `s` on the slice to `start_lba + s` on
/// `parent` (a whole-disk registry id), with bounds checking.
pub struct PartitionDev {
    pub parent: u64,
    pub start_lba: u64,
    pub sector_count: u64,
}

impl BlockDevice for PartitionDev {
    fn read_sector(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), &'static str> {
        self.read_sectors(sector, buf)
    }

    fn write_sector(&mut self, sector: u64, data: &[u8]) -> Result<(), &'static str> {
        self.write_sectors(sector, data)
    }

    fn read_sectors(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), &'static str> {
        if buf.len() % LOGICAL_SECTOR_SIZE != 0 {
            return Err("buffer size not a multiple of sector size");
        }
        let count = (buf.len() / LOGICAL_SECTOR_SIZE) as u64;
        let end = sector.checked_add(count).ok_or("sector overflow")?;
        if end > self.sector_count {
            return Err("partition sector out of range");
        }
        let lba = self.start_lba.checked_add(sector).ok_or("sector overflow")?;
        read_disk_sectors(self.parent, lba, buf)
    }

    fn write_sectors(&mut self, sector: u64, data: &[u8]) -> Result<(), &'static str> {
        if data.len() % LOGICAL_SECTOR_SIZE != 0 {
            return Err("data size not a multiple of sector size");
        }
        let count = (data.len() / LOGICAL_SECTOR_SIZE) as u64;
        let end = sector.checked_add(count).ok_or("sector overflow")?;
        if end > self.sector_count {
            return Err("partition sector out of range");
        }
        let lba = self.start_lba.checked_add(sector).ok_or("sector overflow")?;
        write_disk_sectors(self.parent, lba, data)
    }

    fn capacity(&self) -> u64 {
        self.sector_count
    }
}

enum DiskKind {
    Owned(SpinLock<Option<Box<dyn BlockDevice>>>),
    Virtio,
    Usb { index: usize },
    Partition(PartitionDev),
}

pub struct Disk {
    pub id: u64,
    pub name: String,
    pub capacity: u64,
    pub is_partition: bool,
    pub parent_id: Option<u64>,
    pub part_number: Option<u32>,
    kind: DiskKind,
}

pub struct DiskEntry {
    pub disk: Arc<Disk>,
    pub partuuid: Option<String>,
    pub uuid: Option<String>,
    pub fstype: Option<&'static str>,
}

struct DiskRegistry {
    next_id: u64,
    entries: Vec<DiskEntry>,
}

impl DiskRegistry {
    const fn new() -> Self {
        Self {
            next_id: 1,
            entries: Vec::new(),
        }
    }
}

static REGISTRY: SpinLock<DiskRegistry> = SpinLock::named("KPI_DISK_REGISTRY", DiskRegistry::new());

fn find_disk(id: u64) -> Option<Arc<Disk>> {
    REGISTRY
        .lock()
        .entries
        .iter()
        .find(|e| e.disk.id == id)
        .map(|e| e.disk.clone())
}

fn alloc_disk_id() -> u64 {
    let mut reg = REGISTRY.lock();
    let id = reg.next_id;
    reg.next_id = reg.next_id.wrapping_add(1).max(1);
    id
}

fn alloc_sd_name() -> String {
    let reg = REGISTRY.lock();
    for c in b'a'..=b'z' {
        let name = format!("sd{}", c as char);
        if !reg.entries.iter().any(|e| !e.disk.is_partition && e.disk.name == name) {
            return name;
        }
    }
    // Fall back to a numeric suffix past 26 SCSI-style disks.
    let mut n = 26u32;
    loop {
        let name = format!("sd{}", n);
        if !reg.entries.iter().any(|e| !e.disk.is_partition && e.disk.name == name) {
            return name;
        }
        n += 1;
    }
}

fn alloc_nvme_name() -> String {
    let reg = REGISTRY.lock();
    let mut n = 0u32;
    loop {
        let name = format!("nvme{}n1", n);
        if !reg.entries.iter().any(|e| !e.disk.is_partition && e.disk.name == name) {
            return name;
        }
        n += 1;
    }
}

fn insert_entry(disk: Arc<Disk>, partuuid: Option<String>, uuid: Option<String>, fstype: Option<&'static str>) {
    REGISTRY.lock().entries.push(DiskEntry {
        disk,
        partuuid,
        uuid,
        fstype,
    });
}

/// Register the single VirtIO-blk device as `/dev/vda` (first free `vdX`).
pub fn register_virtio_disk() -> Option<u64> {
    let cap = {
        let g = crate::drivers::virtio::blk::BLK_DEV.lock();
        g.as_ref()?.capacity()
    };
    let id = alloc_disk_id();
    let name = {
        let reg = REGISTRY.lock();
        let mut n = 0u32;
        loop {
            let name = format!("vd{}", (b'a' + (n % 26) as u8) as char);
            if !reg.entries.iter().any(|e| !e.disk.is_partition && e.disk.name == name) {
                break name;
            }
            n += 1;
        }
    };
    insert_entry(
        Arc::new(Disk {
            id,
            name,
            capacity: cap,
            is_partition: false,
            parent_id: None,
            part_number: None,
            kind: DiskKind::Virtio,
        }),
        None,
        None,
        None,
    );
    probe_disk_metadata(id);
    scan_partitions(id);
    Some(id)
}

/// Register an AHCI SATA port as the next free `/dev/sdX`.
pub fn register_ahci_port(port: crate::drivers::ahci::AhciPort) -> u64 {
    let cap = port.capacity();
    let name = alloc_sd_name();
    let id = alloc_disk_id();
    insert_entry(
        Arc::new(Disk {
            id,
            name,
            capacity: cap,
            is_partition: false,
            parent_id: None,
            part_number: None,
            kind: DiskKind::Owned(SpinLock::named("BLK_DISK", Some(Box::new(port)))),
        }),
        None,
        None,
        None,
    );
    probe_disk_metadata(id);
    scan_partitions(id);
    id
}

/// Register an NVMe controller namespace as `/dev/nvme0n1`.
pub fn register_nvme(nvme: crate::drivers::nvme::NvmeDriver) -> u64 {
    let cap = nvme.capacity();
    let name = alloc_nvme_name();
    let id = alloc_disk_id();
    insert_entry(
        Arc::new(Disk {
            id,
            name,
            capacity: cap,
            is_partition: false,
            parent_id: None,
            part_number: None,
            kind: DiskKind::Owned(SpinLock::named("BLK_DISK", Some(Box::new(nvme)))),
        }),
        None,
        None,
        None,
    );
    probe_disk_metadata(id);
    scan_partitions(id);
    id
}

/// Register a USB MSC LUN as the next free `/dev/sdX`.
pub fn register_usb_disk(index: usize, capacity_sectors: u64, sector_size: u32) -> Option<u64> {
    if index as u32 >= 256 {
        return None;
    }
    let name = alloc_sd_name();
    let id = alloc_disk_id();
    let bytes = capacity_sectors.checked_mul(sector_size as u64)?;
    let cap512 = bytes / LOGICAL_SECTOR_SIZE as u64;
    insert_entry(
        Arc::new(Disk {
            id,
            name,
            capacity: cap512,
            is_partition: false,
            parent_id: None,
            part_number: None,
            kind: DiskKind::Usb { index },
        }),
        None,
        None,
        None,
    );
    probe_disk_metadata(id);
    scan_partitions(id);
    Some(id)
}

/// Remove a USB disk and its partitions when the device detaches.
pub fn remove_usb_disk(index: usize) {
    let mut reg = REGISTRY.lock();
    let ids: Vec<u64> = reg
        .entries
        .iter()
        .filter(|e| matches!(e.disk.kind, DiskKind::Usb { index: i } if i == index))
        .map(|e| e.disk.id)
        .collect();
    for id in ids {
        let children: Vec<u64> = reg
            .entries
            .iter()
            .filter(|e| e.disk.parent_id == Some(id))
            .map(|e| e.disk.id)
            .collect();
        reg.entries.retain(|e| e.disk.id != id && !children.contains(&e.disk.id));
    }
}

fn read_disk_sectors(id: u64, sector: u64, buf: &mut [u8]) -> Result<(), &'static str> {
    let disk = find_disk(id).ok_or("no such block device")?;
    if buf.len() % LOGICAL_SECTOR_SIZE != 0 {
        return Err("buffer size not a multiple of sector size");
    }
    let count = (buf.len() / LOGICAL_SECTOR_SIZE) as u64;
    let end = sector.checked_add(count).ok_or("sector overflow")?;
    if end > disk.capacity {
        return Err("sector out of range");
    }
    match &disk.kind {
        DiskKind::Owned(lock) => {
            let mut g = lock.lock();
            let dev = g.as_mut().ok_or("block device removed")?;
            dev.read_sectors(sector, buf)
        }
        DiskKind::Virtio => {
            let mut g = crate::drivers::virtio::blk::BLK_DEV.lock();
            let blk = g.as_mut().ok_or("virtio-blk unavailable")?;
            blk.read_sectors(sector, buf)
        }
        DiskKind::Usb { index } => {
            let offset = sector
                .checked_mul(LOGICAL_SECTOR_SIZE as u64)
                .ok_or("byte offset overflow")? as usize;
            let n = crate::drivers::usb::msc::read_at(*index, offset, buf)?;
            if n != buf.len() {
                return Err("short USB read");
            }
            Ok(())
        }
        DiskKind::Partition(p) => {
            let lba = p.start_lba.checked_add(sector).ok_or("sector overflow")?;
            read_disk_sectors(p.parent, lba, buf)
        }
    }
}

fn write_disk_sectors(id: u64, sector: u64, data: &[u8]) -> Result<(), &'static str> {
    let disk = find_disk(id).ok_or("no such block device")?;
    if data.len() % LOGICAL_SECTOR_SIZE != 0 {
        return Err("data size not a multiple of sector size");
    }
    let count = (data.len() / LOGICAL_SECTOR_SIZE) as u64;
    let end = sector.checked_add(count).ok_or("sector overflow")?;
    if end > disk.capacity {
        return Err("sector out of range");
    }
    match &disk.kind {
        DiskKind::Owned(lock) => {
            let mut g = lock.lock();
            let dev = g.as_mut().ok_or("block device removed")?;
            dev.write_sectors(sector, data)
        }
        DiskKind::Virtio => {
            let mut g = crate::drivers::virtio::blk::BLK_DEV.lock();
            let blk = g.as_mut().ok_or("virtio-blk unavailable")?;
            blk.write_sectors(sector, data)
        }
        DiskKind::Usb { index } => {
            let offset = sector
                .checked_mul(LOGICAL_SECTOR_SIZE as u64)
                .ok_or("byte offset overflow")? as usize;
            let n = crate::drivers::usb::msc::write_at(*index, offset, data)?;
            if n != data.len() {
                return Err("short USB write");
            }
            Ok(())
        }
        DiskKind::Partition(p) => {
            let lba = p.start_lba.checked_add(sector).ok_or("sector overflow")?;
            write_disk_sectors(p.parent, lba, data)
        }
    }
}

/// Read bytes at a byte offset from a registered disk or partition.
pub fn read_disk_bytes(id: u64, offset: u64, buf: &mut [u8]) -> Result<usize, &'static str> {
    let disk = find_disk(id).ok_or("no such block device")?;
    let total = disk.capacity.saturating_mul(LOGICAL_SECTOR_SIZE as u64);
    if offset >= total || buf.is_empty() {
        return Ok(0);
    }
    let avail = (total - offset).min(buf.len() as u64) as usize;
    let mut done = 0usize;
    let mut pos = offset;
    let mut sect_buf = [0u8; LOGICAL_SECTOR_SIZE];
    // Aligned bulk fast path.
    let align = pos % LOGICAL_SECTOR_SIZE as u64;
    if align == 0 && avail >= LOGICAL_SECTOR_SIZE {
        let bulk = (avail / LOGICAL_SECTOR_SIZE) * LOGICAL_SECTOR_SIZE;
        read_disk_sectors(id, pos / LOGICAL_SECTOR_SIZE as u64, &mut buf[..bulk])?;
        done += bulk;
        pos += bulk as u64;
    }
    while done < avail {
        let sector = pos / LOGICAL_SECTOR_SIZE as u64;
        let in_sector = (pos % LOGICAL_SECTOR_SIZE as u64) as usize;
        read_disk_sectors(id, sector, &mut sect_buf)?;
        let n = (LOGICAL_SECTOR_SIZE - in_sector).min(avail - done);
        buf[done..done + n].copy_from_slice(&sect_buf[in_sector..in_sector + n]);
        done += n;
        pos += n as u64;
    }
    Ok(done)
}

/// Write bytes at a byte offset to a registered disk or partition.
pub fn write_disk_bytes(id: u64, offset: u64, data: &[u8]) -> Result<usize, &'static str> {
    let disk = find_disk(id).ok_or("no such block device")?;
    let total = disk.capacity.saturating_mul(LOGICAL_SECTOR_SIZE as u64);
    if offset >= total || data.is_empty() {
        return Err("write past end of block device");
    }
    let avail = (total - offset).min(data.len() as u64) as usize;
    let mut done = 0usize;
    let mut pos = offset;
    let mut sect_buf = [0u8; LOGICAL_SECTOR_SIZE];
    if pos % LOGICAL_SECTOR_SIZE as u64 == 0 && avail >= LOGICAL_SECTOR_SIZE {
        let bulk = (avail / LOGICAL_SECTOR_SIZE) * LOGICAL_SECTOR_SIZE;
        write_disk_sectors(id, pos / LOGICAL_SECTOR_SIZE as u64, &data[..bulk])?;
        done += bulk;
        pos += bulk as u64;
    }
    while done < avail {
        let sector = pos / LOGICAL_SECTOR_SIZE as u64;
        let in_sector = (pos % LOGICAL_SECTOR_SIZE as u64) as usize;
        let n = (LOGICAL_SECTOR_SIZE - in_sector).min(avail - done);
        if n == LOGICAL_SECTOR_SIZE {
            write_disk_sectors(id, sector, &data[done..done + n])?;
        } else {
            read_disk_sectors(id, sector, &mut sect_buf)?;
            sect_buf[in_sector..in_sector + n].copy_from_slice(&data[done..done + n]);
            write_disk_sectors(id, sector, &sect_buf)?;
        }
        done += n;
        pos += n as u64;
    }
    Ok(done)
}

/// Capacity of a registered disk in 512-byte sectors.
pub fn disk_capacity(id: u64) -> Option<u64> {
    find_disk(id).map(|d| d.capacity)
}

/// Capacity of a registered disk in bytes.
pub fn disk_capacity_bytes(id: u64) -> Option<usize> {
    find_disk(id).map(|d| d.capacity.saturating_mul(LOGICAL_SECTOR_SIZE as u64) as usize)
}

/// Linux-style `(major, minor)` device number for a registered disk node.
pub fn disk_dev_t(id: u64) -> Option<(u32, u32)> {
    let name = find_disk(id)?.name.clone();
    let reg = REGISTRY.lock();
    let whole: Vec<&DiskEntry> = reg
        .entries
        .iter()
        .filter(|e| !e.disk.is_partition)
        .collect();
    if let Some(rest) = name.strip_prefix("vd") {
        let idx = whole
            .iter()
            .filter(|e| e.disk.name.starts_with("vd"))
            .position(|e| e.disk.name == name)
            .unwrap_or(0) as u32;
        if let Some(p) = rest.strip_suffix(|c: char| c.is_ascii_digit()) {
            let _ = p;
        }
        // vda = 254:0, vda1 = 254:1, vdb = 254:16
        let base = idx * 16;
        let part = reg
            .entries
            .iter()
            .find(|e| e.disk.id == id)
            .and_then(|e| e.disk.parent_id)
            .and_then(|pid| {
                reg.entries
                    .iter()
                    .find(|e| e.disk.id == pid)
                    .and_then(|pe| {
                        reg.entries
                            .iter()
                            .filter(|e| e.disk.parent_id == Some(pe.disk.id))
                            .position(|e| e.disk.id == id)
                    })
            })
            .unwrap_or(0) as u32;
        return Some((254, base + part));
    }
    if name.starts_with("sd") {
        let whole_idx = |disk_id: u64| -> u32 {
            reg.entries
                .iter()
                .filter(|e| !e.disk.is_partition && e.disk.name.starts_with("sd"))
                .position(|e| e.disk.id == disk_id)
                .unwrap_or(0) as u32
        };
        let this = reg.entries.iter().find(|e| e.disk.id == id)?;
        if let Some(pid) = this.disk.parent_id {
            let b = whole_idx(pid) * 16;
            let n = this.disk.part_number.unwrap_or(0) % 16;
            Some((8, b + n))
        } else {
            Some((8, whole_idx(id) * 16))
        }
    } else if name.starts_with("nvme") {
        let this = reg.entries.iter().find(|e| e.disk.id == id)?;
        if let Some(pid) = this.disk.parent_id {
            let b = reg
                .entries
                .iter()
                .filter(|e| !e.disk.is_partition && e.disk.name.starts_with("nvme"))
                .position(|e| e.disk.id == pid)
                .unwrap_or(0) as u32;
            Some((259, 256 * b + this.disk.part_number.unwrap_or(0)))
        } else {
            let b = reg
                .entries
                .iter()
                .filter(|e| !e.disk.is_partition && e.disk.name.starts_with("nvme"))
                .position(|e| e.disk.id == id)
                .unwrap_or(0) as u32;
            Some((259, 256 * b))
        }
    } else {
        Some((254, 0))
    }
}

/// Name of a registered disk (`vda`, `sda1`, `nvme0n1p1`, ...).
pub fn disk_name(id: u64) -> Option<String> {
    find_disk(id).map(|d| d.name.clone())
}

/// Find a registered whole disk or partition by its `/dev` name.
pub fn lookup_disk_by_name(name: &str) -> Option<u64> {
    REGISTRY
        .lock()
        .entries
        .iter()
        .find(|e| e.disk.name == name)
        .map(|e| e.disk.id)
}

/// Resolve a `PARTUUID=` / `UUID=` selector to a disk id.
pub fn lookup_disk_by_id_selector(kind: &str, value: &str) -> Option<u64> {
    let reg = REGISTRY.lock();
    match kind {
        "PARTUUID" => reg.entries.iter().find_map(|e| {
            if e.partuuid.as_deref() == Some(value)
                || e.partuuid
                    .as_deref()
                    .map(|p| p.eq_ignore_ascii_case(value))
                    .unwrap_or(false)
            {
                Some(e.disk.id)
            } else {
                None
            }
        }),
        "UUID" => reg.entries.iter().find_map(|e| {
            if e.uuid.as_deref() == Some(value)
                || e.uuid
                    .as_deref()
                    .map(|u| u.eq_ignore_ascii_case(value))
                    .unwrap_or(false)
            {
                Some(e.disk.id)
            } else {
                None
            }
        }),
        _ => None,
    }
}

/// Find the first registered entry with detected filesystem type `fstype`.
pub fn find_disk_by_fstype(fstype: &str) -> Option<u64> {
    REGISTRY
        .lock()
        .entries
        .iter()
        .find(|e| e.fstype == Some(fstype))
        .map(|e| e.disk.id)
}

/// Snapshot of all registered disk/partition metadata (name, size, fs ids).
pub struct DiskInfo {
    pub id: u64,
    pub name: String,
    pub capacity_sectors: u64,
    pub is_partition: bool,
    pub parent_id: Option<u64>,
    pub part_number: Option<u32>,
    pub partuuid: Option<String>,
    pub uuid: Option<String>,
    pub fstype: Option<&'static str>,
}

pub fn list_disks() -> Vec<DiskInfo> {
    REGISTRY
        .lock()
        .entries
        .iter()
        .map(|e| DiskInfo {
            id: e.disk.id,
            name: e.disk.name.clone(),
            capacity_sectors: e.disk.capacity,
            is_partition: e.disk.is_partition,
            parent_id: e.disk.parent_id,
            part_number: e.disk.part_number,
            partuuid: e.partuuid.clone(),
            uuid: e.uuid.clone(),
            fstype: e.fstype,
        })
        .collect()
}

pub fn disk_metadata(id: u64) -> Option<(Option<String>, Option<String>, Option<&'static str>)> {
    REGISTRY
        .lock()
        .entries
        .iter()
        .find(|e| e.disk.id == id)
        .map(|e| (e.partuuid.clone(), e.uuid.clone(), e.fstype))
}

/// Primary whole disk used by legacy root operations (`vda` if present, else
/// the first registered whole disk or partition).
fn primary_disk_id() -> Option<u64> {
    let reg = REGISTRY.lock();
    reg.entries
        .iter()
        .find(|e| !e.disk.is_partition)
        .or_else(|| reg.entries.first())
        .map(|e| e.disk.id)
}

/// Read a single sector using the primary registered disk.
pub fn read_sector(sector: u64, buf: &mut [u8]) -> Result<(), &'static str> {
    let id = primary_disk_id().ok_or("no block device available")?;
    if buf.len() < LOGICAL_SECTOR_SIZE {
        return Err("buffer too small");
    }
    read_disk_sectors(id, sector, &mut buf[..LOGICAL_SECTOR_SIZE])
}

/// Write a single sector using the primary registered disk.
pub fn write_sector(sector: u64, data: &[u8]) -> Result<(), &'static str> {
    let id = primary_disk_id().ok_or("no block device available")?;
    if data.len() < LOGICAL_SECTOR_SIZE {
        return Err("buffer too small");
    }
    write_disk_sectors(id, sector, &data[..LOGICAL_SECTOR_SIZE])
}

/// Read multiple sectors using the primary registered disk.
pub fn read_sectors(sector: u64, buf: &mut [u8]) -> Result<(), &'static str> {
    let id = primary_disk_id().ok_or("no block device available")?;
    read_disk_sectors(id, sector, buf)
}

/// Write multiple sectors using the primary registered disk.
pub fn write_sectors(sector: u64, data: &[u8]) -> Result<(), &'static str> {
    let id = primary_disk_id().ok_or("no block device available")?;
    write_disk_sectors(id, sector, data)
}

fn le16(b: &[u8], off: usize) -> u16 {
    if off + 2 > b.len() {
        return 0;
    }
    u16::from_le_bytes([b[off], b[off + 1]])
}

fn le32(b: &[u8], off: usize) -> u32 {
    if off + 4 > b.len() {
        return 0;
    }
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn le64(b: &[u8], off: usize) -> u64 {
    if off + 8 > b.len() {
        return 0;
    }
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[off..off + 8]);
    u64::from_le_bytes(a)
}

fn read_disk_u8(id: u64, off: u64, buf: &mut [u8]) -> bool {
    matches!(read_disk_bytes(id, off, buf), Ok(n) if n == buf.len())
}

/// Read the superblock probe window of `id` and classify its filesystem.
pub fn classify_disk_fstype(id: u64) -> Option<&'static str> {
    let mut sb = [0u8; 1536];
    let mut done = 0usize;
    let mut got_any = false;
    while done < sb.len() {
        match read_disk_bytes(id, done as u64, &mut sb[done..]) {
            Ok(0) => break,
            Ok(n) => {
                done += n;
                got_any = true;
            }
            Err(_) => return None,
        }
    }
    if !got_any || done < 512 {
        return None;
    }
    classify_superblock(&sb[..done])
}

/// Pure superblock classifier shared with mount detection.
pub fn classify_superblock(sb: &[u8]) -> Option<&'static str> {
    if sb.len() < 512 {
        return None;
    }
    if matches!(sb[0], 0xEB | 0xE9)
        && sb[510] == 0x55
        && sb[511] == 0xAA
        && (&sb[54..57] == b"FAT" || (sb.len() >= 85 && &sb[82..85] == b"FAT"))
    {
        return Some("vfat");
    }
    if sb.len() >= 0x43A && sb[0x438] == 0x53 && sb[0x439] == 0xEF {
        let incompat = le32(sb, 0x460);
        let compat = le32(sb, 0x45C);
        if incompat & (0x10 | 0x40 | 0x80 | 0x200) != 0 {
            return Some("ext4");
        }
        if compat & 0x4 != 0 {
            return Some("ext3");
        }
        return Some("ext2");
    }
    None
}

fn filesystem_uuid(sb: &[u8], fstype: Option<&'static str>) -> Option<String> {
    match fstype {
        Some("ext4") | Some("ext3") | Some("ext2") => {
            if sb.len() < 1024 + 0x68 + 16 {
                return None;
            }
            let u = &sb[1024 + 0x68..1024 + 0x68 + 16];
            if u.iter().all(|&b| b == 0) {
                return None;
            }
            Some(format!(
                "{:08x}-{:04x}-{:04x}-{:04x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
                u32::from_be_bytes([u[0], u[1], u[2], u[3]]),
                u16::from_be_bytes([u[4], u[5]]),
                u16::from_be_bytes([u[6], u[7]]),
                u16::from_be_bytes([u[8], u[9]]),
                u[10], u[11], u[12], u[13], u[14], u[15]
            ))
        }
        Some("vfat") => {
            // FAT32 has 0 at the FAT16 size field; serial at 0x43, else 0x27.
            let fatsz16 = le16(sb, 22);
            let off = if fatsz16 == 0 { 0x43 } else { 0x27 };
            if sb.len() < off + 4 {
                return None;
            }
            let serial = le32(sb, off);
            if serial == 0 {
                return None;
            }
            Some(format!("{:04X}-{:04X}", serial >> 16, serial & 0xFFFF))
        }
        _ => None,
    }
}

fn guid_from_mixed(bytes: &[u8]) -> String {
    if bytes.len() < 16 {
        return String::new();
    }
    let a = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let b = u16::from_le_bytes([bytes[4], bytes[5]]);
    let c = u16::from_le_bytes([bytes[6], bytes[7]]);
    format!(
        "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        a, b, c, bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
    )
}

fn probe_disk_metadata(id: u64) {
    let mut sb = [0u8; 1536];
    let mut done = 0usize;
    while done < sb.len() {
        match read_disk_bytes(id, done as u64, &mut sb[done..]) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(_) => break,
        }
    }
    if done < 512 {
        return;
    }
    let fstype = classify_superblock(&sb[..done]);
    let uuid = filesystem_uuid(&sb[..done], fstype);
    let mut reg = REGISTRY.lock();
    if let Some(e) = reg.entries.iter_mut().find(|e| e.disk.id == id) {
        e.fstype = fstype;
        if uuid.is_some() {
            e.uuid = uuid;
        }
    }
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

struct PartInfo {
    number: u32,
    start: u64,
    count: u64,
    partuuid: Option<String>,
}

fn add_partition_checked(
    parts: &mut Vec<PartInfo>,
    disk_sectors: u64,
    number: u32,
    start: u64,
    count: u64,
    partuuid: Option<String>,
) {
    if count == 0 || number == 0 {
        return;
    }
    if start.checked_add(count).map_or(true, |end| end > disk_sectors) {
        return;
    }
    if parts.iter().any(|p| p.number == number) {
        return;
    }
    parts.push(PartInfo { number, start, count, partuuid });
}

fn parse_mbr(parent_id: u64, disk_sectors: u64) -> Vec<PartInfo> {
    let mut mbr = [0u8; 512];
    if !read_disk_u8(parent_id, 0, &mut mbr) || mbr[510] != 0x55 || mbr[511] != 0xAA {
        return Vec::new();
    }
    let sig = le32(&mbr, 440);
    let mut parts = Vec::new();
    let mut ext_base: Option<u64> = None;
    for i in 0..4u32 {
        let off = 446 + i as usize * 16;
        let ptype = mbr[off + 4];
        let start = le32(&mbr, off + 8) as u64;
        let count = le32(&mbr, off + 12) as u64;
        if ptype == 0 || count == 0 {
            continue;
        }
        if ptype == 0x05 || ptype == 0x0F || ptype == 0x85 {
            if ext_base.is_none() {
                ext_base = Some(start);
            }
            continue;
        }
        let partuuid = if sig != 0 {
            Some(format!("{:08x}-{:02x}", sig, i + 1))
        } else {
            None
        };
        add_partition_checked(&mut parts, disk_sectors, i + 1, start, count, partuuid);
    }
    if let Some(ext_start) = ext_base {
        let mut ebr_lba = ext_start;
        let mut logical_no = 5u32;
        for _ in 0..128 {
            if logical_no > 128 {
                break;
            }
            let mut ebr = [0u8; 512];
            if !read_disk_u8(parent_id, ebr_lba * 512, &mut ebr)
                || ebr[510] != 0x55
                || ebr[511] != 0xAA
            {
                break;
            }
            let ptype = ebr[446 + 4];
            let rel_start = le32(&ebr, 446 + 8) as u64;
            let count = le32(&ebr, 446 + 12) as u64;
            if ptype != 0 && count != 0 {
                let start = ebr_lba.saturating_add(rel_start);
                let partuuid = if sig != 0 {
                    Some(format!("{:08x}-{:02x}", sig, logical_no & 0xFF))
                } else {
                    None
                };
                add_partition_checked(
                    &mut parts,
                    disk_sectors,
                    logical_no,
                    start,
                    count,
                    partuuid,
                );
                logical_no += 1;
            }
            let next_type = ebr[446 + 16 + 4];
            let next_rel = le32(&ebr, 446 + 16 + 8) as u64;
            if next_type == 0 || next_rel == 0 {
                break;
            }
            let next = ext_start.saturating_add(next_rel);
            if next <= ebr_lba {
                break;
            }
            ebr_lba = next;
        }
    }
    parts
}

fn parse_gpt_at(
    parent_id: u64,
    disk_sectors: u64,
    header_lba: u64,
    backup: bool,
) -> Option<Vec<PartInfo>> {
    let mut hdr = [0u8; 512];
    if !read_disk_u8(parent_id, header_lba * 512, &mut hdr) {
        return None;
    }
    if &hdr[0..8] != b"EFI PART" {
        return None;
    }
    let header_size = le32(&hdr, 12) as usize;
    if header_size < 92 || header_size > 512 {
        return None;
    }
    let stored_crc = le32(&hdr, 16);
    let mut copy = [0u8; 512];
    copy[..header_size].copy_from_slice(&hdr[..header_size]);
    copy[16..20].fill(0);
    if crc32(&copy[..header_size]) != stored_crc {
        return None;
    }
    let part_lba = le64(&hdr, 72);
    let num_entries = le32(&hdr, 80) as usize;
    let entry_size = le32(&hdr, 84) as usize;
    let entries_crc = le32(&hdr, 88);
    if num_entries == 0 || num_entries > 4096 || entry_size < 128 || entry_size > 4096 {
        return None;
    }
    let table_size = num_entries.checked_mul(entry_size)?;
    if table_size > 1024 * 1024 {
        return None;
    }
    let entries_sectors = table_size.div_ceil(512) as u64;
    if part_lba.checked_add(entries_sectors).map_or(true, |end| end > disk_sectors) {
        return None;
    }
    let mut table = vec![0u8; table_size];
    if read_disk_bytes(parent_id, part_lba * 512, &mut table).ok()? != table_size {
        return None;
    }
    if crc32(&table) != entries_crc {
        return None;
    }
    let _ = backup;
    let mut parts = Vec::new();
    for i in 0..num_entries {
        let ent = &table[i * entry_size..(i + 1) * entry_size];
        let type_guid = &ent[0..16];
        if type_guid.iter().all(|&b| b == 0) {
            continue;
        }
        let first = le64(ent, 32);
        let last = le64(ent, 40);
        if last < first {
            continue;
        }
        let count = last - first + 1;
        let partuuid = guid_from_mixed(&ent[16..32]);
        add_partition_checked(
            &mut parts,
            disk_sectors,
            i as u32 + 1,
            first,
            count,
            Some(partuuid),
        );
    }
    Some(parts)
}

fn scan_partitions(parent_id: u64) {
    let parent = match find_disk(parent_id) {
        Some(d) => d,
        None => return,
    };
    if parent.is_partition {
        return;
    }
    let mut mbr = [0u8; 512];
    if !read_disk_u8(parent_id, 0, &mut mbr) || mbr[510] != 0x55 || mbr[511] != 0xAA {
        return;
    }
    let protective = (0..4).any(|i| mbr[446 + i * 16 + 4] == 0xEE);
    let parts = if protective {
        parse_gpt_at(parent_id, parent.capacity, 1, false)
            .or_else(|| {
                if parent.capacity > 0 {
                    parse_gpt_at(parent_id, parent.capacity, parent.capacity - 1, true)
                } else {
                    None
                }
            })
            .unwrap_or_default()
    } else {
        parse_mbr(parent_id, parent.capacity)
    };
    for p in parts {
        let id = alloc_disk_id();
        let name = if parent.name.as_bytes().last().map(|c| c.is_ascii_digit()).unwrap_or(false) {
            format!("{}p{}", parent.name, p.number)
        } else {
            format!("{}{}", parent.name, p.number)
        };
        // Skip a duplicate name if an old stale entry survived.
        if REGISTRY.lock().entries.iter().any(|e| e.disk.name == name) {
            continue;
        }
        insert_entry(
            Arc::new(Disk {
                id,
                name,
                capacity: p.count,
                is_partition: true,
                parent_id: Some(parent_id),
                part_number: Some(p.number),
                kind: DiskKind::Partition(PartitionDev {
                    parent: parent_id,
                    start_lba: p.start,
                    sector_count: p.count,
                }),
            }),
            p.partuuid,
            None,
            None,
        );
        probe_disk_metadata(id);
    }
}

/// Re-read the partition table of a whole disk and replace its partitions.
pub fn rescan_partitions(parent_id: u64) {
    if !find_disk(parent_id).map(|d| !d.is_partition).unwrap_or(false) {
        return;
    }
    let old_ids: Vec<u64> = REGISTRY
        .lock()
        .entries
        .iter()
        .filter(|e| e.disk.parent_id == Some(parent_id))
        .map(|e| e.disk.id)
        .collect();
    REGISTRY
        .lock()
        .entries
        .retain(|e| !old_ids.contains(&e.disk.id));
    probe_disk_metadata(parent_id);
    scan_partitions(parent_id);
}

/// Convenience for tests: attach a generic test block device under a name.
pub fn register_test_disk(name: &str, dev: Box<dyn BlockDevice>) -> u64 {
    let cap = dev.capacity();
    let id = alloc_disk_id();
    insert_entry(
        Arc::new(Disk {
            id,
            name: String::from(name),
            capacity: cap,
            is_partition: false,
            parent_id: None,
            part_number: None,
            kind: DiskKind::Owned(SpinLock::named("BLK_DISK", Some(dev))),
        }),
        None,
        None,
        None,
    );
    probe_disk_metadata(id);
    scan_partitions(id);
    id
}

// Re-export a harmless C constant anchor for callers that include block headers.
pub const BLKSSZGET: c_int = 0x1268;
