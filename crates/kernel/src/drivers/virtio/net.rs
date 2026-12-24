// ponytail: 2 queues (rx 0, tx 1), mergeable RX, no offload, single MAC
// ponytail: single global SpinLock, O(1) rx/tx, repost rx on poll
//
// TX is a small multi-outstanding ring: each slot owns one DMA buffer,
// descriptors are published with `VirtQueue::post_buffer` (which does NOT
// kick the device), and the doorbell is batched (`kick_tx`). Completions
// are reclaimed from the used ring before every enqueue, so `send` only
// waits when the ring is genuinely full instead of after every frame.

use core::ptr::{copy_nonoverlapping, read_volatile};

use shared::memory::address::VirtAddr;

use crate::arch::x86_64::pci::find_device;
use crate::sync::spinlock::SpinLock;

use super::{
    find_cap, CommonCfg, DmaBuf, VirtQueue, CAP_COMMON_CFG, CAP_DEVICE_CFG, CAP_ISR_CFG,
    CAP_NOTIFY_CFG,
    REG_DEVICE_FEATURE, REG_DEVICE_FEATURE_SELECT, REG_DEVICE_STATUS, REG_DRIVER_FEATURE,
    REG_DRIVER_FEATURE_SELECT, REG_QUEUE_ENABLE, REG_QUEUE_SELECT, STATUS_ACKNOWLEDGE,
    STATUS_DRIVER, STATUS_DRIVER_OK, STATUS_FEATURES_OK, VIRTIO_DEVICE_NET,
    VIRTIO_DEVICE_NET_LEGACY, VIRTIO_VENDOR_ID, VIRTQ_DESC_F_WRITE,
};

const RX_BUF_SIZE: usize = 2048; // 1514 + virtio_net_hdr + pad, backed by one page
const RX_BUFS: usize = 32;
/// The deferred-repost bitmap is one `AtomicU32`: one bit per RX buffer.
const _: () = assert!(RX_BUFS <= u32::BITS as usize);
/// TX descriptor slots, one DMA buffer each (bounded by the advertised
/// queue size at init). Deep enough for a burst to stay in flight.
const TX_SLOTS: usize = 8;
/// Publish this many TX descriptors before forcing a doorbell.
const TX_BATCH: usize = 4;
// TEMP-DIAG: trying 12 (mrg_rxbuf-sized) header — pcap shows QEMU eats 2 frame
// bytes on TX, i.e. it parses a 12-byte vnet header, not 10.
pub const VIRTIO_NET_HDR: usize = 12;

/// VIRTIO_NET_F_MRG_RXBUF (feature bit 15): the device may split one RX
/// packet across several buffers. The virtio-net header keeps its 12-byte
/// size - with MRG_RXBUF the trailing 2 bytes are `num_buffers` instead of
/// padding - so `VIRTIO_NET_HDR` (and the consumer contract that the frame
/// starts after it) is unchanged by negotiating this.
const VIRTIO_NET_F_MRG_RXBUF: u32 = 1 << 15;

pub(crate) struct NetDevice {
    rx_queue: VirtQueue,
    tx_queue: VirtQueue,
    rx_bufs: alloc::vec::Vec<DmaBuf>,
    tx_bufs: alloc::vec::Vec<DmaBuf>,
    /// `tx_free[s]` = slot `s` holds no published descriptor.
    tx_free: [bool; TX_SLOTS],
    /// Slots actually usable (min(TX_SLOTS, tx queue size)).
    tx_slots: usize,
    /// Descriptors published to the TX avail ring since the last notify.
    tx_pending_kick: usize,
    /// Descriptors published and not yet reclaimed from the used ring.
    tx_in_flight: usize,
    /// VIRTIO_NET_F_MRG_RXBUF was offered and negotiated: an RX packet may
    /// span several buffers and the header's trailing u16 is `num_buffers`.
    mrg_rxbuf: bool,
    /// Continuation buffers still owed by the device for a chain whose head
    /// was dropped before the tail was visible. They carry payload only and
    /// are reposted without being parsed as packet starts.
    rx_chain_left: usize,
    mac: [u8; 6],
}

impl NetDevice {
    fn init() -> Option<Self> {
        let addr = find_device(VIRTIO_VENDOR_ID, VIRTIO_DEVICE_NET)
            .or_else(|| find_device(VIRTIO_VENDOR_ID, VIRTIO_DEVICE_NET_LEGACY))?;

        let common_cap = find_cap(&addr, CAP_COMMON_CFG)?;
        let notify_cap = find_cap(&addr, CAP_NOTIFY_CFG)?;
        let device_cap = find_cap(&addr, CAP_DEVICE_CFG)?;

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
        let dev_lo = unsafe {
            common.write_u32(REG_DEVICE_FEATURE_SELECT, 0);
            common.read_u32(REG_DEVICE_FEATURE)
        };
        if dev_hi & 1 == 0 {
            return None; // need VIRTIO_F_VERSION_1
        }
        // Negotiate mergeable RX when the device offers it (normal QEMU
        // virtio-net does). GSO/checksum offloads stay cleared: the stack
        // emits one segment per frame and computes checksums itself, so
        // there is nothing to hand the device.
        let mrg_rxbuf = dev_lo & VIRTIO_NET_F_MRG_RXBUF != 0;
        unsafe {
            common.write_u32(REG_DRIVER_FEATURE_SELECT, 1);
            common.write_u32(REG_DRIVER_FEATURE, 1);
            common.write_u32(REG_DRIVER_FEATURE_SELECT, 0);
            common.write_u32(
                REG_DRIVER_FEATURE,
                if mrg_rxbuf { VIRTIO_NET_F_MRG_RXBUF } else { 0 },
            );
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

        // rx queue 0
        unsafe { common.write_u16(REG_QUEUE_SELECT, 0) };
        let mut rx_queue = VirtQueue::new(&common, notify, notify_cap.notify_off_multiplier)?;
        unsafe { common.write_u16(REG_QUEUE_ENABLE, 1) };

        // tx queue 1
        unsafe { common.write_u16(REG_QUEUE_SELECT, 1) };
        let tx_queue = VirtQueue::new(&common, notify, notify_cap.notify_off_multiplier)?;
        unsafe { common.write_u16(REG_QUEUE_ENABLE, 1) };

        unsafe {
            common.write_u8(
                REG_DEVICE_STATUS,
                STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
            );
        }

        // device config: MAC at offset 0 (6 bytes)
        let mut mac = [0u8; 6];
        for i in 0..6 {
            mac[i] = unsafe { read_volatile((device_cfg.0 + i as u64) as *const u8) };
        }

        let mut rx_bufs = alloc::vec::Vec::with_capacity(RX_BUFS);
        for _ in 0..RX_BUFS {
            rx_bufs.push(DmaBuf::new(RX_BUF_SIZE)?);
        }
        // TX ring: one DMA buffer per descriptor slot, bounded by the
        // advertised queue size so post_buffer's slot index stays in range.
        let tx_slots = core::cmp::min(TX_SLOTS, tx_queue.queue_size() as usize);
        if tx_slots == 0 {
            return None;
        }
        let mut tx_bufs = alloc::vec::Vec::with_capacity(tx_slots);
        for _ in 0..tx_slots {
            tx_bufs.push(DmaBuf::new(RX_BUF_SIZE)?);
        }

        // fill rx: post all RX_BUFS into the RX queue
        for i in 0..RX_BUFS {
            rx_queue.post_buffer(
                i as u16,
                rx_bufs[i].phys().0,
                RX_BUF_SIZE as u32,
                VIRTQ_DESC_F_WRITE,
            );
        }
        rx_queue.notify();

        // Interrupt plumbing (Ferrite-style IRQ-driven RX): capture the
        // ISR config base (reading it acks the device interrupt) and the
        // PCI INTx pin/line; routing happens in net::route_rx_interrupt
        // after IOAPIC init (main.rs).
        if let Some(isr_cap) = find_cap(&addr, CAP_ISR_CFG) {
            if let Some(bar) = get_bar(isr_cap.bar) {
                crate::net::NET_ISR_BASE.store(
                    bar.0 + u64::from(isr_cap.offset),
                    core::sync::atomic::Ordering::Relaxed,
                );
            }
        }
        let pin_line = unsafe { addr.read_config_u32(0x3C) };
        let (irq_line, irq_pin) = ((pin_line & 0xFF) as u8, ((pin_line >> 8) & 0xFF) as u8);
        if irq_pin != 0 && irq_line != 0 && irq_line != 0xFF {
            crate::net::NET_IRQ_GSI.store(irq_line, core::sync::atomic::Ordering::Relaxed);
        }
        crate::dprintln!("[virtio-net] intx pin={} line={}", irq_pin, irq_line);

        crate::dprintln!(
            "[virtio-net] init ok mac={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
        );

        Some(Self {
            rx_queue,
            tx_queue,
            rx_bufs,
            tx_bufs,
            tx_free: [true; TX_SLOTS],
            tx_slots,
            tx_pending_kick: 0,
            tx_in_flight: 0,
            mrg_rxbuf,
            rx_chain_left: 0,
            mac,
        })
    }

    fn poll_rx(&mut self) -> Option<(usize, usize)> {
        // Re-publish buffers the stack handed back while NET_DEVICE was
        // busy before harvesting new completions: the repost is deferred
        // (lock-free) from the consumer, and this is where it lands.
        self.drain_reposted();
        // Batch boundary: flush TX deferred by the previous poll pass and
        // reclaim retired TX descriptors before harvesting RX.
        self.kick_tx();
        self.reap_tx();
        let mut reposted = false;
        let mut frame = None;
        while let Some((id, len)) = self.rx_queue.try_pop_used() {
            RX_HIT.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            let buf_id = id as usize;
            if buf_id >= self.rx_bufs.len() {
                // A used id we never posted: nothing to repost.
                continue;
            }
            // Tail of a chain whose head was already dropped (the device
            // owed more buffers than the used ring showed at the time):
            // payload only, no virtio-net header - repost it unparsed.
            if self.rx_chain_left > 0 {
                self.post_rx(buf_id);
                reposted = true;
                self.rx_chain_left -= 1;
                continue;
            }
            let len = len as usize;
            let nbufs = if self.mrg_rxbuf && len >= VIRTIO_NET_HDR {
                self.rx_num_buffers(buf_id)
            } else {
                1
            };
            if nbufs > 1 {
                if let Some(total) = self.rx_chain(buf_id, len, nbufs, &mut reposted) {
                    frame = Some((buf_id, total));
                    break;
                }
                continue;
            }
            if len > VIRTIO_NET_HDR {
                frame = Some((buf_id, len));
                break;
            }
            // Malformed or empty, repost immediately (one kick for
            // the whole drain instead of one per descriptor).
            self.post_rx(buf_id);
            reposted = true;
        }
        if reposted {
            self.rx_queue.notify();
        }
        frame
    }

    /// `num_buffers` from the mergeable-RX header (LE u16 at offset 10).
    fn rx_num_buffers(&self, buf_id: usize) -> usize {
        let p = self.rx_bufs[buf_id].as_mut_ptr();
        // SAFETY: `buf_id` was range-checked by the caller and names a live
        // DMA buffer of RX_BUF_SIZE bytes. The caller also checked
        // len >= VIRTIO_NET_HDR, so the device wrote the whole header -
        // including offset 10..12 - into this buffer. The read is 2-aligned
        // (page-aligned base + 10).
        usize::from(u16::from_le(unsafe { read_volatile(p.add(10) as *const u16) }))
    }

    /// Reassemble one mergeable-RX chain in place.
    ///
    /// The head (`first`, `first_len`) was already popped by `poll_rx`;
    /// `nbufs` is its header's `num_buffers`. With MRG_RXBUF only the head
    /// carries the virtio-net header - every continuation buffer is pure
    /// payload - so the chain is reassembled by copying each continuation
    /// right after the head's bytes. Continuations are reposted as soon as
    /// they are copied: the consumer only ever holds the head. Returns the
    /// total frame length (header included), or None when the packet is
    /// dropped - too large for one RX buffer, a bogus continuation, or a
    /// chain tail that is not visible yet (the owed buffers are recorded in
    /// `rx_chain_left` and reposted unparsed by later polls, so payload can
    /// never be mistaken for a header).
    fn rx_chain(
        &mut self,
        first: usize,
        first_len: usize,
        nbufs: usize,
        reposted: &mut bool,
    ) -> Option<usize> {
        // A chain can never use more buffers than were posted.
        let nbufs = core::cmp::min(nbufs, self.rx_bufs.len());
        let dst = self.rx_bufs[first].as_mut_ptr();
        let mut total = first_len;
        let mut fits = total <= RX_BUF_SIZE;
        for i in 1..nbufs {
            let Some((id, len)) = self.rx_queue.try_pop_used() else {
                // The device has not published the whole chain yet. Drop
                // the packet, repost the head, and remember the tail so
                // later polls repost it without parsing it.
                self.rx_chain_left = nbufs - i;
                self.post_rx(first);
                *reposted = true;
                log_rx_chain_drop(nbufs - i);
                return None;
            };
            RX_HIT.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            let cont = id as usize;
            let len = len as usize;
            let usable = cont < self.rx_bufs.len() && cont != first && len <= RX_BUF_SIZE;
            if usable && fits && total + len <= RX_BUF_SIZE {
                // SAFETY: `first` and `cont` are distinct live RX DMA
                // buffers of RX_BUF_SIZE bytes. The head has not been
                // reposted yet and `cont` was just retired from the used
                // ring, so the device cannot DMA into either until the
                // reposts below; `total + len <= RX_BUF_SIZE` bounds the
                // copy inside the head buffer.
                unsafe {
                    copy_nonoverlapping(self.rx_bufs[cont].as_mut_ptr(), dst.add(total), len);
                }
                total += len;
            } else {
                fits = false;
            }
            if cont < self.rx_bufs.len() && cont != first {
                self.post_rx(cont);
                *reposted = true;
            }
        }
        if fits && total > VIRTIO_NET_HDR {
            Some(total)
        } else {
            self.post_rx(first);
            *reposted = true;
            log_rx_chain_drop(0);
            None
        }
    }

    /// Publish one RX buffer into the avail ring without kicking the device.
    fn post_rx(&mut self, buf_id: usize) {
        if buf_id < self.rx_bufs.len() {
            self.rx_queue.post_buffer(
                buf_id as u16,
                self.rx_bufs[buf_id].phys().0,
                RX_BUF_SIZE as u32,
                VIRTQ_DESC_F_WRITE,
            );
        }
    }

    /// Return every buffer the stack handed back since the last drain to the
    /// avail ring. The caller holds NET_DEVICE.
    ///
    /// `repost_rx` can run in interrupt context - the timer tick polls the
    /// net stack (`time.rs` -> `net::poll`) - where waiting for NET_DEVICE is
    /// unsafe: the interrupted frame on this CPU may be the lock's holder, so
    /// a blocking (or retrying) wait would wait on itself. It therefore only
    /// records ids in the lock-free bitmap; this is where that record becomes
    /// descriptors again. The swap is the sole consumer of a bit and setting a
    /// bit is idempotent, so even a duplicate hand-back in one generation
    /// cannot post the same buffer twice.
    fn drain_reposted(&mut self) {
        let pending = RX_REPOST_PENDING.swap(0, core::sync::atomic::Ordering::AcqRel);
        if pending == 0 {
            return;
        }
        let mut posted = 0u64;
        for buf_id in 0..core::cmp::min(self.rx_bufs.len(), u32::BITS as usize) {
            if pending & (1u32 << buf_id) != 0 {
                self.post_rx(buf_id);
                posted += 1;
            }
        }
        if posted > 0 {
            self.rx_queue.notify();
            RX_REPOST_DRAINED.fetch_add(posted, core::sync::atomic::Ordering::Relaxed);
        }
        // No bit at or above rx_bufs.len() can be set: repost_rx range-checks.
    }

    /// Reclaim every TX descriptor the device has retired.
    fn reap_tx(&mut self) {
        // At most `tx_slots` descriptors are outstanding, so the used ring
        // cannot yield more entries than that: the loop stays bounded even
        // if the device returns ids we did not publish.
        for _ in 0..self.tx_slots {
            let Some((id, _len)) = self.tx_queue.try_pop_used() else {
                break;
            };
            let slot = id as usize;
            if slot >= self.tx_slots {
                continue;
            }
            // The used entry must name a slot that is still busy. An entry
            // for an already-free slot is stale (its generation was
            // reclaimed earlier): acting on it would free the descriptor
            // that occupies the slot *now* while that one is still in
            // flight, and the next enqueue would hand the same DMA buffer
            // to two generations. Ignore it; `tx_in_flight` stays exact.
            if self.tx_free[slot] {
                log_tx_stale_used(slot);
                continue;
            }
            self.tx_free[slot] = true;
            self.tx_in_flight -= 1;
        }
    }

    /// Ring the TX doorbell once for everything published since the last kick.
    fn kick_tx(&mut self) {
        if self.tx_pending_kick > 0 {
            self.tx_queue.notify();
            self.tx_pending_kick = 0;
        }
    }

    /// Kick the ring, then wait (bounded) for a TX descriptor to retire.
    ///
    /// This stays a bounded spin, not a park: the only caller is
    /// `send_bytes`, reached from smoltcp's TX token under the net
    /// stack's `NET`/`SOCKETS` `RawSpinLock`s (`net/mod.rs` `poll_inner`
    /// holds `NET` across `iface.poll`). Parking here would sleep while
    /// holding those irqsave-capable spinlocks, and a `RawSpinLock`
    /// waiter's yield budget exhausts against a parked holder
    /// (SPIN DEADLOCK -- the BLK_DEV lesson). Converting this wait to a
    /// park needs the net stack to release its namespace locks around
    /// TX completion first, which is outside the driver. The spin is
    /// nonetheless short-lived in practice: it reaps the used ring on
    /// every iteration, so DMA progress itself ends it.
    fn wait_tx_slot(&mut self) -> Option<usize> {
        self.kick_tx();
        for _ in 0..10_000_000 {
            self.reap_tx();
            if let Some(s) = self.tx_free[..self.tx_slots].iter().position(|f| *f) {
                return Some(s);
            }
            core::hint::spin_loop();
        }
        None
    }

    fn send_bytes(&mut self, buf: &[u8]) -> bool {
        TX_ATTEMPT.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        if buf.len() + VIRTIO_NET_HDR > RX_BUF_SIZE {
            return false;
        }
        // Reclaim first: completions that arrived since the last send must
        // free their slots before we decide the ring is full.
        self.reap_tx();
        let slot = match self.tx_free[..self.tx_slots].iter().position(|f| *f) {
            Some(s) => s,
            None => match self.wait_tx_slot() {
                Some(s) => s,
                None => {
                    let n = TX_DROP.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                    if n < 8 {
                        crate::dprintln!(
                            "[virtio-net] TX DROP wait timeout len={} total_drop={}",
                            buf.len(),
                            n + 1
                        );
                    }
                    return false;
                }
            },
        };
        // The slot was free when it was picked and this whole path runs
        // under NET_DEVICE, so no used entry can have been consumed between
        // the reap above and this commit. Re-check anyway: a bookkeeping
        // bug must cost one frame, not hand one DMA buffer to two
        // generations that are in flight at once.
        if !self.tx_free[slot] {
            log_tx_stale_used(slot);
            return false;
        }
        // SAFETY: `slot` is a free TX slot, so neither the driver nor the
        // device touches tx_bufs[slot] until its descriptor is retired and
        // reaped; header+frame fit in one RX_BUF_SIZE buffer (checked
        // above) and the DMA allocation is at least that large.
        unsafe {
            core::ptr::write_bytes(self.tx_bufs[slot].as_mut_ptr(), 0, VIRTIO_NET_HDR);
            copy_nonoverlapping(
                buf.as_ptr(),
                self.tx_bufs[slot].as_mut_ptr().add(VIRTIO_NET_HDR),
                buf.len(),
            );
        }
        self.tx_queue.post_buffer(
            slot as u16,
            self.tx_bufs[slot].phys().0,
            (buf.len() + VIRTIO_NET_HDR) as u32,
            0,
        );
        self.tx_free[slot] = false;
        self.tx_in_flight += 1;
        self.tx_pending_kick += 1;
        // Kick immediately when nothing else is outstanding (there is no
        // batch to join), at the batch bound, or when the ring just filled;
        // poll_rx/repost_rx flush whatever is left at the next batch
        // boundary, and wait_tx_slot kicks before it ever spins.
        if self.tx_pending_kick >= TX_BATCH
            || self.tx_pending_kick == self.tx_in_flight
            || self.tx_free[..self.tx_slots].iter().all(|f| !*f)
        {
            self.kick_tx();
        }
        TX_OK.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        true
    }
}

pub(crate) static NET_DEVICE: SpinLock<Option<NetDevice>> = SpinLock::new(None);

// ponytail: net activity counters, printed in the 8s timer stats line.
pub static TX_ATTEMPT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub static TX_OK: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub static TX_DROP: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub static RX_HIT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

// Private diagnostics for the two "cannot happen unless the device or the
// bookkeeping lies" paths; the logs are bounded so a broken device cannot
// flood the debug console.
static TX_STALE_USED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static RX_CHAIN_DROP: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// RX buffer ids the stack handed back but that are not yet in the avail
/// ring: bit `id` set = buffer `id` waits for a repost.
///
/// This is the lock-free handoff between the consumer (`repost_rx`) and the
/// driver poll path (`drain_reposted`). A blocking repost was the alternative,
/// but the consumer can run in interrupt context, so it must never wait for
/// NET_DEVICE; and a dropped repost leaked the descriptor forever (the ring
/// shrinks until RX stalls). Recording the id has neither failure mode: the
/// next poll always drains it, and the device cannot reuse the buffer before
/// that.
static RX_REPOST_PENDING: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
/// RX buffers actually returned to the avail ring by a deferred drain
/// (diagnostic: proves the handoff did not leak).
static RX_REPOST_DRAINED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Reposts refused because the id names no RX buffer. `poll_rx` range-checks
/// every id it returns, so this stays 0 unless the bookkeeping lies.
static RX_REPOST_INVALID: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

fn log_tx_stale_used(slot: usize) {
    let n = TX_STALE_USED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    if n < 8 {
        crate::dprintln!("[virtio-net] TX stale used slot={} total={}", slot, n + 1);
    }
}

fn log_rx_repost_invalid(buf_id: usize) {
    let n = RX_REPOST_INVALID.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    if n < 8 {
        crate::dprintln!("[virtio-net] RX repost invalid buf_id={} total={}", buf_id, n + 1);
    }
}

fn log_rx_chain_drop(missing: usize) {
    let n = RX_CHAIN_DROP.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    if n < 8 {
        crate::dprintln!(
            "[virtio-net] RX chain drop missing={} total_drop={}",
            missing,
            n + 1
        );
    }
}

pub fn init() {
    if let Some(dev) = NetDevice::init() {
        *NET_DEVICE.lock() = Some(dev);
    } else {
        crate::dprintln!("[virtio-net] init FAILED or not present");
    }
}

pub fn poll_rx() -> Option<(usize, usize)> {
    let mut g = NET_DEVICE.try_lock()?;
    let dev = g.as_mut()?;
    dev.poll_rx()
}

/// Hand an RX buffer back once the stack copied its frame out.
///
/// Never waits for NET_DEVICE: the caller (`VirtioRxToken::consume`) can be
/// reached from the timer tick in interrupt context, where the interrupted
/// frame on this CPU may hold the lock. The id is recorded lock-free and the
/// poll path re-publishes it; when the lock happens to be free the drain runs
/// right here, so the common case is unchanged (including the TX flush).
pub fn repost_rx(buf_id: usize) {
    if buf_id >= RX_BUFS {
        log_rx_repost_invalid(buf_id);
        return;
    }
    RX_REPOST_PENDING.fetch_or(1u32 << buf_id, core::sync::atomic::Ordering::Release);
    // Opportunistic drain, never a wait. On contention the next poll_rx
    // drains instead - at the latest the next timer tick.
    if let Some(mut g) = NET_DEVICE.try_lock() {
        if let Some(dev) = g.as_mut() {
            dev.drain_reposted();
            // The consumer calls this right after the stack processed the
            // frame: any reply it transmitted is still pending, so this is
            // also the batch boundary that flushes it.
            dev.kick_tx();
        }
    }
}

/// Deferred-repost diagnostics: (buffers drained back into the ring, ids
/// refused as out of range, buffers still waiting to be drained).
pub fn rx_repost_stats() -> (u64, u64, u32) {
    (
        RX_REPOST_DRAINED.load(core::sync::atomic::Ordering::Relaxed),
        RX_REPOST_INVALID.load(core::sync::atomic::Ordering::Relaxed),
        RX_REPOST_PENDING
            .load(core::sync::atomic::Ordering::Relaxed)
            .count_ones(),
    )
}

pub fn with_rx_buf<R, F: FnOnce(&mut [u8]) -> R>(buf_id: usize, f: F) -> Option<R> {
    let mut g = NET_DEVICE.try_lock()?;
    let dev = g.as_mut()?;
    let buf = dev.rx_bufs.get_mut(buf_id)?;
    // SAFETY: `buf` is a live DMA allocation of buf.len() bytes owned by
    // the driver. `buf_id` was retired from the RX used ring and has not
    // been reposted, so the device does not DMA into it; NET_DEVICE is
    // held across the closure, so it cannot be reposted or reused
    // underneath the slice.
    Some(f(unsafe { core::slice::from_raw_parts_mut(buf.as_mut_ptr(), buf.len()) }))
}

pub fn poll() -> Option<&'static [u8]> {
    None
}

pub fn send(buf: &[u8]) -> bool {
    let mut g = match NET_DEVICE.try_lock() {
        Some(g) => g,
        None => {
            let n = TX_DROP.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            if n < 8 {
                crate::dprintln!("[virtio-net] TX DROP device locked len={} total_drop={}", buf.len(), n + 1);
            }
            return false;
        }
    };
    let Some(dev) = g.as_mut() else { return false };
    dev.send_bytes(buf)
}

pub fn mac() -> Option<[u8; 6]> {
    NET_DEVICE.lock().as_ref().map(|d| d.mac)
}

