//! Sector-level readers for filesystems.
//!
//! A filesystem no longer talks to the one global block device directly; it
//! takes an `Arc<dyn SectorReader>` so the same ext4/ext2 code can run over
//! the virtio-blk device, a loopback file (`FileReader`), or a memory slice.

use alloc::sync::Arc;

use crate::fs::vfs::FileNode;

/// A sector-addressable byte source.
pub trait SectorReader: Send + Sync {
    fn read_sector(&self, sector: u64, buf: &mut [u8]) -> Result<(), &'static str>;
    fn write_sector(&self, sector: u64, data: &[u8]) -> Result<(), &'static str>;
    fn capacity(&self) -> u64;

    fn read_sectors(&self, sector: u64, buf: &mut [u8]) -> Result<(), &'static str> {
        if buf.len() % 512 != 0 {
            return Err("buffer size not a multiple of sector size");
        }
        let count = buf.len() / 512;
        for i in 0..count {
            let off = i * 512;
            self.read_sector(sector + i as u64, &mut buf[off..off + 512])?;
        }
        Ok(())
    }
    fn write_sectors(&self, sector: u64, data: &[u8]) -> Result<(), &'static str> {
        if data.len() % 512 != 0 {
            return Err("data size not a multiple of sector size");
        }
        let count = data.len() / 512;
        for i in 0..count {
            let off = i * 512;
            self.write_sector(sector + i as u64, &data[off..off + 512])?;
        }
        Ok(())
    }
}

/// Routes to whichever block device the kernel booted with (virtio-blk first,
/// then the generic BLOCK_DEVICE). This is what `/` uses.
pub struct GlobalReader;

impl SectorReader for GlobalReader {
    fn read_sector(&self, sector: u64, buf: &mut [u8]) -> Result<(), &'static str> {
        crate::drivers::block::read_sector(sector, buf)
    }
    fn write_sector(&self, sector: u64, data: &[u8]) -> Result<(), &'static str> {
        crate::drivers::block::write_sector(sector, data)
    }
    // Batched forwarding: without these overrides the trait default
    // issues one device request per 512B sector (128 round-trips per
    // 64KiB demand read — the dominant fault-path cost).
    fn read_sectors(&self, sector: u64, buf: &mut [u8]) -> Result<(), &'static str> {
        crate::drivers::block::read_sectors(sector, buf)
    }
    fn write_sectors(&self, sector: u64, data: &[u8]) -> Result<(), &'static str> {
        crate::drivers::block::write_sectors(sector, data)
    }
    fn capacity(&self) -> u64 {
        0
    }
}

/// A sector reader over a registered block disk or partition.
pub struct DiskReader {
    disk_id: u64,
}

impl DiskReader {
    pub fn new(disk_id: u64) -> Self {
        Self { disk_id }
    }
}

impl SectorReader for DiskReader {
    fn read_sector(&self, sector: u64, buf: &mut [u8]) -> Result<(), &'static str> {
        if buf.len() != 512 {
            return Err("bad sector buffer size");
        }
        let off = sector.checked_mul(512).ok_or("sector overflow")?;
        let n = crate::drivers::block::read_disk_bytes(self.disk_id, off, buf)?;
        if n != 512 {
            return Err("short read");
        }
        Ok(())
    }
    fn read_sectors(&self, sector: u64, buf: &mut [u8]) -> Result<(), &'static str> {
        if buf.len() % 512 != 0 {
            return Err("buffer size not a multiple of sector size");
        }
        let off = sector.checked_mul(512).ok_or("sector overflow")?;
        let n = crate::drivers::block::read_disk_bytes(self.disk_id, off, buf)?;
        if n != buf.len() {
            return Err("short read");
        }
        Ok(())
    }
    fn write_sector(&self, sector: u64, data: &[u8]) -> Result<(), &'static str> {
        if data.len() != 512 {
            return Err("bad sector buffer size");
        }
        let off = sector.checked_mul(512).ok_or("sector overflow")?;
        let n = crate::drivers::block::write_disk_bytes(self.disk_id, off, data)?;
        if n != 512 {
            return Err("short write");
        }
        Ok(())
    }
    fn write_sectors(&self, sector: u64, data: &[u8]) -> Result<(), &'static str> {
        if data.len() % 512 != 0 {
            return Err("data size not a multiple of sector size");
        }
        let off = sector.checked_mul(512).ok_or("sector overflow")?;
        let n = crate::drivers::block::write_disk_bytes(self.disk_id, off, data)?;
        if n != data.len() {
            return Err("short write");
        }
        Ok(())
    }
    fn capacity(&self) -> u64 {
        crate::drivers::block::disk_capacity(self.disk_id).unwrap_or(0)
    }
}

/// A block device backed by a regular file (loopback). Used to mount a
/// pre-built ext4 image staged as `/disk2.img` without a second disk.
pub struct FileReader {
    node: Arc<dyn FileNode>,
    size: u64,
}

impl FileReader {
    pub fn new(node: Arc<dyn FileNode>, size: u64) -> Self {
        FileReader { node, size }
    }
}

impl SectorReader for FileReader {
    fn read_sector(&self, sector: u64, buf: &mut [u8]) -> Result<(), &'static str> {
        if buf.len() != 512 {
            return Err("bad sector buffer size");
        }
        let off = sector * 512;
        if off + 512 > self.size {
            return Err("read past end of image");
        }
        let n = self.node.read_at(off as usize, buf).map_err(|_| "read failed")?;
        if n != 512 {
            return Err("short read");
        }
        Ok(())
    }
    fn read_sectors(&self, sector: u64, buf: &mut [u8]) -> Result<(), &'static str> {
        let off = sector * 512;
        if off + buf.len() as u64 > self.size {
            return Err("read past end of image");
        }
        let n = self
            .node
            .read_at(off as usize, buf)
            .map_err(|_| "read failed")?;
        if n != buf.len() {
            return Err("short read");
        }
        Ok(())
    }
    /// Write-through to the backing file. The `FileNode` owns its own
    /// locking (`Ext4Node::write_at` takes the inode lock internally), so —
    /// exactly like the read path above — this reader adds no lock of its
    /// own and never holds one across the write.
    fn write_sector(&self, sector: u64, data: &[u8]) -> Result<(), &'static str> {
        if data.len() != 512 {
            return Err("bad sector buffer size");
        }
        let off = sector * 512;
        if off + 512 > self.size {
            return Err("write past end of image");
        }
        let n = self
            .node
            .write_at(off as usize, data)
            .map_err(errno_label)?;
        if n != 512 {
            return Err("short write");
        }
        Ok(())
    }
    fn write_sectors(&self, sector: u64, data: &[u8]) -> Result<(), &'static str> {
        if data.len() % 512 != 0 {
            return Err("data size not a multiple of sector size");
        }
        let off = sector * 512;
        if off + data.len() as u64 > self.size {
            return Err("write past end of image");
        }
        let n = self
            .node
            .write_at(off as usize, data)
            .map_err(errno_label)?;
        if n != data.len() {
            return Err("short write");
        }
        Ok(())
    }
    fn capacity(&self) -> u64 {
        self.size
    }
}

/// Stable label for an errno returned by the backing `FileNode`.
///
/// `SectorReader`'s error type is `&'static str`, so the numeric errno cannot
/// cross the trait boundary; mapping it to a distinct label keeps a read-only
/// or out-of-space backing file diagnosable instead of collapsing every
/// failure into one string. Callers that need the numeric errno (vfat maps
/// reader failures to `EIO`) still see a failure, never a fake success.
fn errno_label(errno: u64) -> &'static str {
    use crate::errno::sys::{EACCES, EINVAL, EIO, ENOMEM, EROFS};
    /// `ENOSPC` (28), not in `syscalls::mod`'s table (same shape as
    /// `vfat::ENOSPC`).
    const ENOSPC: u64 = (-28i64) as u64;
    /// `EFBIG` (27), likewise.
    const EFBIG: u64 = (-27i64) as u64;
    match errno {
        EROFS => "read-only image",
        EACCES => "permission denied",
        ENOSPC => "no space left on image",
        EFBIG => "file too large",
        EINVAL => "invalid write",
        ENOMEM => "out of memory",
        EIO => "io error",
        _ => "write failed",
    }
}
