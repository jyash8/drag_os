//! Virtio Sound (virtio spec 1.2 §5.14) as an ALSA PCM backend.
//!
//! QEMU exposes it as `virtio-sound-pci` (modern device id 0x1059). The
//! driver brings up the control queue, the transmit (playback) queue and
//! the receive (capture) queue, queries the device's PCM stream
//! descriptors, and registers one ALSA card whose playback and capture
//! substreams feed ring data straight between the PCM core's DMA ring and
//! the virtqueues (no bounce copy: the ring is physically contiguous).
//!
//! Queues used: 0 control, 2 tx, 3 rx. The event (1) queue is left
//! disabled - nothing here consumes device events yet.
//!
//! Locking: `VIRTIO_SND` guards the driver object; the control, tx and rx
//! virtqueues each have their own spinlock. The PCM runtime spinlock is
//! held when `pointer()` runs: it only reaps completed requests
//! (non-blocking `try_wait_for`) and posts new ones, never waits. Control
//! requests (hw_params/trigger) run in process context with no PCM lock
//! held: their wait between queue polls parks in bounded slices
//! (`wait::park_slice`) instead of spinning on the used ring under the
//! queue lock. There is no completion IRQ for this device in the tree yet
//! (virtio PCI interrupt allocation does not exist), so the bounded park
//! is the wake mechanism; a future MSI-X hook turns it into a real wake.
//!
//! Wiring: PCI init must call `init_pci(bus, device, function)` for the
//! device (see the report for the exact hook) and QEMU needs
//! `-device virtio-sound-pci,audiodev=snd0` (the documented
//! `DRAGOS_QEMU_SND=1` switch).

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ptr::copy_nonoverlapping;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use crate::arch::sync::spinlock::SpinLock;
use crate::arch::x86_64::pci::PciAddress;
use crate::drivers::virtio::{CommonCfg, DmaBuf, VirtQueue, VIRTQ_DESC_F_WRITE, VIRTIO_VENDOR_ID};
use crate::errno::*;
use shared::memory::address::VirtAddr;
use super::params::{self, Hw};
use super::pcm::{Backend, Meta, Ring, Setup, Substream, Trigger};
use super::{register_card as register_card_in_core, wait, Card, Mutex, Pcm, CAPTURE, PLAYBACK};

/// Modern virtio device id for sound (0x1040 + 25).
const VIRTIO_DEVICE_SOUND: u16 = 0x1059;

// PCI capability types (virtio spec §4.1.4) and common-config registers.
// The virtio module keeps its copies private to its own subtree, so they
// are restated here rather than widened there.
const CAP_ID_VNDR: u8 = 0x09;
const CAP_COMMON_CFG: u8 = 1;
const CAP_NOTIFY_CFG: u8 = 2;
const CAP_DEVICE_CFG: u8 = 4;
const REG_DEVICE_STATUS: u32 = 20;
const REG_QUEUE_SELECT: u32 = 22;
const REG_QUEUE_ENABLE: u32 = 28;
const REG_DEVICE_FEATURE_SELECT: u32 = 0;
const REG_DEVICE_FEATURE: u32 = 4;
const REG_DRIVER_FEATURE_SELECT: u32 = 8;
const REG_DRIVER_FEATURE: u32 = 12;
const STATUS_ACKNOWLEDGE: u8 = 1;
const STATUS_DRIVER: u8 = 2;
const STATUS_DRIVER_OK: u8 = 4;
const STATUS_FEATURES_OK: u8 = 8;

// Control request codes and status codes (linux/virtio_snd.h).
const R_PCM_INFO: u32 = 0x0100;
const R_PCM_SET_PARAMS: u32 = 0x0101;
const R_PCM_PREPARE: u32 = 0x0102;
const R_PCM_RELEASE: u32 = 0x0103;
const R_PCM_START: u32 = 0x0104;
const R_PCM_STOP: u32 = 0x0105;
const S_OK: u32 = 0x8000;
const DIR_OUTPUT: u8 = 0;
const DIR_INPUT: u8 = 1;
/// VIRTIO_SND_PCM_FMT_S16
const FMT_S16: u8 = 5;
/// VIRTIO_SND_PCM_RATE_48000
const RATE_48000: u8 = 7;
/// sizeof(struct virtio_snd_pcm_info)
const PCM_INFO_SIZE: u32 = 32;

/// Requests that may be in flight at once (one descriptor chain each).
/// `VirtQueue::MAX_INFLIGHT` is 16 descriptors and a chain is 3, so more
/// than five chains can never fit; four leaves one head of slack.
const TX_SLOTS: usize = 4;
const RX_SLOTS: usize = 4;
/// How long one control request (or one hw_free retirement wait) may take
/// before the device counts as stuck.
const WAIT_TIMEOUT_NS: u64 = 1_000_000_000;
/// One park slice between queue polls.
const PARK_SLICE_NS: u64 = 5_000_000;
const PERIOD_BYTES_MIN: u32 = 1024;
const PERIOD_BYTES_MAX: u32 = 16 * 1024;
const BUFFER_BYTES_MAX: u32 = 64 * 1024;
const PERIODS_MAX: u32 = 16;

/// One PCM stream the device described.
#[derive(Clone, Copy)]
struct StreamInfo {
    id: u32,
    direction: u8,
    channels_min: u8,
    channels_max: u8,
    rates: u64,
    formats: u64,
}

struct Cap {
    bar: u8,
    offset: u32,
    notify_off_multiplier: u32,
}

/// Walk the PCI capability list for a virtio structure (`cfg_type`).
fn find_cap(addr: &PciAddress, want: u8) -> Option<Cap> {
    // SAFETY: config-space reads below the 256-byte header limit; the
    // capability list is device-owned read-only config.
    if unsafe { addr.read_config_u16(0x06) } & (1 << 4) == 0 {
        return None;
    }
    // SAFETY: 0x34 is the capability-list head byte in the PCI header.
    let mut off = u32::from(unsafe { addr.read_config_u8(0x34) });
    while off != 0 {
        // SAFETY: `off` is a capability node inside config space (the list
        // is terminated by 0 and nodes are 4-byte aligned).
        if unsafe { addr.read_config_u8(off) } == CAP_ID_VNDR {
            let len = u32::from(unsafe { addr.read_config_u8(off + 2) });
            if unsafe { addr.read_config_u8(off + 3) } == want {
                return Some(Cap {
                    bar: unsafe { addr.read_config_u8(off + 4) },
                    offset: unsafe { addr.read_config_u32(off + 8) },
                    notify_off_multiplier: if want == CAP_NOTIFY_CFG && len >= 20 {
                        unsafe { addr.read_config_u32(off + 16) }
                    } else {
                        4
                    },
                });
            }
        }
        // SAFETY: `off + 1` is the next-capability byte of this node.
        off = u32::from(unsafe { addr.read_config_u8(off + 1) });
    }
    None
}

pub struct VirtioSnd {
    /// Control virtqueue: one request at a time, serialised by `ctl_mutex`.
    control: SpinLock<VirtQueue>,
    /// Transmit virtqueue: playback buffers, driven from the PCM pointer.
    tx: SpinLock<VirtQueue>,
    /// Receive virtqueue: capture buffers, driven from the PCM pointer.
    /// None when the device offers no rx queue (playback still works).
    rx: Option<SpinLock<VirtQueue>>,
    /// Whole-request serialisation for the control queue: the DMA staging
    /// buffers below belong to the request in flight, so the spinlock alone
    /// (held only across queue operations) is not enough. Sleeping lock,
    /// process context only.
    ctl_mutex: Mutex,
    /// A control request timed out: its head stays allocated so a late
    /// completion can never be mistaken for the next request's, and no
    /// further control traffic is sent.
    wedged: AtomicBool,
    /// Device DMA-visible request/response staging for control commands.
    ctl_req: DmaBuf,
    ctl_resp: DmaBuf,
    streams: Vec<StreamInfo>,
}

static VIRTIO_SND: SpinLock<Option<Arc<VirtioSnd>>> = SpinLock::new(None);

impl VirtioSnd {
    /// Send one control request and copy the response back. The caller must
    /// not hold any other sound lock.
    ///
    /// The wait between polls drops the queue spinlock and parks in bounded
    /// slices (process context); during boot (no current thread) it spins on
    /// the used ring instead, because there is nothing to park on yet.
    fn control(&self, req: &[u8], resp: &mut [u8]) -> Result<(), &'static str> {
        if req.len() > self.ctl_req.len() || resp.len() > self.ctl_resp.len() {
            return Err("control message too large");
        }
        let _serial = self.ctl_mutex.lock();
        if self.wedged.load(Ordering::Acquire) {
            return Err("control queue wedged");
        }
        // SAFETY: both staging buffers are page-sized DMA allocations owned
        // by this driver, and the lengths were checked against their size;
        // `ctl_mutex` keeps another request from touching them concurrently.
        unsafe {
            copy_nonoverlapping(req.as_ptr(), self.ctl_req.as_mut_ptr(), req.len());
        }
        let head = {
            let mut q = self.control.lock();
            let head = q.alloc_head().ok_or("no free control descriptor")?;
            let parts = [
                (self.ctl_req.phys().0, req.len() as u32, 0u16),
                (self.ctl_resp.phys().0, resp.len() as u32, VIRTQ_DESC_F_WRITE),
            ];
            if let Err(e) = q.push_at(head, &parts) {
                q.release_head(head);
                return Err(e);
            }
            head
        };
        let deadline = super::now_ns() + WAIT_TIMEOUT_NS;
        let mut retired = false;
        let mut failure: Option<&'static str> = None;
        while super::now_ns() < deadline {
            {
                let mut q = self.control.lock();
                match q.try_wait_for(head) {
                    Some(Ok(_)) => retired = true,
                    Some(Err(e)) => failure = Some(e),
                    None => {}
                }
            }
            if retired || failure.is_some() {
                break;
            }
            if crate::tasks::current_thread().is_some() {
                wait::park_slice(Some(super::now_ns() + PARK_SLICE_NS));
            } else {
                core::hint::spin_loop();
            }
        }
        if failure.is_some() || !retired {
            // Deliberately do not release the head: the device may still
            // complete it later, and a reused descriptor would alias that
            // stale completion with a new request.
            self.wedged.store(true, Ordering::Release);
            return Err(failure.unwrap_or("virtio control timeout"));
        }
        // SAFETY: the request completed, so the device has written at most
        // `resp.len()` bytes into the DMA buffer; copying them to the stack
        // response is a plain read of owned memory, still under `ctl_mutex`.
        unsafe {
            copy_nonoverlapping(self.ctl_resp.as_mut_ptr(), resp.as_mut_ptr(), resp.len());
        }
        Ok(())
    }

    /// One PCM control command carrying a stream id (`prepare`/`start`/...).
    fn pcm_cmd(&self, code: u32, stream_id: u32) -> Result<(), &'static str> {
        let mut req = [0u8; 8];
        req[0..4].copy_from_slice(&code.to_le_bytes());
        req[4..8].copy_from_slice(&stream_id.to_le_bytes());
        let mut resp = [0u8; 4];
        self.control(&req, &mut resp)?;
        let status = u32::from_le_bytes(resp[0..4].try_into().unwrap());
        if status != S_OK {
            return Err("device rejected PCM command");
        }
        Ok(())
    }

    /// Enumerate the PCM streams from the device config count.
    fn query_pcm_info(&self, count: u32) -> Vec<StreamInfo> {
        let mut streams = Vec::new();
        for id in 0..count {
            let mut req = [0u8; 16];
            req[0..4].copy_from_slice(&R_PCM_INFO.to_le_bytes());
            req[4..8].copy_from_slice(&id.to_le_bytes()); // start_id
            req[8..12].copy_from_slice(&1u32.to_le_bytes()); // count
            req[12..16].copy_from_slice(&PCM_INFO_SIZE.to_le_bytes()); // size
            // 40 bytes: the 4-byte response header plus one 32-byte entry,
            // with 4 bytes of slack in case the device pads the response.
            let mut resp = [0u8; 4 + 4 + PCM_INFO_SIZE as usize];
            if self.control(&req, &mut resp).is_err() {
                continue;
            }
            let status = u32::from_le_bytes(resp[0..4].try_into().unwrap());
            if status != S_OK {
                continue;
            }
            // QEMU writes the info array right after the response header (no
            // count word); struct virtio_snd_pcm_info: hda_fn_nid(0),
            // features(4), formats(8), rates(16), direction(24),
            // channels_min(25), channels_max(26), padding(27..32).
            let e = &resp[4..4 + PCM_INFO_SIZE as usize];
            streams.push(StreamInfo {
                id,
                direction: e[24],
                channels_min: e[25],
                channels_max: e[26],
                rates: u64::from_le_bytes(e[16..24].try_into().unwrap()),
                formats: u64::from_le_bytes(e[8..16].try_into().unwrap()),
            });
        }
        streams
    }
}

/// Playback state of the tx side; guarded by the PCM runtime spinlock's
/// caller (every method below runs either under `st` or under the op mutex).
struct TxState {
    stream_id: u32,
    ring: Option<Arc<Ring>>,
    buffer_bytes: usize,
    period_bytes: usize,
    frame_bytes: usize,
    /// Bytes handed to the device, and bytes it has completed (monotonic).
    submitted: usize,
    completed: usize,
    slots: [Option<u16>; TX_SLOTS],
    slot_len: [usize; TX_SLOTS],
    /// Per-slot [xfer header (4B) | pad | status (4B) | latency (4B)].
    headers: DmaBuf,
    started: bool,
}

pub struct VirtioSndBackend {
    dev: Arc<VirtioSnd>,
    st: SpinLock<TxState>,
    /// Channel range the selected device stream supports.
    channels_min: u32,
    channels_max: u32,
    /// Bytes the application has queued ahead of the hardware pointer,
    /// published lock-free by `Backend::queued` (called under the PCM
    /// runtime spinlock, which `st` is taken under, so this cannot be `st`).
    queued: AtomicU64,
}

impl VirtioSndBackend {
    /// Reap completed tx requests (never waits).
    fn reap(&self, q: &mut VirtQueue, st: &mut TxState) {
        for i in 0..TX_SLOTS {
            if let Some(head) = st.slots[i] {
                if q.try_wait_for(head).is_some() {
                    st.slots[i] = None;
                    st.completed = st.completed.wrapping_add(st.slot_len[i]);
                    st.slot_len[i] = 0;
                }
            }
        }
    }

    /// Post ring data into free tx slots while staying a period behind the
    /// ring headroom. Runs under the tx queue lock; never waits.
    fn submit(&self, q: &mut VirtQueue, st: &mut TxState) {
        if !st.started {
            return;
        }
        let Some(ring) = st.ring.as_ref() else { return };
        if st.period_bytes == 0 || st.buffer_bytes <= st.period_bytes {
            return;
        }
        let queued = self.queued.load(Ordering::Relaxed) as usize;
        for i in 0..TX_SLOTS {
            if st.slots[i].is_some() {
                continue;
            }
            let in_flight = st.submitted.wrapping_sub(st.completed);
            if in_flight + st.period_bytes > queued {
                break;
            }
            if in_flight + st.period_bytes > st.buffer_bytes - st.period_bytes {
                break;
            }
            let offset = st.submitted % st.buffer_bytes;
            let len = st.period_bytes.min(st.buffer_bytes - offset);
            let hdr_off = i * 16;
            // SAFETY: `headers` is a page-sized DMA buffer and i < 4, so
            // every field below is inside it; the stream id and status
            // words are the device-visible request header/status.
            unsafe {
                let base = (st.headers.virt_addr().0 as usize + hdr_off) as *mut u32;
                base.write_volatile(st.stream_id);
                base.add(1).write_volatile(0); // status
                base.add(2).write_volatile(0); // latency
            }
            let hdr_phys = st.headers.phys().0 + hdr_off as u64;
            let status_phys = hdr_phys + 8;
            let data_phys = ring.pa() + offset as u64;
            let Some(head) = q.alloc_head() else { break };
            let parts = [
                (hdr_phys, 4u32, 0u16),
                (data_phys, len as u32, 0u16),
                (status_phys, 8u32, VIRTQ_DESC_F_WRITE),
            ];
            if q.push_at(head, &parts).is_err() {
                q.release_head(head);
                break;
            }
            st.slots[i] = Some(head);
            st.slot_len[i] = len;
            st.submitted = st.submitted.wrapping_add(len);
        }
    }
}

impl Backend for VirtioSndBackend {
    fn hw(&self) -> Hw {
        Hw {
            info: params::INFO_INTERLEAVED | params::INFO_PAUSE | params::INFO_NO_REWINDS,
            formats: 1u64 << params::FORMAT_S16_LE,
            subformats: 1,
            rates: 1 << 7, // KNOWN_RATES[7] == 48000
            rate_min: 48000,
            rate_max: 48000,
            channels_min: self.channels_min,
            channels_max: self.channels_max,
            buffer_bytes_max: BUFFER_BYTES_MAX,
            period_bytes_min: PERIOD_BYTES_MIN,
            period_bytes_max: PERIOD_BYTES_MAX,
            periods_min: 2,
            periods_max: PERIODS_MAX,
            fifo_size: 0,
        }
    }

    fn buffer_bytes_max(&self) -> u32 {
        BUFFER_BYTES_MAX
    }

    fn nonatomic(&self) -> bool {
        // A stop sends a control request (it may need the device to answer),
        // so it must run in process context.
        true
    }

    fn hw_params(&self, s: &Setup) -> KResult<()> {
        if s.format != params::FORMAT_S16_LE {
            return Err(EINVAL);
        }
        if s.channels == 0 || s.channels > self.channels_max || s.channels < self.channels_min || s.rate != 48000 {
            return Err(EINVAL);
        }
        let frame_bytes = s.channels as usize * 2;
        if s.frame_bytes != frame_bytes {
            return Err(EINVAL);
        }
        if s.periods == 0 || s.periods > PERIODS_MAX {
            return Err(EINVAL);
        }
        let stream_id = self.st.lock().stream_id;
        // virtio_snd_pcm_set_params { hdr, stream_id, buffer_bytes,
        // period_bytes, features, channels, format, rate, padding }.
        let mut req = [0u8; 24];
        req[0..4].copy_from_slice(&R_PCM_SET_PARAMS.to_le_bytes());
        req[4..8].copy_from_slice(&stream_id.to_le_bytes());
        req[8..12].copy_from_slice(&(s.buffer_bytes as u32).to_le_bytes());
        req[12..16].copy_from_slice(&(s.period_bytes as u32).to_le_bytes());
        req[16..20].copy_from_slice(&0u32.to_le_bytes()); // features
        req[20] = s.channels as u8;
        req[21] = FMT_S16;
        req[22] = RATE_48000;
        let mut resp = [0u8; 4];
        self.dev.control(&req, &mut resp).map_err(|_| EIO)?;
        if u32::from_le_bytes(resp[0..4].try_into().unwrap()) != S_OK {
            return Err(EIO);
        }
        let mut st = self.st.lock();
        st.ring = Some(s.ring.clone());
        st.buffer_bytes = s.buffer_bytes;
        st.period_bytes = s.period_bytes;
        st.frame_bytes = s.frame_bytes;
        st.submitted = 0;
        st.completed = 0;
        st.started = false;
        Ok(())
    }

    fn hw_free(&self) -> KResult<()> {
        let stream_id = self.st.lock().stream_id;
        let _ = self.dev.pcm_cmd(R_PCM_STOP, stream_id);
        // Wait (bounded, parked) for in-flight tx buffers before releasing
        // the ring: descriptors still reference its pages.
        let idle = wait_retired(|| {
            let mut q = self.dev.tx.lock();
            let mut st = self.st.lock();
            self.reap(&mut q, &mut st);
            st.slots.iter().all(|s| s.is_none())
        });
        {
            let mut st = self.st.lock();
            if !idle {
                // The device never retired them: keep the ring alive rather
                // than free pages the device may still write.
                if let Some(ring) = st.ring.take() {
                    core::mem::forget(ring);
                }
                crate::println!("[virtio-snd] tx buffers did not retire; ring kept");
            }
            st.ring = None;
            st.started = false;
        }
        let _ = self.dev.pcm_cmd(R_PCM_RELEASE, stream_id);
        Ok(())
    }

    fn prepare(&self) -> KResult<()> {
        let stream_id = self.st.lock().stream_id;
        self.dev.pcm_cmd(R_PCM_PREPARE, stream_id).map_err(|_| EIO)?;
        let mut st = self.st.lock();
        st.submitted = 0;
        st.completed = 0;
        st.started = false;
        Ok(())
    }

    fn trigger(&self, t: Trigger) -> KResult<()> {
        let stream_id = self.st.lock().stream_id;
        match t {
            Trigger::Start | Trigger::PauseRelease => {
                self.dev.pcm_cmd(R_PCM_START, stream_id).map_err(|_| EIO)?;
                self.st.lock().started = true;
            }
            Trigger::Stop | Trigger::PausePush => {
                self.st.lock().started = false;
                let _ = self.dev.pcm_cmd(R_PCM_STOP, stream_id);
            }
        }
        Ok(())
    }

    fn pointer(&self) -> usize {
        let mut q = self.dev.tx.lock();
        let mut st = self.st.lock();
        self.reap(&mut q, &mut st);
        self.submit(&mut q, &mut st);
        if st.buffer_bytes == 0 {
            0
        } else {
            st.completed % st.buffer_bytes
        }
    }

    fn queued(&self, bytes: u64) {
        self.queued.store(bytes, Ordering::Relaxed);
    }
}

/// Wait (bounded, parked) until `done` reports completion, re-testing it
/// after each park slice. `done` must take and drop its own queue/state
/// locks inside the call - `wait_retired` holds none while it parks.
fn wait_retired(mut done: impl FnMut() -> bool) -> bool {
    let deadline = super::now_ns() + WAIT_TIMEOUT_NS;
    loop {
        if done() {
            return true;
        }
        if super::now_ns() >= deadline {
            return false;
        }
        if crate::tasks::current_thread().is_some() {
            wait::park_slice(Some(super::now_ns() + PARK_SLICE_NS));
        } else {
            core::hint::spin_loop();
        }
    }
}

/// Capture state of the rx side; guarded by `st`, which is taken under the
/// rx queue lock (never the other way round).
struct RxState {
    stream_id: u32,
    ring: Option<Arc<Ring>>,
    buffer_bytes: usize,
    period_bytes: usize,
    frame_bytes: usize,
    /// Bytes posted to the device, and bytes it has filled (monotonic).
    submitted: usize,
    completed: usize,
    slots: [Option<u16>; RX_SLOTS],
    slot_len: [usize; RX_SLOTS],
    /// Per-slot [xfer header (4B) | pad | status (4B) | latency (4B)].
    headers: DmaBuf,
    started: bool,
}

/// The capture half: the device writes recorded frames straight into the PCM
/// core's ring through the rx queue, and `pointer()` reports how much it has
/// completed. Descriptors are re-posted only after the device retires them.
pub struct VirtioSndCapture {
    dev: Arc<VirtioSnd>,
    st: SpinLock<RxState>,
    channels_min: u32,
    channels_max: u32,
}

impl VirtioSndCapture {
    /// Reap completed rx requests (never waits).
    fn reap(&self, q: &mut VirtQueue, st: &mut RxState) {
        for i in 0..RX_SLOTS {
            if let Some(head) = st.slots[i] {
                if q.try_wait_for(head).is_some() {
                    st.slots[i] = None;
                    st.completed = st.completed.wrapping_add(st.slot_len[i]);
                    st.slot_len[i] = 0;
                }
            }
        }
    }

    /// Post free ring chunks into the rx queue. Runs under the rx queue lock;
    /// never waits. The device writes into the PCM ring directly, so a chunk
    /// is only re-posted once the device has completed its previous chain.
    fn submit(&self, q: &mut VirtQueue, st: &mut RxState) {
        if !st.started {
            return;
        }
        let Some(ring) = st.ring.as_ref() else { return };
        if st.period_bytes == 0 || st.buffer_bytes == 0 {
            return;
        }
        for i in 0..RX_SLOTS {
            if st.slots[i].is_some() {
                continue;
            }
            if st.submitted.wrapping_sub(st.completed) >= st.buffer_bytes {
                break;
            }
            let offset = st.submitted % st.buffer_bytes;
            let len = st.period_bytes.min(st.buffer_bytes - offset);
            let hdr_off = i * 16;
            // SAFETY: `headers` is a page-sized DMA buffer and i < RX_SLOTS,
            // so every field below is inside it; the stream id and status
            // words are the device-visible request header/status.
            unsafe {
                let base = (st.headers.virt_addr().0 as usize + hdr_off) as *mut u32;
                base.write_volatile(st.stream_id);
                base.add(1).write_volatile(0); // status
                base.add(2).write_volatile(0); // latency
            }
            let hdr_phys = st.headers.phys().0 + hdr_off as u64;
            let status_phys = hdr_phys + 8;
            let data_phys = ring.pa() + offset as u64;
            let Some(head) = q.alloc_head() else { break };
            let parts = [
                (hdr_phys, 4u32, 0u16),
                (data_phys, len as u32, VIRTQ_DESC_F_WRITE),
                (status_phys, 8u32, VIRTQ_DESC_F_WRITE),
            ];
            if q.push_at(head, &parts).is_err() {
                q.release_head(head);
                break;
            }
            st.slots[i] = Some(head);
            st.slot_len[i] = len;
            st.submitted = st.submitted.wrapping_add(len);
        }
    }

    /// Stop the capture stream; the control command may park, so no state
    /// lock is held across it.
    fn stop_stream(&self) {
        let stream_id = self.st.lock().stream_id;
        let _ = self.dev.pcm_cmd(R_PCM_STOP, stream_id);
        self.st.lock().started = false;
    }
}

impl Backend for VirtioSndCapture {
    fn hw(&self) -> Hw {
        Hw {
            info: params::INFO_INTERLEAVED | params::INFO_PAUSE | params::INFO_NO_REWINDS,
            formats: 1u64 << params::FORMAT_S16_LE,
            subformats: 1,
            rates: 1 << 7, // KNOWN_RATES[7] == 48000
            rate_min: 48000,
            rate_max: 48000,
            channels_min: self.channels_min,
            channels_max: self.channels_max,
            buffer_bytes_max: BUFFER_BYTES_MAX,
            period_bytes_min: PERIOD_BYTES_MIN,
            period_bytes_max: PERIOD_BYTES_MAX,
            periods_min: 2,
            // One rx chain per period and at most RX_SLOTS chains fit the
            // descriptor budget.
            periods_max: RX_SLOTS as u32,
            fifo_size: 0,
        }
    }

    fn buffer_bytes_max(&self) -> u32 {
        BUFFER_BYTES_MAX
    }

    fn nonatomic(&self) -> bool {
        // Start/stop send control requests (they may park).
        true
    }

    fn hw_params(&self, s: &Setup) -> KResult<()> {
        if s.format != params::FORMAT_S16_LE {
            return Err(EINVAL);
        }
        if s.channels == 0 || s.channels > self.channels_max || s.channels < self.channels_min || s.rate != 48000 {
            return Err(EINVAL);
        }
        if s.frame_bytes != s.channels as usize * 2 {
            return Err(EINVAL);
        }
        if s.periods == 0 || s.periods > RX_SLOTS as u32 {
            return Err(EINVAL);
        }
        if s.period_bytes == 0 || s.period_bytes * s.periods as usize != s.buffer_bytes {
            return Err(EINVAL);
        }
        let stream_id = self.st.lock().stream_id;
        // virtio_snd_pcm_set_params, same layout as the playback request.
        let mut req = [0u8; 24];
        req[0..4].copy_from_slice(&R_PCM_SET_PARAMS.to_le_bytes());
        req[4..8].copy_from_slice(&stream_id.to_le_bytes());
        req[8..12].copy_from_slice(&(s.buffer_bytes as u32).to_le_bytes());
        req[12..16].copy_from_slice(&(s.period_bytes as u32).to_le_bytes());
        req[16..20].copy_from_slice(&0u32.to_le_bytes()); // features
        req[20] = s.channels as u8;
        req[21] = FMT_S16;
        req[22] = RATE_48000;
        let mut resp = [0u8; 4];
        self.dev.control(&req, &mut resp).map_err(|_| EIO)?;
        if u32::from_le_bytes(resp[0..4].try_into().unwrap()) != S_OK {
            return Err(EIO);
        }
        let mut st = self.st.lock();
        st.ring = Some(s.ring.clone());
        st.buffer_bytes = s.buffer_bytes;
        st.period_bytes = s.period_bytes;
        st.frame_bytes = s.frame_bytes;
        st.submitted = 0;
        st.completed = 0;
        st.started = false;
        Ok(())
    }

    fn hw_free(&self) -> KResult<()> {
        let stream_id = self.st.lock().stream_id;
        let _ = self.dev.pcm_cmd(R_PCM_STOP, stream_id);
        self.st.lock().started = false;
        let idle = wait_retired(|| {
            let Some(rx) = self.dev.rx.as_ref() else { return true };
            let mut q = rx.lock();
            let mut st = self.st.lock();
            self.reap(&mut q, &mut st);
            st.slots.iter().all(|s| s.is_none())
        });
        {
            let mut st = self.st.lock();
            if !idle {
                // Descriptors still reference ring pages the device may
                // write: keep the ring alive rather than free it.
                if let Some(ring) = st.ring.take() {
                    core::mem::forget(ring);
                }
                crate::println!("[virtio-snd] rx buffers did not retire; ring kept");
            }
            st.ring = None;
            st.started = false;
        }
        let _ = self.dev.pcm_cmd(R_PCM_RELEASE, stream_id);
        Ok(())
    }

    fn prepare(&self) -> KResult<()> {
        let stream_id = self.st.lock().stream_id;
        self.dev.pcm_cmd(R_PCM_PREPARE, stream_id).map_err(|_| EIO)?;
        let mut st = self.st.lock();
        st.submitted = 0;
        st.completed = 0;
        st.started = false;
        Ok(())
    }

    fn trigger(&self, t: Trigger) -> KResult<()> {
        let stream_id = self.st.lock().stream_id;
        match t {
            Trigger::Start | Trigger::PauseRelease => {
                // Fill the rx queue before the device starts writing.
                if let Some(rx) = self.dev.rx.as_ref() {
                    let mut q = rx.lock();
                    let mut st = self.st.lock();
                    st.started = true;
                    self.submit(&mut q, &mut st);
                }
                if self.dev.pcm_cmd(R_PCM_START, stream_id).is_err() {
                    self.st.lock().started = false;
                    return Err(EIO);
                }
            }
            Trigger::Stop | Trigger::PausePush => {
                self.st.lock().started = false;
                let _ = self.dev.pcm_cmd(R_PCM_STOP, stream_id);
            }
        }
        Ok(())
    }

    fn sync_stop(&self) {
        // Scrutinee guard first: keeping the `st` temporary of an `if`
        // condition alive while `stop_stream` re-locks `st` would
        // self-deadlock (AGENTS.md §16.12).
        let configured = { self.st.lock().ring.is_some() };
        if configured {
            self.stop_stream();
        }
    }

    fn pointer(&self) -> usize {
        let Some(rx) = self.dev.rx.as_ref() else { return 0 };
        let mut q = rx.lock();
        let mut st = self.st.lock();
        self.reap(&mut q, &mut st);
        self.submit(&mut q, &mut st);
        if st.buffer_bytes == 0 {
            0
        } else {
            st.completed % st.buffer_bytes
        }
    }
}

/// Bring up the virtio-snd PCI device and register its ALSA card.
/// Returns true when a card was registered.
pub fn init_pci(bus: u8, device: u8, function: u8) -> bool {
    let addr = PciAddress::new(bus, device, function);
    if addr.vendor_id() != VIRTIO_VENDOR_ID || addr.device_id() != VIRTIO_DEVICE_SOUND {
        return false;
    }
    let (Some(common_cap), Some(notify_cap), Some(device_cap)) = (
        find_cap(&addr, CAP_COMMON_CFG),
        find_cap(&addr, CAP_NOTIFY_CFG),
        find_cap(&addr, CAP_DEVICE_CFG),
    ) else {
        return false;
    };
    addr.enable_memory_and_master();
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
    let (Some(common_bar), Some(notify_bar), Some(device_bar)) =
        (get_bar(common_cap.bar), get_bar(notify_cap.bar), get_bar(device_cap.bar))
    else {
        return false;
    };
    let common = CommonCfg::new(VirtAddr::new(common_bar.0 + u64::from(common_cap.offset)));
    let notify = VirtAddr::new(notify_bar.0 + u64::from(notify_cap.offset));
    let device_cfg = VirtAddr::new(device_bar.0 + u64::from(device_cap.offset));

    let cfg = |off: u32| -> u32 {
        // SAFETY: `off` is a 4-byte-aligned field of the mapped device
        // config BAR, read as a volatile device register.
        unsafe { core::ptr::read_volatile((device_cfg.0 + u64::from(off)) as *const u32) }
    };
    let stream_count = cfg(4);

    // Reset, then acknowledge + driver, as virtio §3.1.1 requires.
    unsafe {
        common.write_u8(REG_DEVICE_STATUS, 0);
        common.write_u8(REG_DEVICE_STATUS, STATUS_ACKNOWLEDGE);
        common.write_u8(REG_DEVICE_STATUS, STATUS_ACKNOWLEDGE | STATUS_DRIVER);
        // Feature negotiation: accept only VIRTIO_F_VERSION_1 (bit 32).
        common.write_u32(REG_DEVICE_FEATURE_SELECT, 1);
        let dev_hi = common.read_u32(REG_DEVICE_FEATURE);
        if dev_hi & 1 == 0 {
            return false;
        }
        common.write_u32(REG_DRIVER_FEATURE_SELECT, 1);
        common.write_u32(REG_DRIVER_FEATURE, 1);
        common.write_u32(REG_DRIVER_FEATURE_SELECT, 0);
        common.write_u32(REG_DRIVER_FEATURE, 0);
        common.write_u8(
            REG_DEVICE_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
        );
        if common.read_u8(REG_DEVICE_STATUS) & STATUS_FEATURES_OK == 0 {
            return false;
        }
    }

    // Queue 0: control; queue 2: tx (playback); queue 3: rx (capture). Each
    // queue is selected, sized, set up and enabled before moving on.
    let mk_queue = |index: u16| -> Option<VirtQueue> {
        // SAFETY: `index` is a valid queue selector and the common config
        // mapping is live; VirtQueue::new programs the queue registers.
        unsafe { common.write_u16(REG_QUEUE_SELECT, index) };
        let q = VirtQueue::new(&common, notify, notify_cap.notify_off_multiplier)?;
        // SAFETY: queue registers belong to the selected queue.
        unsafe { common.write_u16(REG_QUEUE_ENABLE, 1) };
        Some(q)
    };
    let Some(control) = mk_queue(0) else { return false };
    let Some(tx) = mk_queue(2) else { return false };
    // Capture is optional: a device without an rx queue still plays back.
    let rx = mk_queue(3).map(SpinLock::new);

    // SAFETY: all queues are configured; enter the driver-ok state.
    unsafe {
        common.write_u8(
            REG_DEVICE_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
        );
    }

    let (Some(ctl_req), Some(ctl_resp)) = (DmaBuf::new(4096), DmaBuf::new(4096)) else {
        return false;
    };
    let mut dev = VirtioSnd {
        control: SpinLock::new(control),
        tx: SpinLock::new(tx),
        rx,
        ctl_mutex: Mutex::new(),
        wedged: AtomicBool::new(false),
        ctl_req,
        ctl_resp,
        streams: Vec::new(),
    };
    let streams = dev.query_pcm_info(stream_count);
    dev.streams = streams;
    let dev = Arc::new(dev);
    // S16_LE at 48 kHz is what both backends advertise; a stream that does
    // not accept it is unusable here.
    let usable = |s: &StreamInfo| s.formats & (1 << FMT_S16) != 0 && s.rates & (1 << RATE_48000) != 0;
    let playback_stream = dev.streams.iter().copied().find(|s| s.direction == DIR_OUTPUT && usable(s));
    let capture_stream = if dev.rx.is_some() {
        dev.streams.iter().copied().find(|s| s.direction == DIR_INPUT && usable(s))
    } else {
        None
    };
    if playback_stream.is_none() && capture_stream.is_none() {
        crate::println!("[virtio-snd] no usable PCM streams");
        return false;
    }

    let number = super::next_card_number();
    let meta = |stream_kind: usize, id: &str| Meta {
        card: number,
        device: 0,
        stream: stream_kind,
        id: String::from(id),
        name: String::from("Virtio Sound"),
        subname: String::new(),
        dev_class: 0,
        dev_subclass: 0,
    };
    let playback = match playback_stream {
        Some(stream) => {
            let Some(headers) = DmaBuf::new(4096) else { return false };
            let backend = VirtioSndBackend {
                dev: dev.clone(),
                channels_min: stream.channels_min as u32,
                channels_max: stream.channels_max as u32,
                queued: AtomicU64::new(0),
                st: SpinLock::new(TxState {
                    stream_id: stream.id,
                    ring: None,
                    buffer_bytes: 0,
                    period_bytes: 0,
                    frame_bytes: 0,
                    submitted: 0,
                    completed: 0,
                    slots: [None; TX_SLOTS],
                    slot_len: [0; TX_SLOTS],
                    headers,
                    started: false,
                }),
            };
            Some(Substream::new(meta(PLAYBACK, "VirtioSnd"), Arc::new(backend)))
        }
        None => None,
    };
    let capture = match capture_stream {
        Some(stream) => {
            let Some(headers) = DmaBuf::new(4096) else { return false };
            let backend = VirtioSndCapture {
                dev: dev.clone(),
                channels_min: stream.channels_min as u32,
                channels_max: stream.channels_max as u32,
                st: SpinLock::new(RxState {
                    stream_id: stream.id,
                    ring: None,
                    buffer_bytes: 0,
                    period_bytes: 0,
                    frame_bytes: 0,
                    submitted: 0,
                    completed: 0,
                    slots: [None; RX_SLOTS],
                    slot_len: [0; RX_SLOTS],
                    headers,
                    started: false,
                }),
            };
            Some(Substream::new(meta(CAPTURE, "VirtioSnd Capture"), Arc::new(backend)))
        }
        None => None,
    };
    let (pb_id, cap_id) = (playback_stream.map(|s| s.id), capture_stream.map(|s| s.id));
    register_card_in_core(Card {
        number,
        id: String::from("VirtioSnd"),
        driver: String::from("virtio-snd"),
        shortname: String::from("Virtio Sound"),
        longname: String::from("Virtio Sound Device"),
        mixername: String::from("Virtio Mixer"),
        components: String::from("virtio-snd"),
        elements: Vec::new(),
        pcms: Vec::from([Pcm {
            device: 0,
            id: String::from("VirtioSnd"),
            name: String::from("Virtio Sound"),
            dev_class: 0,
            dev_subclass: 0,
            streams: [playback, capture],
        }]),
    });
    *VIRTIO_SND.lock() = Some(dev);
    crate::println!(
        "[virtio-snd] card {} registered (playback={:?} capture={:?})",
        number,
        pb_id,
        cap_id
    );
    true
}
