use core::ptr::{copy_nonoverlapping, read_volatile};
use core::sync::atomic::{fence, AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};

use alloc::vec::Vec;

use shared::memory::address::VirtAddr;

use crate::arch::x86_64::pci::find_device;

use super::{
    find_cap, CommonCfg, DmaBuf, VirtQueue, CAP_COMMON_CFG, CAP_DEVICE_CFG, CAP_ISR_CFG, CAP_NOTIFY_CFG, REG_DEVICE_FEATURE,
    REG_DEVICE_FEATURE_SELECT, REG_DEVICE_STATUS, REG_DRIVER_FEATURE, REG_DRIVER_FEATURE_SELECT,
    MAX_INFLIGHT, REG_QUEUE_ENABLE, REG_QUEUE_SELECT, REG_QUEUE_SIZE, STATUS_ACKNOWLEDGE, STATUS_DRIVER, STATUS_DRIVER_OK,
    STATUS_FEATURES_OK, VIRTQ_DESC_F_WRITE, VIRTIO_DEVICE_BLOCK, VIRTIO_DEVICE_BLOCK_LEGACY,
    VIRTIO_VENDOR_ID,
};

const SECTOR_SIZE: u64 = 512;

/// Reserved `PendingBlock::IoWait` ring key for virtio-blk completion.
///
/// No blk waiter parks on it any more: `IoWait` has no deadline arm
/// (`PendingBlock::deadline` is None, so the timer wheel cannot expire
/// it), and its only wake source is one evaluation of the INTx peek --
/// a single lost peek/delivery would strand the `BLK_DEV` holder
/// forever (the ffh_v8/v10b quiesce). The wait loops park bounded
/// `Sleep` slices instead; the INTx handler wakes them via
/// `blk_drain_orphans` -> `wake_parked_sleep`. The handler still calls
/// `wake_io_waiters(BLK_IOWAIT_KEY)`, which is a no-op while nothing
/// parks here. The key stays reserved and collision-free: io_uring's
/// IoWait keys are SQ-ring physical frame addresses (far below 2^48 on
/// any supported machine), never `u64::MAX - 1`.
pub const BLK_IOWAIT_KEY: u64 = u64::MAX - 1;

/// INTx plumbing (mirrors virtio-net in net/mod.rs): ISR config base
/// (reading it acks the device), captured PCI INTx GSI, and the
/// verified-route flag. The route flag is advisory: the wait loops park
/// bounded Sleep slices regardless of it (see `io_legacy`).
/// The used-ring peek triple (base/size/last_used) is published here
/// because the INTx handler cannot take `BLK_DEV`: the parked `io()`
/// thread itself holds `BLK_DEV` across the transfer, so a handler
/// `try_lock` would fail in exactly the case that needs the wake.
/// `BLK_LAST_USED` lags the real index only between a consumption in
/// `io()` and its publish store, which can at worst produce a spurious
/// wake (the woken loop re-checks under `BLK_DEV` and re-parks).
pub static BLK_ISR_BASE: AtomicU64 = AtomicU64::new(0);
pub static BLK_IRQ_GSI: AtomicU8 = AtomicU8::new(0xFF);
pub static BLK_INTX_ROUTED: AtomicBool = AtomicBool::new(false);
static BLK_USED_BASE: AtomicU64 = AtomicU64::new(0);
static BLK_QUEUE_SIZE: AtomicU32 = AtomicU32::new(0);
static BLK_LAST_USED: AtomicU32 = AtomicU32::new(0);
/// Bitmask of descriptor heads submitted but not yet harvested
/// (bit `h` = head `h` outstanding; heads are 0 legacy or an
/// `alloc_head` id < `MAX_INFLIGHT`). Written only by the thread
/// holding `BLK_DEV` (submit/harvest), read lock-free by the INTx
/// peek. The peek is advisory: a stale bit yields a spurious wake
/// (the waiter re-checks under `BLK_DEV` and re-parks), and a raced
/// clear can only suppress a wake for an entry already harvested,
/// whose completion the waiter has therefore already observed.
static BLK_OUTSTANDING_HEADS: AtomicU32 = AtomicU32::new(0);

/// Tid of the thread currently parked in the bounded completion wait
/// (`WaiterSlotGuard`), read by the INTx service path
/// (`blk_drain_orphans`) to wake it early.
///
/// The wait loops park on `Sleep` slices (which always expire on the
/// timer wheel), and the handler turns the completion interrupt into an
/// immediate wake instead of waiting out the slice. 0 = nobody waiting.
/// A stale value (waiter killed between publish and clear) can never
/// match a live thread: tids are monotonic and never reused.
pub static BLK_WAITER_TID: AtomicU64 = AtomicU64::new(0);

/// Throughput counters behind the `[blk]` diag line (see
/// `blk_diag_line`). Atomics because the INTx side and diag readers
/// observe them without `BLK_DEV`; every writer already holds it.
///
/// - `BLK_REQUESTS`: descriptor chains submitted (one per device
///   request -- a 512-byte legacy chunk and a 64 KiB batched fill both
///   count 1).
/// - `BLK_REQUEST_BYTES`: sum of the data-descriptor lengths of those
///   requests, so `BLK_REQUEST_BYTES / BLK_REQUESTS` is the mean bytes
///   per request -- the number the batching is supposed to raise.
/// - `BLK_PARK_ROUNDS`: bounded `Sleep` parks entered while waiting for
///   a completion (both the legacy and the pipelined wait loops).
/// - `BLK_RA_FILLS`: requests issued to fill the sequential read-ahead
///   window; `BLK_RA_HIT_BYTES`: bytes served from that window without
///   any device request.
pub static BLK_REQUESTS: AtomicU64 = AtomicU64::new(0);
pub static BLK_REQUEST_BYTES: AtomicU64 = AtomicU64::new(0);
pub static BLK_PARK_ROUNDS: AtomicU64 = AtomicU64::new(0);
pub static BLK_RA_FILLS: AtomicU64 = AtomicU64::new(0);
pub static BLK_RA_HIT_BYTES: AtomicU64 = AtomicU64::new(0);

/// Requests between automatic `[blk]` diag lines in `diag` builds.
#[cfg(feature = "diag")]
const BLK_DIAG_EVERY: u64 = 1024;

/// Record one submitted request of `bytes` data.
fn note_blk_request(bytes: usize) {
    let _n = BLK_REQUESTS.fetch_add(1, Ordering::Relaxed) + 1;
    BLK_REQUEST_BYTES.fetch_add(bytes as u64, Ordering::Relaxed);
    #[cfg(feature = "diag")]
    if _n % BLK_DIAG_EVERY == 0 {
        blk_diag_line();
    }
}

/// Record one bounded park round in a completion wait loop.
fn note_blk_park() {
    BLK_PARK_ROUNDS.fetch_add(1, Ordering::Relaxed);
}

/// Print the `[blk]` throughput counters: requests, parks, mean request
/// size and read-ahead effectiveness. Emitted every `BLK_DIAG_EVERY`
/// requests in `diag` builds; also callable directly (tests, dumps).
/// `park_milli` is parks per 1000 requests.
pub fn blk_diag_line() {
    let req = BLK_REQUESTS.load(Ordering::Relaxed);
    let parks = BLK_PARK_ROUNDS.load(Ordering::Relaxed);
    let bytes = BLK_REQUEST_BYTES.load(Ordering::Relaxed);
    let fills = BLK_RA_FILLS.load(Ordering::Relaxed);
    let hit = BLK_RA_HIT_BYTES.load(Ordering::Relaxed);
    let avg = bytes.checked_div(req).unwrap_or(0);
    let park_milli = parks.saturating_mul(1000).checked_div(req).unwrap_or(0);
    crate::dprintln!(
        "[blk] req={} parks={} park_milli={} avg_req={} ra_fills={} ra_hit_mib={}",
        req, parks, park_milli, avg, fills, hit >> 20
    );
}

fn mark_blk_outstanding(head: u16) {
    if head < 32 {
        BLK_OUTSTANDING_HEADS.fetch_or(1u32 << head, Ordering::Relaxed);
    }
}

fn clear_blk_outstanding(head: u16) {
    if head < 32 {
        BLK_OUTSTANDING_HEADS.fetch_and(!(1u32 << head), Ordering::Relaxed);
    }
}

/// Publish the queue's consumed-used index for the handler peek.
/// Called from `io_legacy`/`wait_head` after every consumption.
fn publish_blk_last_used(queue: &VirtQueue) {
    BLK_LAST_USED.store(u32::from(queue.last_used), Ordering::Relaxed);
}

/// Lock-free completion peek for the INTx handler: true when the
/// device-written used index has moved past the last consumed entry and
/// that entry's id is any outstanding head (legacy head 0, or an
/// allocated pipelined head still recorded in `BLK_OUTSTANDING_HEADS`)
/// (mirrors the used-ring reads in `VirtQueue::try_wait_for`,
/// minus consumption). Race is benign by construction: a false positive
/// wakes the waiter to a re-check that re-parks; a false negative cannot
/// stick because a completion landing after the peek re-asserts the
/// level-triggered INTx line and fires the handler again. The used
/// ring is device-written DMA reached via the HHDM mapping published
/// at init; volatile reads only, no consumption, no locks.
pub fn blk_completion_peek() -> bool {
    let base = BLK_USED_BASE.load(Ordering::Relaxed);
    let size = BLK_QUEUE_SIZE.load(Ordering::Relaxed);
    if base == 0 || size == 0 {
        return false;
    }
    let expected = BLK_LAST_USED.load(Ordering::Relaxed);
    // SAFETY: base/size are the used-ring DMA virt addr and the
    // validated power-of-two queue size published by VirtioBlk::init
    // before the route is armed; reads are volatile, nothing consumed.
    let used_idx = u32::from(unsafe { core::ptr::read_volatile((base + 2) as *const u16) });
    if used_idx == expected {
        return false;
    }
    fence(Ordering::Acquire);
    let slot = (expected & (size - 1)) as usize;
    let id = unsafe { core::ptr::read_volatile((base + 4 + (slot as u64) * 8) as *const u32) };
    let id = id as u16;
    if id >= 32 {
        return false;
    }
    let mask = BLK_OUTSTANDING_HEADS.load(Ordering::Relaxed);
    (mask >> id) & 1 == 1
}

/// Drain orphaned used-ring completions (INTx storm guard, called
/// from the IRQ handler): a completion whose waiter timed out (or
/// exited) sits in the used ring forever, and the level-triggered
/// INTx line re-fires the handler endlessly -- measured as CPU0
/// pinned in the blk INTx handler for 200s+ after the Firefox wrapper
/// died (v103). Consumption needs BLK_DEV exclusivity vs the
/// transfer path, so this is try_lock-only: when a transfer owns
/// the device the waiter consumes its own completions (no orphan
/// can exist mid-transfer since completion-matching is per-head);
/// when idle, consume everything pending (pipelined heads via
/// try_wait_for into the retired FIFO, then legacy head-0 entries)
/// so the line deasserts. Bounded by queue size.
///
/// Also the IRQ-side wake for the bounded completion park: when the
/// used ring has a completion for an outstanding head, deposit the
/// `Sleep` waiter's tid (`BLK_WAITER_TID`) in a deferred-wake slot
/// (`request_deferred_wake`) so the idle service resumes it without
/// waiting out its slice. Lock-free and SCHEDULER-free by design
/// (AGENTS §1 COM1 deferred-wake discipline); spurious by construction
/// (the peek races the waiter's own consumption) and harmless: the
/// woken loop re-checks the ring under BLK_DEV and re-parks. Runs
/// before the try_lock drain so a parked holder still gets its wake.
pub fn blk_drain_orphans() {
    if blk_completion_peek() {
        let tid = BLK_WAITER_TID.load(Ordering::Relaxed);
        crate::tasks::request_deferred_wake(tid);
    }
    let Some(mut guard) = BLK_DEV.try_lock() else {
        return;
    };
    let Some(dev) = guard.as_mut() else {
        return;
    };
    // Quarantined requests first: consuming their completion here is what
    // returns the slot to service (`drain_quarantine` drops the entry and
    // clears the outstanding bit), so the drains below cannot consume that
    // completion first and leave the quarantine unobservable.
    dev.drain_quarantine();
    let bits = BLK_OUTSTANDING_HEADS.load(Ordering::Relaxed);
    for head in 1..32u16 {
        if (bits >> head) & 1 == 1 {
            if dev.queue.try_wait_for(head).is_some() {
                clear_blk_outstanding(head);
            }
        }
    }
    for _ in 0..128 {
        match dev.queue.try_wait() {
            Some(Ok(_)) => clear_blk_outstanding(0),
            Some(Err(_)) => continue,
            None => break,
        }
    }
    publish_blk_last_used(&dev.queue);
}

/// Exit-teardown force-release: if the dying thread holds BLK_DEV
/// (transfer guard abandoned by the divergent exit path -- guards
/// in syscall frames never drop), release it so the device and the
/// INTx drain path are not wedged forever (v147 FF freeze class).
pub fn release_blkdev_if_holder(tid: u64) {
    // A waiter killed while parked never runs its guard's Drop: clear its
    // publication so the INTx path stops queueing wakes for a dead tid.
    // CAS on the dying tid -- a later holder has a different (never
    // reused) tid, so this can never clobber a live waiter.
    let _ = BLK_WAITER_TID.compare_exchange(tid, 0, Ordering::Relaxed, Ordering::Relaxed);
    BLK_DEV.release_if_holder(tid);
}

/// Route the virtio-blk INTx line through the shared-IRQ registry.
///
/// A GSI has exactly one IOAPIC redirection entry, so when another device
/// already owns the line (QEMU wires virtio-net and virtio-blk to GSI 11)
/// this joins that vector instead of overwriting it -- the old
/// last-writer-wins route left the first device's handler dead
/// (artifacts/blk-timeout-rca/RCA.md H5). Joining only appends this device's
/// chain member; the entry's vector/polarity/trigger belong to the first
/// requester and are never rewritten. On any failure the line is left as it
/// was (never masked here -- it may belong to another device) and the
/// Sleep-slice park path covers blk.
pub fn route_blk_interrupt() {
    let gsi = BLK_IRQ_GSI.load(Ordering::Relaxed);
    if gsi == 0xFF {
        return;
    }
    let maxr = crate::arch::x86_64::ioapic::ioapic_max_redirection_entries();
    if u32::from(gsi) >= maxr {
        crate::dprintln!("[virtio-blk] intx gsi={} out of range (maxr={}); sleep-slice poll only", gsi, maxr);
        return;
    }
    let dest = crate::arch::x86_64::apic::lapic_id() as u8;
    let Some(vector) = crate::arch::x86_64::ioapic::ioapic_request_shared_irq(
        gsi,
        crate::interrupts::BLK_INTERRUPT_ID,
        dest,
        crate::arch::x86_64::ioapic::Polarity::ActiveLow,
        crate::arch::x86_64::ioapic::TriggerMode::Level,
    ) else {
        crate::dprintln!(
            "[virtio-blk] intx gsi={} has no joinable shared vector; sleep-slice poll only",
            gsi
        );
        return;
    };
    if !crate::interrupts::register_shared_irq_handler(vector, crate::interrupts::virtio_blk_irq) {
        crate::dprintln!(
            "[virtio-blk] intx vec={:#x} shared chain full; sleep-slice poll only",
            vector
        );
        return;
    }
    let back = crate::arch::x86_64::ioapic::ioapic_get_redirection(gsi);
    if back.vector == vector && !back.masked {
        BLK_INTX_ROUTED.store(true, Ordering::Relaxed);
        crate::dprintln!("[virtio-blk] intx routed gsi={} vec={:#x}", gsi, vector);
    } else {
        crate::dprintln!(
            "[virtio-blk] intx route verify failed gsi={} vec={:#x} (got {:?}); sleep-slice poll only",
            gsi,
            vector,
            back
        );
    }
}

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

/// Maximum pipelined chunks per batch (see the design note on
/// `transfer`). Each chunk is a 3-descriptor chain, so depth 4 needs
/// 12 descriptor slots -- within `MAX_INFLIGHT` (16) and any queue
/// sized >= 12; shallower queues get a smaller effective depth.
pub const BLK_PIPELINE_DEPTH: usize = 4;

/// Master gate for intra-transfer pipelining. `false` restores the
/// exact legacy single-flight path (`io_legacy`, head 0, slot 0) for
/// every chunk -- the A/B switch if the pipelined path ever misbehaves.
/// Currently FALSE: the pipelined path wedged a holder under
/// correctness_probe (BLK_DEV waiter exhausted its RawSpinLock
/// budget at block.rs read_sectors, holder parked mid-batch) on the
/// first merged-tree run — runtime-unproven, keep off until the
/// completion-matching race is pinned (verifier caveat at merge).
pub const BLK_PIPELINE_ENABLED: bool = false;

/// One pipelining slot: its own request header (status byte at +16)
/// and its own 64 KiB data bounce buffer. Per-slot DMA is what makes
/// the pipelining sound: the device may be writing slot A's data
/// while the CPU harvests slot B, and no completion can be published
/// against the wrong buffer.
struct BlkSlot {
    header_dma: DmaBuf,
    data_dma: DmaBuf,
}

impl BlkSlot {
    fn new() -> Option<Self> {
        Some(Self {
            header_dma: DmaBuf::new(4096)?,
            data_dma: DmaBuf::new(65536)?,
        })
    }
}

/// A submitted chunk awaiting harvest (plain data, `Copy` so a batch
/// fits in a stack array; the authoritative per-chunk state is the
/// slot's DMA buffers plus this head id).
#[derive(Clone, Copy)]
struct InFlight {
    slot: usize,
    head: u16,
    buf_offset: usize,
    chunk_len: usize,
}

/// One timed-out request whose completion has not been observed yet.
///
/// A timeout means the device may still own the descriptor chain rooted
/// at `head` and may still DMA into the slot's header/bounce buffers.
/// Releasing the head (or reusing the slot) would let a later request
/// overwrite that memory while the device writes into it, and the late
/// completion would then corrupt an unrelated request. Instead the pair
/// is recorded here: the head stays `in_flight` (so `alloc_head` skips
/// it), the outstanding bit stays set (the INTx peek uses it), and the
/// slot is skipped by every submit path until `drain_quarantine` observes
/// the head's completion -- `try_wait_for`/`try_wait` release the head as
/// part of that consume -- or the device is reset. `head == 0` is the
/// legacy single-flight chain; its slot is always 0.
#[derive(Clone, Copy)]
struct Quarantine {
    head: u16,
    slot: usize,
}

/// Sequential read-ahead window, in bytes. Equal to a slot's bounce
/// buffer, so one window fill is exactly one virtio request (the
/// 3-descriptor chain header + data + status already supports it).
const RA_WINDOW: usize = 65536;

/// Tiny sequential read cache in front of the request path.
///
/// The VFS and the mmap fault path hand the driver one 512-byte sector at
/// a time through a stack bounce buffer (`fs/vfs.rs`, `memory/filemmap.rs`,
/// both outside this driver), so a 4 KiB page used to become eight
/// synchronous requests, each with its own completion wait. That caller
/// shape cannot be changed from here, so the driver coalesces instead:
/// once a reader is sequential (the next request starts where the last
/// one ended, or continues the cached window), one 64 KiB request fills
/// the window and the following sector reads are served from it with no
/// device round trip at all.
///
/// Correctness: all disk access is serialized by `BLK_DEV`, so the cache
/// is only ever touched under `&mut VirtioBlk`. Any write through the
/// driver invalidates it (`write_sectors`), and the device is the only
/// writer, so a cached sector can never be stale. A fill is a normal
/// `transfer` -- failures leave the window invalid (len 0) rather than
/// serving partial data.
struct ReadAhead {
    data: Vec<u8>,
    start_sector: u64,
    len: usize,
    last_end_sector: u64,
    have_last: bool,
}

impl ReadAhead {
    fn new() -> Self {
        let mut data = Vec::new();
        data.resize(RA_WINDOW, 0u8);
        Self {
            data,
            start_sector: 0,
            len: 0,
            last_end_sector: 0,
            have_last: false,
        }
    }

    /// Drop the window and the sequential history (a write happened).
    fn invalidate(&mut self) {
        self.len = 0;
        self.have_last = false;
    }

    /// True when `out` for `sector` lies entirely inside the window.
    fn try_serve(&self, sector: u64, out: &mut [u8]) -> bool {
        if self.len == 0 || sector < self.start_sector {
            return false;
        }
        let Some(off) = (sector - self.start_sector).checked_mul(SECTOR_SIZE) else {
            return false;
        };
        let Ok(off) = usize::try_from(off) else {
            return false;
        };
        if off.checked_add(out.len()).map_or(true, |end| end > self.len) {
            return false;
        }
        out.copy_from_slice(&self.data[off..off + out.len()]);
        true
    }

    /// Remember where this (successful) read ended for sequential
    /// detection of the next one.
    fn note_read(&mut self, sector: u64, len: usize) {
        self.last_end_sector = sector + (len / SECTOR_SIZE as usize) as u64;
        self.have_last = true;
    }
}

pub struct VirtioBlk {
    queue: VirtQueue,
    /// `slots[0]` doubles as the legacy single-flight buffers;
    /// `slots[1..]` exist only for pipelining. Fewer than
    /// `BLK_PIPELINE_DEPTH` slots is fine (DMA allocation is
    /// best-effort past the first): depth degrades gracefully and
    /// a single slot is exactly the pre-pipelining device.
    slots: Vec<BlkSlot>,
    /// Timed-out requests awaiting their (possibly late) completion,
    /// keyed by slot: a quarantined slot is never resubmitted, so at most
    /// one entry per slot can exist. Entries are dropped only when the
    /// completion is consumed (which releases the head) -- a device reset
    /// would be the only other legitimate clear.
    quarantined: [Option<Quarantine>; BLK_PIPELINE_DEPTH],
    capacity: u64,
    /// Sequential read-ahead in front of the request path (see `ReadAhead`).
    ra: ReadAhead,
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

        // Interrupt plumbing (mirrors virtio-net INTx): capture the ISR
        // config base (reading it in the handler acks the device), the
        // PCI INTx pin/line, and the used-ring peek triple. Routing
        // happens in route_blk_interrupt after IOAPIC init (main.rs);
        // until then io() uses the Sleep-slice/spin fallbacks.
        if let Some(isr_cap) = find_cap(&addr, CAP_ISR_CFG) {
            if let Some(bar) = get_bar(isr_cap.bar) {
                BLK_ISR_BASE.store(bar.0 + u64::from(isr_cap.offset), Ordering::Relaxed);
            }
        }
        let pin_line = unsafe { addr.read_config_u32(0x3C) };
        let (irq_line, irq_pin) = ((pin_line & 0xFF) as u8, ((pin_line >> 8) & 0xFF) as u8);
        if irq_pin != 0 && irq_line != 0 && irq_line != 0xFF {
            BLK_IRQ_GSI.store(irq_line, Ordering::Relaxed);
        }
        BLK_USED_BASE.store(queue.used.virt_addr().0, Ordering::Relaxed);
        BLK_QUEUE_SIZE.store(u32::from(queue.size), Ordering::Relaxed);
        publish_blk_last_used(&queue);
        crate::dprintln!("[virtio-blk] intx pin={} line={}", irq_pin, irq_line);

        // Per-slot buffers, allocated best-effort past the first so a
        // fragmented early-boot buddy heap degrades depth instead of
        // failing the device probe. (DmaBuf has no Drop/free, so a
        // slot that fails part-way leaks its first buffer -- the same
        // leak-on-probe-failure shape the old two-buffer init had.)
        let mut slots: Vec<BlkSlot> = Vec::new();
        for _ in 0..BLK_PIPELINE_DEPTH {
            match BlkSlot::new() {
                Some(slot) => slots.push(slot),
                None => break,
            }
        }
        if slots.is_empty() {
            return None;
        }

        // Capacity lives at device-config +0; read as two u32s to stay aligned.
        let cap_lo = unsafe { read_volatile(device_cfg.0 as *const u32) };
        let cap_hi = unsafe { read_volatile((device_cfg.0 + 4) as *const u32) };
        let capacity = (u64::from(cap_hi) << 32) | u64::from(cap_lo);

        crate::dprintln!(
            "[blk] queue_size={} slots={} ra_window={}",
            queue.queue_size(),
            slots.len(),
            RA_WINDOW
        );

        Some(Self {
            queue,
            slots,
            quarantined: [None; BLK_PIPELINE_DEPTH],
            capacity,
            ra: ReadAhead::new(),
        })
    }

    pub fn capacity(&self) -> u64 {
        self.capacity
    }

    /// True when `slot` timed out and its late completion has not been
    /// observed: the device may still DMA into it, so it is out of service.
    fn slot_quarantined(&self, slot: usize) -> bool {
        self.quarantined.iter().flatten().any(|q| q.slot == slot)
    }

    /// Slots usable right now (quarantined slots are out of service).
    fn free_slot_count(&self) -> usize {
        (0..self.slots.len())
            .filter(|&s| !self.slot_quarantined(s))
            .count()
    }

    /// The `nth` usable slot in index order, if any.
    fn nth_free_slot(&self, nth: usize) -> Option<usize> {
        (0..self.slots.len())
            .filter(|&s| !self.slot_quarantined(s))
            .nth(nth)
    }

    /// Record that `slot`'s request on `head` timed out. The head is left
    /// `in_flight` and the outstanding bit set; only `drain_quarantine`
    /// (on completion) may put the pair back into service.
    fn quarantine_slot(&mut self, slot: usize, head: u16) {
        let entry = Quarantine { head, slot };
        for i in 0..self.quarantined.len() {
            if let Some(q) = self.quarantined[i] {
                if q.slot == slot {
                    self.quarantined[i] = Some(entry);
                    return;
                }
            }
        }
        for i in 0..self.quarantined.len() {
            if self.quarantined[i].is_none() {
                self.quarantined[i] = Some(entry);
                return;
            }
        }
    }

    /// Harvest completions for quarantined requests and return how many
    /// slots are still quarantined. Called at the top of every `transfer` /
    /// `io_legacy_chunk` (under `&mut self`, i.e. under `BLK_DEV`) and from
    /// the IRQ orphan drain when it owns the device. Never parks.
    ///
    /// A quarantine is dropped exactly when its head's used-ring entry is
    /// consumed: `try_wait_for` (head > 0) / `try_wait` (head 0) release
    /// the head as part of that consume, so the slot and head only return
    /// to service after the device is provably done with them. The late
    /// completion's payload is discarded -- the original request already
    /// returned a timeout error, and delivering its data now would be a
    /// fake success. Non-matching completions met on the way stay in the
    /// retired FIFO for the pipelined heads (head-0 entries are dropped by
    /// `record_retired`), so a legacy completion consumed while draining a
    /// pipelined head can leave the legacy quarantine unobservable -- it
    /// then stays quarantined forever: a depth leak, never a reuse.
    fn drain_quarantine(&mut self) -> usize {
        // Pipelined heads first: their consume preserves other entries.
        for i in 0..self.quarantined.len() {
            let Some(q) = self.quarantined[i] else {
                continue;
            };
            if q.head == 0 {
                continue;
            }
            if self.queue.try_wait_for(q.head).is_some() {
                clear_blk_outstanding(q.head);
                self.quarantined[i] = None;
            }
        }
        // Legacy head 0 last: `try_wait` recognises only id 0 and consumes
        // whatever entry is next (a foreign id is reported as Err after
        // being consumed), so give the pipelined entries the first chance.
        for i in 0..self.quarantined.len() {
            let Some(q) = self.quarantined[i] else {
                continue;
            };
            if q.head != 0 {
                continue;
            }
            if matches!(self.queue.try_wait(), Some(Ok(_))) {
                clear_blk_outstanding(0);
                self.quarantined[i] = None;
            }
        }
        publish_blk_last_used(&self.queue);
        self.quarantined.iter().flatten().count()
    }

    pub fn read_sector(&mut self, sector: u64, out: &mut [u8]) -> Result<(), &'static str> {
        self.read_sectors(sector, out)
    }

    pub fn write_sector(&mut self, sector: u64, data: &[u8]) -> Result<(), &'static str> {
        self.write_sectors(sector, data)
    }

    pub fn read_sectors(&mut self, sector: u64, out: &mut [u8]) -> Result<(), &'static str> {
        let sec_sz = SECTOR_SIZE as usize;
        if out.len() % sec_sz != 0 {
            return Err("buffer size not a multiple of sector size");
        }
        let total_sectors = (out.len() / sec_sz) as u64;
        if sector + total_sectors > self.capacity {
            return Err("sector out of range");
        }
        if out.is_empty() {
            return Ok(());
        }
        // Read-ahead hit: the whole request is already in the window.
        if self.ra.try_serve(sector, out) {
            BLK_RA_HIT_BYTES.fetch_add(out.len() as u64, Ordering::Relaxed);
            self.ra.note_read(sector, out.len());
            return Ok(());
        }
        // Miss. A sequential reader (next request starts where the last
        // ended, or continues the window) gets one full-window fill --
        // exactly one virtio request -- instead of one request per
        // caller chunk; anything else fetches exactly what was asked so
        // random small reads do not over-fetch.
        let sequential = self.ra.have_last && sector == self.ra.last_end_sector;
        let continuing =
            self.ra.len != 0 && sector == self.ra.start_sector + (self.ra.len / sec_sz) as u64;
        let mut fetch = out.len();
        if (sequential || continuing) && out.len() <= RA_WINDOW {
            fetch = RA_WINDOW;
        }
        let remaining = ((self.capacity - sector) as usize).saturating_mul(sec_sz);
        fetch = fetch.min(remaining);
        fetch -= fetch % sec_sz;
        if fetch > out.len() {
            self.ra.len = 0;
            let ptr = self.ra.data.as_mut_ptr();
            // SAFETY: `ptr` is the RA window (RA_WINDOW bytes, `fetch`
            // <= RA_WINDOW) and the read path writes at most `fetch`
            // bytes through it (see `transfer`).
            self.transfer(true, sector, ptr, fetch)?;
            self.ra.start_sector = sector;
            self.ra.len = fetch;
            BLK_RA_FILLS.fetch_add(1, Ordering::Relaxed);
            if !self.ra.try_serve(sector, out) {
                // Cannot happen: the window starts at `sector` and holds
                // at least `out.len()` bytes. Fail safe rather than serve
                // garbage.
                self.ra.len = 0;
                return Err("blk read-ahead fill did not cover request");
            }
            self.ra.note_read(sector, out.len());
            return Ok(());
        }
        // SAFETY: `out` is valid for `out.len()` bytes for the whole
        // call; the read path writes through the pointer, the write
        // path never does (see `transfer`).
        self.transfer(true, sector, out.as_mut_ptr(), out.len())?;
        self.ra.note_read(sector, out.len());
        Ok(())
    }

    pub fn write_sectors(&mut self, sector: u64, data: &[u8]) -> Result<(), &'static str> {
        let sec_sz = SECTOR_SIZE as usize;
        if data.len() % sec_sz != 0 {
            return Err("data size not a multiple of sector size");
        }
        let total_sectors = (data.len() / sec_sz) as u64;
        if sector + total_sectors > self.capacity {
            return Err("sector out of range");
        }
        // A write may change any sector the read-ahead window holds:
        // drop it before the device sees the new data (also on error --
        // a partial write leaves the window untrustworthy either way).
        self.ra.invalidate();
        // SAFETY: `data` is valid for `data.len()` bytes for the
        // whole call; the write path only reads through the pointer.
        self.transfer(false, sector, data.as_ptr().cast_mut(), data.len())
    }

    /// Pipelined transfer core (read and write share one engine).
    ///
    /// Design (option A -- intra-transfer only): the caller still
    /// holds `BLK_DEV` across the whole multi-chunk transfer
    /// (block.rs, untouched), so `&mut self` exclusivity already
    /// proves no other thread can touch the queue, a slot, or a
    /// head. Pipelining therefore needs no lock restructuring and
    /// no caller changes: it only overlaps device work *within*
    /// this one call.
    ///
    /// Batching: submit up to `depth` chunks back-to-back (one
    /// doorbell kick per `push_at`), then harvest them in submit
    /// order. Each chunk owns a slot (header + bounce buffer, see
    /// `BlkSlot`) and a descriptor head from `alloc_head`; harvest
    /// polls that head specifically (`try_wait_for`), so completions
    /// arriving out of order are parked in the queue's retired FIFO
    /// and picked up when their turn comes -- never matched against
    /// the wrong buffer. Refilling a harvested slot immediately
    /// (sliding window instead of batches) would remove the
    /// between-batch doorbell bubble; batches keep one obvious
    /// invariant instead -- a slot/head is only touched between its
    /// submit and its harvest, and a batch is fully harvested
    /// (retired FIFO empty) before any legacy head-0 chunk runs.
    ///
    /// Fallback: `BLK_PIPELINE_ENABLED == false`, effective depth
    /// < 2 (few slots / small queue), or descriptor allocation
    /// failing with nothing outstanding all run the legacy
    /// single-flight loop (`io_legacy_chunk` -> head 0 + slot 0),
    /// the pre-pipelining behaviour unchanged.
    ///
    /// Errors/timeout: the batch deadline is `IO_TIMEOUT_TICKS`
    /// from the last successful harvest (progress extends it, so a
    /// live device never false-times-out where the old per-chunk
    /// budget passed; a wedged device fails 5 s after last progress
    /// with the same "virtio device timeout"). On error no new
    /// chunks are submitted; already-submitted chunks are drained
    /// (harvested, or on timeout quarantined: the head is NOT
    /// released and its slot is NOT reused until the late
    /// completion is observed by `drain_quarantine` or the device
    /// is reset -- a late completion is discarded, never delivered)
    /// and the first error is returned. Reads copy out only after
    /// the slot's status byte checks OK, exactly as before.
    ///
    /// SAFETY (`buf`): valid for `total_len` bytes for the call
    /// (wrappers pass their slice's pointer/len); reads write
    /// through it, writes only read through it.
    fn transfer(
        &mut self,
        read: bool,
        start_sector: u64,
        buf: *mut u8,
        total_len: usize,
    ) -> Result<(), &'static str> {
        if total_len == 0 {
            return Ok(());
        }
        // Return timed-out slots to service first: a slot stays unusable
        // until its late completion is observed, so this also shrinks the
        // batch depth below by however many remain quarantined.
        self.drain_quarantine();
        let sec_sz = SECTOR_SIZE as usize;
        let max_chunk = self.slots[0].data_dma.len();
        // Effective depth: each chain takes 3 descriptors from the
        // in-flight bitmap (`MAX_INFLIGHT`), whose allocatable indices
        // are 1..min(queue_size, MAX_INFLIGHT) (head 0 is the legacy
        // chain, never allocated). Depth < 2 is not worth pipelining.
        // Quarantined slots are out of service, so they reduce the depth
        // (and are skipped by `nth_free_slot` below).
        let queue_depth = (self.queue.queue_size() as usize)
            .min(MAX_INFLIGHT)
            .saturating_sub(1)
            / 3;
        let depth = BLK_PIPELINE_DEPTH
            .min(self.free_slot_count())
            .min(queue_depth);
        let mut pipeline = BLK_PIPELINE_ENABLED && depth >= 2;
        let mut next_off = 0usize;
        while next_off < total_len {
            if !pipeline {
                let chunk_len = max_chunk.min(total_len - next_off);
                let sector = start_sector + (next_off / sec_sz) as u64;
                self.io_legacy_chunk(read, sector, buf, next_off, chunk_len)?;
                next_off += chunk_len;
                continue;
            }
            // Submit phase: fill one batch, back-to-back kicks.
            let mut batch = [None; BLK_PIPELINE_DEPTH];
            let mut batch_len = 0usize;
            while batch_len < depth && next_off < total_len {
                let chunk_len = max_chunk.min(total_len - next_off);
                let sector = start_sector + (next_off / sec_sz) as u64;
                let Some(slot) = self.nth_free_slot(batch_len) else {
                    break;
                };
                match self.submit_chunk(slot, read, sector, buf, next_off, chunk_len) {
                    Ok(head) => {
                        batch[batch_len] = Some(InFlight {
                            slot,
                            head,
                            buf_offset: next_off,
                            chunk_len,
                        });
                        batch_len += 1;
                        next_off += chunk_len;
                    }
                    // Stop submitting; the error is either recovered
                    // by harvesting this batch and retrying, or --
                    // with nothing outstanding -- converted to the
                    // legacy path below, whose own error (if any) is
                    // the one returned. Never spun on.
                    Err(_) => break,
                }
            }
            if batch_len == 0 {
                pipeline = false;
                continue;
            }
            // Harvest phase, in submit order.
            let mut deadline = blk_now_ticks().saturating_add(IO_TIMEOUT_TICKS);
            let mut first_err: Option<&'static str> = None;
            for i in 0..batch_len {
                let inf = batch[i].take().expect("batch slot filled");
                if first_err.is_some() {
                    // Drain so the head/slot are released or quarantined
                    // before the caller regains `BLK_DEV`; keep the first
                    // error.
                    let _ = self.wait_head(inf.head, inf.slot, &mut deadline);
                    continue;
                }
                match self.wait_head(inf.head, inf.slot, &mut deadline) {
                    Ok(()) => {
                        let status = unsafe {
                            read_volatile(
                                (self.slots[inf.slot].header_dma.as_mut_ptr().add(16))
                                    as *const u8,
                            )
                        };
                        if status != 0 {
                            first_err = Some("virtio-blk device status != OK");
                            continue;
                        }
                        if read {
                            // SAFETY: `buf` valid for total_len (see
                            // above); inf.buf_offset + chunk_len <=
                            // total_len by construction.
                            unsafe {
                                copy_nonoverlapping(
                                    self.slots[inf.slot].data_dma.as_mut_ptr(),
                                    buf.add(inf.buf_offset),
                                    inf.chunk_len,
                                );
                            }
                        }
                        deadline = blk_now_ticks().saturating_add(IO_TIMEOUT_TICKS);
                    }
                    Err(e) => {
                        first_err = Some(e);
                    }
                }
            }
            if let Some(e) = first_err {
                return Err(e);
            }
        }
        Ok(())
    }

    /// Submit one chunk into `slots[slot_idx]` under a fresh
    /// descriptor head, without waiting. On error the head (if any)
    /// is released and the outstanding bit cleared, so a failed
    /// submit consumes no queue depth.
    fn submit_chunk(
        &mut self,
        slot_idx: usize,
        read: bool,
        sector: u64,
        buf: *mut u8,
        off: usize,
        chunk_len: usize,
    ) -> Result<u16, &'static str> {
        let (header_ptr, header_phys, data_ptr, data_phys) = {
            let slot = &self.slots[slot_idx];
            (
                slot.header_dma.as_mut_ptr(),
                slot.header_dma.phys().0,
                slot.data_dma.as_mut_ptr(),
                slot.data_dma.phys().0,
            )
        };
        if !read {
            // SAFETY: write direction only reads `buf` (valid for
            // the transfer, see `transfer`); `data_ptr` is the
            // slot's `chunk_len`-sized bounce buffer.
            unsafe {
                copy_nonoverlapping(buf.add(off), data_ptr, chunk_len);
            }
        }
        let header = BlkReqHeader {
            kind: if read { BLK_T_IN } else { BLK_T_OUT },
            reserved: 0,
            sector,
        };
        unsafe {
            (header_ptr as *mut BlkReqHeader).write(header);
            // Pre-clear the status byte: the device rewrites it per
            // request, but a zeroed slot can never be misread as a
            // stale OK if a completion is somehow missed.
            core::ptr::write_volatile(header_ptr.add(16), 0u8);
        }
        let head = self.queue.alloc_head().ok_or("no free descriptor")?;
        mark_blk_outstanding(head);
        let parts = [
            (header_phys, 16, 0u16),
            (
                data_phys,
                chunk_len as u32,
                if read { VIRTQ_DESC_F_WRITE } else { 0 },
            ),
            (header_phys + 16, 1, VIRTQ_DESC_F_WRITE),
        ];
        match self.queue.push_at(head, &parts) {
            Ok(()) => {
                note_blk_request(chunk_len);
                Ok(head)
            }
            Err(e) => {
                self.queue.release_head(head);
                clear_blk_outstanding(head);
                Err(e)
            }
        }
    }

    /// Wait for one pipelined `head` (fast spin, then the same parks
    /// as `io_legacy`). Owns the head's lifecycle: on completion the
    /// descriptors are released and the outstanding bit cleared; on
    /// timeout the (slot, head) pair is quarantined instead -- the head
    /// stays allocated and the slot out of service until the late
    /// completion is observed or the device is reset.
    fn wait_head(
        &mut self,
        head: u16,
        slot: usize,
        deadline: &mut u64,
    ) -> Result<(), &'static str> {
        for _ in 0..FAST_SPINS {
            match self.queue.try_wait_for(head) {
                Some(r) => {
                    publish_blk_last_used(&self.queue);
                    clear_blk_outstanding(head);
                    return r.map(|_| ());
                }
                None => publish_blk_last_used(&self.queue),
            }
            core::hint::spin_loop();
        }
        if blk_wait_parkable() {
            // Bounded Sleep slices, IRQ-woken -- never the routed IoWait
            // park. IoWait has no deadline arm (PendingBlock::deadline
            // is None, so block_current_thread registers no timer-
            // wheel entry) and its sole wake source is one evaluation
            // of the INTx handler's lock-free peek, taken AFTER the
            // handler acked the device by reading ISR. A single lost
            // peek/delivery (shared-GSI coalescing, ack-before-peek
            // visibility, route overwrite) therefore strands the
            // BLK_DEV holder asleep forever -- the ffh_v8/v10b quiesce
            // (holder parked, BLK_DEV held, all RQs empty). Sleep
            // slices are register-then-recheck by construction: the
            // wheel entry is registered before the int 0x81 park and
            // expiry guarantees a re-test at least every
            // PARK_SLICE_TICKS, with the batch deadline enforced both
            // by the slice bound (min below) and the check above.
            // Spurious wakes simply re-test the ring.
            //
            // The guard publishes this thread's tid so the INTx handler
            // can wake the park on completion (wake_parked_sleep) instead
            // of waiting out the slice. The wake is a latency
            // optimization only: the slice deadline remains the
            // liveness guarantee, so a wake lost to the
            // check-then-park window costs at most one slice.
            let _waiter = crate::tasks::WaiterSlotGuard::publish(&BLK_WAITER_TID);
            loop {
                match self.queue.try_wait_for(head) {
                    Some(r) => {
                        publish_blk_last_used(&self.queue);
                        clear_blk_outstanding(head);
                        return r.map(|_| ());
                    }
                    None => publish_blk_last_used(&self.queue),
                }
                let now = blk_now_ticks();
                if now >= *deadline {
                    // Last-chance harvest: if the completion is
                    // already in the ring, consume it now
                    // (`try_wait_for` releases the head) and leave
                    // nothing quarantined.
                    if self.queue.try_wait_for(head).is_some() {
                        publish_blk_last_used(&self.queue);
                        clear_blk_outstanding(head);
                        return Err("virtio device timeout");
                    }
                    publish_blk_last_used(&self.queue);
                    // Quarantine, never release: the device may
                    // still DMA into this head's chain and the
                    // slot's bounce buffer, so neither is reused
                    // until `drain_quarantine` observes the
                    // completion (or the device is reset). The
                    // outstanding bit stays set for the INTx peek;
                    // the IRQ orphan drain and the next transfer's
                    // quarantine drain consume the late completion
                    // and return the slot to service. A late
                    // completion is discarded, never delivered.
                    self.quarantine_slot(slot, head);
                    return Err("virtio device timeout");
                }
                // A completion already visible to the lock-free peek needs
                // no park: re-check the ring instead of paying a slice.
                if blk_completion_peek() {
                    continue;
                }
                let wake = now.saturating_add(PARK_SLICE_TICKS).min(*deadline);
                note_blk_park();
                crate::tasks::block_current_thread(crate::tasks::PendingBlock::Sleep {
                    deadline: wake,
                });
            }
        }
        // No parkable thread (early boot): the legacy bounded spin,
        // same 100M budget `VirtQueue::wait` always used.
        for _ in 0..100_000_000 {
            match self.queue.try_wait_for(head) {
                Some(r) => {
                    publish_blk_last_used(&self.queue);
                    clear_blk_outstanding(head);
                    return r.map(|_| ());
                }
                None => publish_blk_last_used(&self.queue),
            }
            core::hint::spin_loop();
        }
        // Last-chance harvest, then quarantine (see park-path timeout
        // above): a timed-out head is never released without a completion.
        if self.queue.try_wait_for(head).is_some() {
            publish_blk_last_used(&self.queue);
            clear_blk_outstanding(head);
            return Err("virtio device timeout");
        }
        publish_blk_last_used(&self.queue);
        self.quarantine_slot(slot, head);
        Err("virtio device timeout")
    }

    /// One legacy single-flight chunk on slot 0 / head 0 (the
    /// pre-pipelining per-chunk sequence, copy order included).
    fn io_legacy_chunk(
        &mut self,
        read: bool,
        sector: u64,
        buf: *mut u8,
        off: usize,
        chunk_len: usize,
    ) -> Result<(), &'static str> {
        // Slot 0 doubles as the legacy chain: if a previous chunk timed
        // out, the device may still DMA into its header/bounce buffer, so
        // do not rewrite either until the completion is observed.
        self.drain_quarantine();
        if self.slot_quarantined(0) {
            return Err("virtio-blk slot quarantined after timeout");
        }
        let (header_ptr, data_ptr, data_phys) = {
            let slot = &self.slots[0];
            (
                slot.header_dma.as_mut_ptr(),
                slot.data_dma.as_mut_ptr(),
                slot.data_dma.phys().0,
            )
        };
        if !read {
            // SAFETY: see `submit_chunk`.
            unsafe {
                copy_nonoverlapping(buf.add(off), data_ptr, chunk_len);
            }
        }
        let header = BlkReqHeader {
            kind: if read { BLK_T_IN } else { BLK_T_OUT },
            reserved: 0,
            sector,
        };
        unsafe {
            (header_ptr as *mut BlkReqHeader).write(header);
        }
        self.io_legacy((data_phys, chunk_len as u32), read)?;
        if read {
            // SAFETY: see `transfer`.
            unsafe {
                copy_nonoverlapping(data_ptr, buf.add(off), chunk_len);
            }
        }
        Ok(())
    }

    /// Legacy single-flight completion wait (slot 0, head 0): the
    /// pre-pipelining path, retained verbatim as the fallback for
    /// `BLK_PIPELINE_ENABLED == false`, depth < 2, and descriptor
    /// allocation failure. Only additions vs. the original: the
    /// head-0 outstanding bit for the generalized INTx peek, and
    /// slot-0 buffer references.
    fn io_legacy(&mut self, data: (u64, u32), read: bool) -> Result<(), &'static str> {
        // Belt-and-suspenders over io_legacy_chunk's gate: never push a
        // second chain over slot 0 / head 0 while the previous one is
        // quarantined (the device may still DMA into it).
        self.drain_quarantine();
        if self.slot_quarantined(0) {
            return Err("virtio-blk slot quarantined after timeout");
        }
        let (header_ptr, header_phys) = {
            let slot = &self.slots[0];
            (slot.header_dma.as_mut_ptr(), slot.header_dma.phys().0)
        };
        mark_blk_outstanding(0);
        let parts = [
            (header_phys, 16, 0u16),
            (data.0, data.1, if read { VIRTQ_DESC_F_WRITE } else { 0 }),
            (header_phys + 16, 1, VIRTQ_DESC_F_WRITE),
        ];
        let push_res = self.queue.push(&parts);
        if push_res.is_err() {
            clear_blk_outstanding(0);
        }
        push_res?;
        note_blk_request(data.1 as usize);

        // Completion wait: short spin, then (process context only) a
        // park loop with the used ring re-checked after every wake.
        // This path stays synchronous and single-flight by design --
        // it is the fallback; pipelining lives in `transfer` /
        // `wait_head` above. While the *host* works this CPU sleeps
        // instead of burning an IF=0 spin, so other threads on this
        // core (and timer-driven wakeups, which need IF=1) run.
        //
        // Wake source: bounded Sleep slices in ALL modes (shared
        // with `wait_head`). The routed IoWait park this replaced
        // was unbounded -- IoWait::deadline() is None, so no timer-
        // wheel entry is registered, and its only wake was the
        // blk INTx handler's single lock-free peek evaluated
        // after the handler acked the device (ISR read,
        // interrupts.rs). The smp park arm's IO_WAKE_SEQ re-check
        // closes races against a wake_io_waiters call that actually
        // runs, but a peek/delivery loss (shared GSI with net --
        // both devices share line=11 (GSI 11) in ffh logs, so a foreign
        // assertion can coalesce/ack-order the level line -- or any
        // delivery failure) never bumps the seq: the holder then
        // sleeps holding BLK_DEV with all RQs empty, exactly the
        // ffh_v8/v10b deadlock (waiter panics at block.rs:91). Sleep
        // slices park on the futex queue with a wheel deadline
        // registered before the int 0x81 park, so expiry guarantees
        // a used-ring re-test at least every PARK_SLICE_TICKS and
        // the 5 s budget is enforced by the slice bound as well as
        // the check below; signal wakes also find them there and
        // the loop simply re-tests and re-parks. The INTx peek now
        // also drives the deferred wake of this park
        // (blk_drain_orphans -> request_deferred_wake ->
        // wake_parked_sleep in the idle service), but no wait loop
        // depends on it for liveness; BLK_INTX_ROUTED stays advisory.
        //
        // Locking notes: callers hold the `BLK_DEV` SleepMutex guard
        // (holders park by design -- see the static's doc). Pipelining
        // deliberately keeps that whole-transfer serialization: a
        // multi-caller depth would need per-request state published
        // outside `&mut self` plus a sleeping lock in block.rs,
        // which is out of scope here. Residual hazard, unchanged:
        // a same-CPU thread dispatched in a park slice that tries
        // `BLK_DEV` yield-spins to the Raw budget against the
        // parked holder instead of parking on the device.
        let mut completed = false;
        for _ in 0..FAST_SPINS {
            if let Some(r) = self.queue.try_wait() {
                publish_blk_last_used(&self.queue);
                match r {
                    Ok(_) => {
                        clear_blk_outstanding(0);
                        completed = true;
                    }
                    // A foreign used-ring id was consumed: head 0 is
                    // still owned by the device. Quarantine slot 0 /
                    // head 0 instead of reusing them for the next
                    // chunk (the reuse would race the device's DMA).
                    Err(e) => {
                        self.quarantine_slot(0, 0);
                        return Err(e);
                    }
                }
                break;
            }
            core::hint::spin_loop();
        }
        if !completed {
            static BLK_SLOW: core::sync::atomic::AtomicU32 =
                core::sync::atomic::AtomicU32::new(0);
            let n = BLK_SLOW.fetch_add(1, Ordering::Relaxed);
            if n < 32 {
                let sector = unsafe { read_volatile((header_ptr.add(8)) as *const u64) };
                let (used_idx, last_used) = self.queue.debug_used_indices();
                crate::dprintln!(
                    "[blk-slow] n={} sector={} len={} used={} last={} parkable={}",
                    n, sector, data.1, used_idx, last_used, blk_wait_parkable()
                );
            }
        }
        if !completed && blk_wait_parkable() {
            let deadline = blk_now_ticks().saturating_add(IO_TIMEOUT_TICKS);
            // Bounded Sleep slices in all modes (see the lost-wakeup
            // note above): register-then-recheck via the timer wheel.
            // The wheel entry is registered inside
            // block_current_thread before the int 0x81 park, expiry
            // wakes us to re-check the used ring above, and the slice
            // bound min(now + PARK_SLICE_TICKS, deadline) keeps the
            // 5 s budget enforced even if every slice wakes spuriously.
            // `block_current_thread` may also return immediately (e.g.
            // its pre-park SIGCHLD check) -- then this is just another
            // poll, still bounded by the tick deadline, never by
            // iteration count.
            //
            // The guard publishes our tid for the INTx handler's
            // targeted wake (wake_parked_sleep), so a completion wakes
            // this park immediately; the slice deadline remains the
            // liveness guarantee for a lost wake.
            let _waiter = crate::tasks::WaiterSlotGuard::publish(&BLK_WAITER_TID);
            loop {
                if let Some(r) = self.queue.try_wait() {
                    publish_blk_last_used(&self.queue);
                    match r {
                        Ok(_) => {
                            clear_blk_outstanding(0);
                            completed = true;
                            break;
                        }
                        Err(e) => {
                            self.quarantine_slot(0, 0);
                            return Err(e);
                        }
                    }
                }
                let now = blk_now_ticks();
                if now >= deadline {
                    // Last-chance harvest: leave nothing quarantined
                    // if head 0's completion is already visible.
                    if matches!(self.queue.try_wait(), Some(Ok(_))) {
                        publish_blk_last_used(&self.queue);
                        clear_blk_outstanding(0);
                        return Err("virtio device timeout");
                    }
                    publish_blk_last_used(&self.queue);
                    // Quarantine, never reuse: the device may still
                    // DMA into slot 0 / head 0 (see `Quarantine`). The
                    // outstanding bit stays set; `drain_quarantine`
                    // consumes and discards the late completion.
                    self.quarantine_slot(0, 0);
                    return Err("virtio device timeout");
                }
                // A completion already visible to the lock-free peek needs
                // no park: re-check the ring instead of paying a slice.
                if blk_completion_peek() {
                    continue;
                }
                let wake = now.saturating_add(PARK_SLICE_TICKS).min(deadline);
                note_blk_park();
                static BLK_PARK: core::sync::atomic::AtomicU32 =
                    core::sync::atomic::AtomicU32::new(0);
                if BLK_PARK.fetch_add(1, Ordering::Relaxed) < 128 {
                    let sector = unsafe { read_volatile((header_ptr.add(8)) as *const u64) };
                    let (used_idx, last_used) = self.queue.debug_used_indices();
                    crate::dprintln!(
                        "[blk-park] sector={} len={} now={} wake={} deadline={} used={} last={}",
                        sector, data.1, now, wake, deadline, used_idx, last_used
                    );
                }
                crate::tasks::block_current_thread(crate::tasks::PendingBlock::Sleep {
                    deadline: wake,
                });
                if BLK_PARK.load(Ordering::Relaxed) <= 128 {
                    let sector = unsafe { read_volatile((header_ptr.add(8)) as *const u64) };
                    let (used_idx, last_used) = self.queue.debug_used_indices();
                    crate::dprintln!(
                        "[blk-wake] sector={} now={} used={} last={}",
                        sector, blk_now_ticks(), used_idx, last_used
                    );
                }
            }
        }
        if !completed {
            // No parkable thread (early boot / no current thread): the
            // original bounded spin, unchanged budget and error string.
            let res = self.queue.wait();
            publish_blk_last_used(&self.queue);
            match res {
                Ok(_) => clear_blk_outstanding(0),
                // Timed out (or a foreign id was consumed) with head 0
                // still owned by the device: quarantine, never reuse.
                Err(e) => {
                    self.quarantine_slot(0, 0);
                    return Err(e);
                }
            }
        }
        let status = unsafe { read_volatile((header_ptr.add(16)) as *const u8) };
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

    /// Pure host-side model of the read-ahead window: serve only fully
    /// covered ranges, sequential history tracking, write invalidation.
    #[test_case]
    fn read_ahead_window() {
        let mut ra = ReadAhead::new();
        let mut out = [0u8; 512];
        assert!(!ra.try_serve(0, &mut out), "empty window must miss");
        for (i, b) in ra.data.iter_mut().enumerate() {
            *b = (i & 0xFF) as u8;
        }
        // Pretend sectors 10..20 are cached.
        ra.start_sector = 10;
        ra.len = 10 * 512;
        assert!(ra.try_serve(10, &mut out));
        assert_eq!(out[0], 0);
        assert!(ra.try_serve(19, &mut out));
        assert_eq!(out[0], ((9 * 512) & 0xFF) as u8);
        assert!(!ra.try_serve(9, &mut out), "before window");
        assert!(!ra.try_serve(20, &mut out), "past window");
        ra.note_read(19, 512);
        assert!(ra.have_last && ra.last_end_sector == 20);
        ra.invalidate();
        assert!(!ra.try_serve(10, &mut out));
        assert!(!ra.have_last);
    }
}


/// RawSpinLock (IF=1 spin + yield slices), NOT irqsave SpinLock: the
/// holder parks across transfers (bounded Sleep slices), and an
/// irqsave waiter's 300-round budget always exhausts against a
/// parked holder → SPIN DEADLOCK panic (vmstress final3). Raw
/// waiters yield-slice to the holder instead. Residual: a same-
/// THREAD re-entry still deadlocks to the Raw budget (holder ==
/// waiter) — callers must not re-enter blk I/O under BLK_DEV.
pub static BLK_DEV: crate::sync::spinlock::SleepMutex<Option<VirtioBlk>> =
    crate::sync::spinlock::SleepMutex::new(None);
