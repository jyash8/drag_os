use core::ptr::{copy_nonoverlapping, read_volatile};

use shared::memory::address::VirtAddr;

use crate::arch::x86_64::pci::find_device;

use super::{
    find_cap, CommonCfg, DmaBuf, VirtQueue, CAP_COMMON_CFG, CAP_DEVICE_CFG, CAP_NOTIFY_CFG, REG_DEVICE_FEATURE,
    REG_DEVICE_FEATURE_SELECT, REG_DEVICE_STATUS, REG_DRIVER_FEATURE, REG_DRIVER_FEATURE_SELECT,
    REG_QUEUE_ENABLE, REG_QUEUE_SELECT, REG_QUEUE_SIZE, STATUS_ACKNOWLEDGE, STATUS_DRIVER, STATUS_DRIVER_OK,
    STATUS_FEATURES_OK, VIRTQ_DESC_F_WRITE, VIRTIO_DEVICE_BLOCK, VIRTIO_DEVICE_BLOCK_LEGACY,
    VIRTIO_VENDOR_ID,
};

const SECTOR_SIZE: u64 = 512;

/// Reserved `PendingBlock::IoWait` ring key for virtio-blk completion.
///
/// Collision-free by construction: io_uring's IoWait keys are SQ-ring
/// *physical* frame addresses (`ring_id() = sq_ring_phys`, also used by
/// the poll-park path). Physical frame addresses are bounded by the top
/// of RAM (far below 2^48 on any supported machine) and are never
/// `u64::MAX - 1`, so this key can never alias a ring key. It is the key
/// a future virtio-blk INTx handler would pass to
/// `wake_io_waiters(BLK_IOWAIT_KEY)`; see `io()` for why the INTx wake
/// path is not wired up yet (no IDT vector / IOAPIC route exists for blk).
pub const BLK_IOWAIT_KEY: u64 = u64::MAX - 1;

/// Fast-path polls before parking. Normal QEMU/host completions retire
/// within a few hundred polls; this budget only decides when we stop
/// spinning and sleep, it is not the timeout.
const FAST_SPINS: u32 = 100_000;

/// Park slice between completion re-checks (timer ticks, 1 tick = 1 ms).
const PARK_SLICE_TICKS: u64 = 2;

/// Total completion budget in ticks (5 s). This replaces the old
/// 100M-`spin_loop` budget in `VirtQueue::wait`: 100M pauses are
/// roughly 10^10 cycles worst-case (~5 s at 3 GHz, well under 1 s
/// under TCG), so 5 s of tick deadlines is at least as generous as the
/// spin budget ever was, and a wedged device still fails with the same
/// "virtio device timeout" error instead of hanging a caller forever.
const IO_TIMEOUT_TICKS: u64 = 5_000;

/// True only in process context where parking is meaningful: a current
/// thread exists to park, and the scheduler/tick machinery is live.
/// `THREADS_ACTIVE` is set at `register_exec_thread`, so pre-exec boot
/// reads (`mount_root` before the timer starts) and any context with no
/// current thread (early boot) return false and keep the spin fallback.
/// IRQ/tick contexts that reach blk without a parkable thread likewise
/// stay on the spin path — they must never park.
fn blk_wait_parkable() -> bool {
    crate::tasks::THREADS_ACTIVE.load(core::sync::atomic::Ordering::Relaxed)
        && crate::tasks::current_thread().is_some()
}

fn blk_now_ticks() -> u64 {
    crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64
}

const BLK_T_IN: u32 = 0;
const BLK_T_OUT: u32 = 1;

#[repr(C)]
struct BlkReqHeader {
    kind: u32,
    reserved: u32,
    sector: u64,
}

pub struct VirtioBlk {
    queue: VirtQueue,
    header_dma: DmaBuf, // request header at +0, status byte at +16
    data_dma: DmaBuf,   // 4096-byte bounce buffer
    capacity: u64,
}

impl VirtioBlk {
    pub fn init() -> Option<Self> {
        let addr = find_device(VIRTIO_VENDOR_ID, VIRTIO_DEVICE_BLOCK)
            .or_else(|| find_device(VIRTIO_VENDOR_ID, VIRTIO_DEVICE_BLOCK_LEGACY))?;

        let common_cap = find_cap(&addr, CAP_COMMON_CFG)?;
        let notify_cap = find_cap(&addr, CAP_NOTIFY_CFG)?;
        let device_cap = find_cap(&addr, CAP_DEVICE_CFG)?;

        // ponytail: transitional QEMU devices spread the structures across
        // several BARs, so map each referenced BAR once and index by bar number.
        let mut bar_virts: [Option<VirtAddr>; 8] = [None; 8];
        let mut get_bar = |i: u8| -> Option<VirtAddr> {
            let idx = i as usize;
            if let Some(v) = bar_virts[idx] {
                return Some(v);
            }
            let (v, _) = addr.map_bar(u32::from(i)).ok()?;
            bar_virts[idx] = Some(v);
            Some(v)
        };

        let common = CommonCfg::new(VirtAddr::new(
            get_bar(common_cap.bar)?.0 + u64::from(common_cap.offset),
        ));
        let notify = VirtAddr::new(get_bar(notify_cap.bar)?.0 + u64::from(notify_cap.offset));
        let device_cfg = VirtAddr::new(get_bar(device_cap.bar)?.0 + u64::from(device_cap.offset));

        unsafe { common.write_u8(REG_DEVICE_STATUS, STATUS_ACKNOWLEDGE) };

        let dev_hi = unsafe {
            common.write_u32(REG_DEVICE_FEATURE_SELECT, 1);
            common.read_u32(REG_DEVICE_FEATURE)
        };
        let _dev_lo = unsafe {
            common.write_u32(REG_DEVICE_FEATURE_SELECT, 0);
            common.read_u32(REG_DEVICE_FEATURE)
        };
        if dev_hi & 1 == 0 {
            return None; // device lacks VIRTIO_F_VERSION_1
        }
        unsafe {
            common.write_u32(REG_DRIVER_FEATURE_SELECT, 1);
            common.write_u32(REG_DRIVER_FEATURE, 1); // accept only VIRTIO_F_VERSION_1
            common.write_u32(REG_DRIVER_FEATURE_SELECT, 0);
            common.write_u32(REG_DRIVER_FEATURE, 0);
        }

        unsafe {
            common.write_u8(
                REG_DEVICE_STATUS,
                STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
            );
        }
        let status = unsafe { common.read_u8(REG_DEVICE_STATUS) };
        if status & STATUS_FEATURES_OK == 0 {
            return None;
        }

        unsafe { common.write_u16(REG_QUEUE_SELECT, 0) };
        let _qsize = unsafe { common.read_u16(REG_QUEUE_SIZE) };
        let queue = VirtQueue::new(&common, notify, notify_cap.notify_off_multiplier)?;
        unsafe { common.write_u16(REG_QUEUE_ENABLE, 1) };

        unsafe {
            common.write_u8(
                REG_DEVICE_STATUS,
                STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
            );
        }

        let header_dma = DmaBuf::new(4096)?;
        let data_dma = DmaBuf::new(65536)?;

        // Capacity lives at device-config +0; read as two u32s to stay aligned.
        let cap_lo = unsafe { read_volatile(device_cfg.0 as *const u32) };
        let cap_hi = unsafe { read_volatile((device_cfg.0 + 4) as *const u32) };
        let capacity = (u64::from(cap_hi) << 32) | u64::from(cap_lo);

        Some(Self {
            queue,
            header_dma,
            data_dma,
            capacity,
        })
    }

    pub fn capacity(&self) -> u64 {
        self.capacity
    }

    pub fn read_sector(&mut self, sector: u64, out: &mut [u8]) -> Result<(), &'static str> {
        self.read_sectors(sector, out)
    }

    pub fn write_sector(&mut self, sector: u64, data: &[u8]) -> Result<(), &'static str> {
        self.write_sectors(sector, data)
    }

    pub fn read_sectors(&mut self, mut sector: u64, mut out: &mut [u8]) -> Result<(), &'static str> {
        let sec_sz = SECTOR_SIZE as usize;
        if out.len() % sec_sz != 0 {
            return Err("buffer size not a multiple of sector size");
        }
        let total_sectors = (out.len() / sec_sz) as u64;
        if sector + total_sectors > self.capacity {
            return Err("sector out of range");
        }
        let max_chunk = self.data_dma.len();
        while !out.is_empty() {
            let chunk_len = out.len().min(max_chunk);
            let chunk_sectors = (chunk_len / sec_sz) as u64;
            let header = BlkReqHeader {
                kind: BLK_T_IN,
                reserved: 0,
                sector,
            };
            unsafe { (self.header_dma.as_mut_ptr() as *mut BlkReqHeader).write(header) };
            self.io((self.data_dma.phys().0, chunk_len as u32), true)?;
            unsafe {
                copy_nonoverlapping(self.data_dma.as_mut_ptr(), out.as_mut_ptr(), chunk_len);
            }
            sector += chunk_sectors;
            let (_, rest) = core::mem::take(&mut out).split_at_mut(chunk_len);
            out = rest;
        }
        Ok(())
    }

    pub fn write_sectors(&mut self, mut sector: u64, mut data: &[u8]) -> Result<(), &'static str> {
        let sec_sz = SECTOR_SIZE as usize;
        if data.len() % sec_sz != 0 {
            return Err("data size not a multiple of sector size");
        }
        let total_sectors = (data.len() / sec_sz) as u64;
        if sector + total_sectors > self.capacity {
            return Err("sector out of range");
        }
        let max_chunk = self.data_dma.len();
        while !data.is_empty() {
            let chunk_len = data.len().min(max_chunk);
            let chunk_sectors = (chunk_len / sec_sz) as u64;
            unsafe {
                copy_nonoverlapping(data.as_ptr(), self.data_dma.as_mut_ptr(), chunk_len);
            }
            let header = BlkReqHeader {
                kind: BLK_T_OUT,
                reserved: 0,
                sector,
            };
            unsafe { (self.header_dma.as_mut_ptr() as *mut BlkReqHeader).write(header) };
            self.io((self.data_dma.phys().0, chunk_len as u32), false)?;
            sector += chunk_sectors;
            data = &data[chunk_len..];
        }
        Ok(())
    }

    fn io(&mut self, data: (u64, u32), read: bool) -> Result<(), &'static str> {
        let parts = [
            (self.header_dma.phys().0, 16, 0u16),
            (data.0, data.1, if read { VIRTQ_DESC_F_WRITE } else { 0 }),
            (self.header_dma.phys().0 + 16, 1, VIRTQ_DESC_F_WRITE),
        ];
        self.queue.push(&parts)?;

        // Completion wait: short spin, then (process context only) bounded
        // Sleep-slice parks with the used ring re-checked after every wake.
        //
        // What deliberately does NOT change: this stays synchronous and
        // single-flight. Every caller holds `BLK_DEV` across the whole
        // multi-chunk transfer, this device has one shared header buffer
        // and one bounce buffer, and the chain is fixed head-0 — there is
        // no per-request state a completion could be published against,
        // and `&mut self` borrowed from the caller's guard means the lock
        // cannot be dropped from in here anyway. Pipelining / parallel IO
        // would need that state plus a caller-side sleeping lock
        // (block-layer callers — out of scope for this change). The win
        // here is narrower: while the *host* works, this CPU sleeps in
        // 2-tick slices instead of burning an IF=0 spin, so other threads
        // on this core (and timer-driven wakeups, which need IF=1) run.
        //
        // Why Sleep slices and not an `IoWait { ring_id: BLK_IOWAIT_KEY }`
        // park (the Ferrite IRQ shape): virtio-blk has no interrupt
        // routing today — `interrupts.rs` installs no blk vector and no
        // IOAPIC route names this device (the 0x60 vector is virtio-net
        // only), and `IoWait` has no deadline arm (`PendingBlock::deadline`
        // is `None`, so neither the timer wheel nor `wake_expired_waiters`
        // ever wakes it). Parking on IoWait now would sleep until a wake
        // nobody can send. `Sleep { deadline }` parks on the futex queue
        // and is woken by timer-wheel expiry, which is exactly the
        // re-check cadence this loop needs; signal wakes also find it
        // there (`wake_blocked_for_pid` sweeps that queue), and the loop
        // simply re-tests the ring and re-parks, so a spurious wake is
        // harmless. Wiring INTx (ISR ack + `wake_io_waiters(BLK_IOWAIT_KEY)`
        // in a handler, plus an IOAPIC route) is the follow-up that would
        // let this park event-driven instead of slice-driven.
        //
        // Locking notes: entry IF is 0 structurally (callers hold the
        // irqsave `BLK_DEV` guard); `block_current_thread` `sti`s before
        // its `int 0x81`, which is what makes the slice itself run with
        // IF=1. `BLK_DEV` is a leaf lock — no path takes it under
        // `SCHEDULER` — so the park branch's SCHEDULER -> CPUS ->
        // FUTEX_WAIT_QUEUE order cannot cycle against it. Residual
        // hazard, documented rather than hidden: while this thread is
        // parked holding `BLK_DEV`, a *same-CPU* thread dispatched in the
        // slice that tries to take `BLK_DEV` hits SpinLock's same-CPU
        // reentry panic (the holder_cpu is this CPU). The fast spin below
        // keeps parking off the normal completion path; the full cure is
        // the sleeping-lock + per-request-state redesign named above.
        let mut completed = false;
        for _ in 0..FAST_SPINS {
            if let Some(r) = self.queue.try_wait() {
                r?;
                completed = true;
                break;
            }
            core::hint::spin_loop();
        }
        if !completed && blk_wait_parkable() {
            let deadline = blk_now_ticks().saturating_add(IO_TIMEOUT_TICKS);
            loop {
                if let Some(r) = self.queue.try_wait() {
                    r?;
                    completed = true;
                    break;
                }
                let now = blk_now_ticks();
                if now >= deadline {
                    return Err("virtio device timeout");
                }
                // Bounded slice; the timer wheel wakes us at expiry and we
                // re-check the used ring above. `block_current_thread` may
                // also return immediately (e.g. its pre-park SIGCHLD check)
                // — then this is just another poll, still bounded by the
                // tick deadline, never by iteration count.
                let wake = now.saturating_add(PARK_SLICE_TICKS).min(deadline);
                crate::tasks::block_current_thread(crate::tasks::PendingBlock::Sleep {
                    deadline: wake,
                });
            }
        }
        if !completed {
            // No parkable thread (early boot / no current thread): the
            // original bounded spin, unchanged budget and error string.
            self.queue.wait()?;
        }
        let status = unsafe { read_volatile((self.header_dma.as_mut_ptr().add(16)) as *const u8) };
        if status != 0 {
            return Err("virtio-blk device status != OK");
        }
        Ok(())
    }
}

impl crate::drivers::block::BlockDevice for VirtioBlk {
    fn read_sector(&mut self, sector: u64, out: &mut [u8]) -> Result<(), &'static str> {
        self.read_sector(sector, out)
    }

    fn write_sector(&mut self, sector: u64, data: &[u8]) -> Result<(), &'static str> {
        self.write_sector(sector, data)
    }

    fn read_sectors(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), &'static str> {
        self.read_sectors(sector, buf)
    }

    fn write_sectors(&mut self, sector: u64, data: &[u8]) -> Result<(), &'static str> {
        self.write_sectors(sector, data)
    }

    fn capacity(&self) -> u64 {
        self.capacity()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case]
    fn virtio_blk_io() {
        let mut blk = VirtioBlk::init().expect("no virtio-blk device");
        assert!(blk.capacity() > 0, "empty disk geometry");

        let mut buf = [0u8; 512];
        blk.read_sector(0, &mut buf).expect("read failed");
        assert_eq!(&buf[0..12], b"VIRTIOTEST!!");

        buf[..4].copy_from_slice(&[9, 9, 9, 9]);
        blk.write_sector(1, &buf).expect("write failed");
        let mut got = [0u8; 512];
        blk.read_sector(1, &mut got).expect("read failed");
        assert_eq!(&got[..4], &[9, 9, 9, 9]);
    }
}

use crate::arch::sync::spinlock::SpinLock;

pub static BLK_DEV: SpinLock<Option<VirtioBlk>> = SpinLock::new(None);
