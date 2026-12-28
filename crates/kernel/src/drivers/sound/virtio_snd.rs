//! Virtio Sound (virtio spec 1.2 §5.14) as an ALSA PCM backend.
//!
//! QEMU exposes it as `virtio-sound-pci` (modern device id 0x1059). The
//! driver brings up the control queue, the transmit (playback) queue and
//! the receive (capture) queue, queries the device's PCM stream
//! descriptors, and registers one ALSA card whose playback and capture
//! substreams feed ring data straight between the PCM core's DMA ring and
//! the virtqueues (no bounce copy: the ring is physically contiguous).
//!
//! Queues used: 0 control, 1 event, 2 tx, 3 rx. The event queue carries
//! device notifications (`virtio_snd_event`: jack connect/disconnect and
//! PCM period-elapsed/xrun). It is filled with device-writable buffers at
//! init and drained from the interrupt handler, from the PCM pointer path
//! and from control waits. Jack, channel-map and control-element metadata
//! are queried over the control queue at init; live jack presence is
//! updated from the event queue. The ALSA control core describes virtio
//! jacks and control elements through `ctl::ElementKind` arms; this module
//! exposes the hardware behind them (`jack_present`, and `ctl_read`/
//! `ctl_write` for element values) and builds `Card::elements` at
//! registration from the enumerated metadata (`mixer_elements`; only
//! single-member 32-bit controls are expressible through the one-i32
//! `Element` API today).
//!
//! Interrupt: the function's vector comes from the linuxkpi virtio IRQ KPI
//! (`kpi_virtio_irq_vector`, linuxkpi/virtio.rs) and the handler is
//! registered through `request_irq` (linuxkpi/irq.rs); the KPI arms the
//! device's MSI-X table entry when the handler is registered (INTx line as
//! the fallback) and the pool trampolines dispatch it. `virtio_snd_irq`
//! reads the ISR status byte to acknowledge, drains the event queue, and
//! then calls `Substream::period_elapsed` (pcm.rs:496) for each registered
//! substream. When the KPI returns no vector (pool exhausted, or neither
//! MSI-X nor an INTx line) the driver stays fully functional in polled
//! mode: the bounded 5 ms parks below are then the only wake mechanism.
//!
//! Locking: `VIRTIO_SND` guards the driver object; the control, event, tx
//! and rx virtqueues each have their own spinlock, and `mixer`
//! (jack/chmap/element metadata) is a leaf taken only inside an event-queue
//! drain or a `VIRTIO_SND` accessor. The PCM runtime spinlock is held when
//! `pointer()` runs: it only reaps completed requests (non-blocking
//! `try_wait_for`), posts new ones and drains the event queue, never waits.
//! Control requests (hw_params/trigger) run in process context with no PCM
//! lock held: their wait between queue polls parks in bounded slices
//! (`wait::park_slice`) instead of spinning on the used ring under the
//! queue lock. The IRQ handler runs in interrupt-gate context (IF=0): it
//! reads the ISR status, takes the event-queue lock to drain and re-post,
//! drops it, and only then calls `period_elapsed`, which re-enters the
//! backend's `pointer()` and drains the event queue itself. Every lock it
//! takes is a plain spinlock whose process-context holders already run
//! with interrupts masked, so the handler can never interrupt a holder on
//! its own CPU.
//!
//! Wiring: PCI init must call `init_pci(bus, device, function)` for the
//! device (see the report for the exact hook) and QEMU needs
//! `-device virtio-sound-pci,audiodev=snd0` (the documented
//! `DRAGOS_QEMU_SND=1` switch).

use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::ffi::{c_char, c_int, c_void};
use core::ptr::copy_nonoverlapping;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use crate::sync::spinlock::SpinLock;
use crate::arch::x86_64::pci::PciAddress;
use crate::drivers::virtio::{CommonCfg, DmaBuf, VirtQueue, VIRTQ_DESC_F_WRITE, VIRTIO_VENDOR_ID};
use crate::errno::*;
use crate::linuxkpi::irq::{request_irq, IRQ_HANDLED, IRQ_NONE};
use crate::linuxkpi::pci::{DevPmInfo, Device, PciDev};
use crate::linuxkpi::virtio::kpi_virtio_irq_vector;
use shared::memory::address::VirtAddr;
use super::ctl::{Element, ElementKind};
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
const CAP_ISR_CFG: u8 = 3;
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
const R_JACK_INFO: u32 = 0x0001;
const R_CHMAP_INFO: u32 = 0x0200;
const R_CTL_INFO: u32 = 0x0300;
const R_CTL_READ: u32 = 0x0302;
const R_CTL_WRITE: u32 = 0x0303;
const S_OK: u32 = 0x8000;
const DIR_OUTPUT: u8 = 0;
const DIR_INPUT: u8 = 1;
/// VIRTIO_SND_PCM_FMT_S16
const FMT_S16: u8 = 5;
/// VIRTIO_SND_PCM_RATE_48000
const RATE_48000: u8 = 7;
/// sizeof(struct virtio_snd_pcm_info)
const PCM_INFO_SIZE: u32 = 32;
/// sizeof(struct virtio_snd_jack_info)
const JACK_INFO_SIZE: u32 = 24;
/// sizeof(struct virtio_snd_chmap_info)
const CHMAP_INFO_SIZE: u32 = 24;
/// sizeof(struct virtio_snd_ctl_info)
const CTL_INFO_SIZE: u32 = 80;
/// sizeof(struct virtio_snd_ctl_value): the union every element value fits.
const CTL_VALUE_MAX: usize = 512;
/// sizeof(struct virtio_snd_ctl_iec958)
const CTL_IEC958_SIZE: usize = 176;
// VIRTIO_SND_CTL_TYPE_*: the `type` field of virtio_snd_ctl_info.
const CTL_TYPE_BOOLEAN: u32 = 0;
const CTL_TYPE_INTEGER: u32 = 1;
const CTL_TYPE_INTEGER64: u32 = 2;
const CTL_TYPE_ENUMERATED: u32 = 3;
const CTL_TYPE_BYTES: u32 = 4;
const CTL_TYPE_IEC958: u32 = 5;
/// VIRTIO_SND_F_CTLS: the device supports control elements, so the
/// `controls` field exists in the device config (offset 12).
const F_CTLS: u32 = 1 << 0;

// Event codes (linux/virtio_snd.h, `virtio_snd_event`).
/// A jack was plugged in; `data` is the jack id.
const EVT_JACK_CONNECTED: u32 = 0x1000;
/// A jack was unplugged; `data` is the jack id.
const EVT_JACK_DISCONNECTED: u32 = 0x1001;
/// A PCM period completed; `data` is the stream id.
const EVT_PCM_PERIOD_ELAPSED: u32 = 0x1100;
/// A PCM stream underran/overran; `data` is the stream id.
const EVT_PCM_XRUN: u32 = 0x1101;
/// A control element changed (only with VIRTIO_SND_F_CTLS).
#[allow(dead_code)]
const EVT_CTL_NOTIFY: u32 = 0x1200;

/// sizeof(struct virtio_snd_event).
const EVENT_SIZE: usize = 8;
/// Event buffers posted to the event queue: one 8-byte event each, all
/// inside one DMA page. Bounded well below the queue size QEMU advertises.
const EVENT_BUFS: usize = 16;

/// NUL-terminated diagnostic name for the registered IRQ handler
/// (`request_irq` copies it; it is never retained).
static IRQ_NAME: &[u8] = b"virtio-snd\0";
/// `dev_id` cookie for `request_irq` matching; the handler ignores it and
/// nothing ever dereferences it.
static IRQ_COOKIE: u8 = 0;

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

/// One jack the device described (`virtio_snd_jack_info`), with its live
/// connection status updated by the event queue.
#[derive(Clone, Copy)]
pub struct JackInfo {
    /// Device jack id (the index events carry). Kept with the entry so a
    /// failed query elsewhere in the list cannot shift ids.
    pub id: u32,
    /// Supported feature bitmap (`VIRTIO_SND_JACK_F_*`).
    pub features: u32,
    /// HDA pin configuration (default config; names the jack on Linux).
    pub defconf: u32,
    /// HDA pin capabilities.
    pub caps: u32,
    /// Current connection status (true = plugged in).
    pub connected: bool,
}

/// One channel map the device described (`virtio_snd_chmap_info`).
#[derive(Clone, Copy)]
pub struct ChmapInfo {
    /// Device channel-map id.
    pub id: u32,
    /// VIRTIO_SND_D_OUTPUT or VIRTIO_SND_D_INPUT.
    pub direction: u8,
    /// Number of valid entries in `positions`.
    pub channels: u8,
    /// VIRTIO_SND_CHMAP_* position values.
    pub positions: [u8; 18],
}

/// One control element the device described (`virtio_snd_ctl_info`), the
/// metadata a future ALSA control-core arm would turn into an element.
#[derive(Clone, Copy)]
pub struct CtlInfo {
    /// Device control-element id.
    pub id: u32,
    /// VIRTIO_SND_CTL_ROLE_* (undefined/volume/mute/gain).
    pub role: u32,
    /// VIRTIO_SND_CTL_TYPE_* (boolean/integer/.../iec958).
    pub kind: u32,
    /// Bitmap of VIRTIO_SND_CTL_ACCESS_* rights.
    pub access: u32,
    /// Number of members in the element value.
    pub count: u32,
    /// Index for an element with a non-unique name.
    pub index: u32,
    /// Name identifier string (device-written, NUL-padded).
    pub name: [u8; 44],
    /// Minimum, maximum and step for integer kinds.
    pub min: u32,
    pub max: u32,
    pub step: u32,
}

impl CtlInfo {
    /// Size in bytes of this element's value, from its type and member count.
    ///
    /// `virtio_snd_ctl_value` is a union of fixed-capacity arrays: one 32-bit
    /// word per member for BOOLEAN/INTEGER/ENUMERATED, one 64-bit word for
    /// INTEGER64, one byte for BYTES, and the fixed `virtio_snd_ctl_iec958`
    /// struct (single member) for IEC958. `None` for an unknown type, a
    /// zero/over-capacity count, or an IEC958 element without exactly one
    /// member -- the device's info would be malformed and no request that
    /// trusts it should be sent.
    fn value_len(&self) -> Option<usize> {
        let width = match self.kind {
            CTL_TYPE_BOOLEAN | CTL_TYPE_INTEGER | CTL_TYPE_ENUMERATED => 4,
            CTL_TYPE_INTEGER64 => 8,
            CTL_TYPE_BYTES => 1,
            CTL_TYPE_IEC958 => {
                return if self.count == 1 { Some(CTL_IEC958_SIZE) } else { None }
            }
            _ => return None,
        };
        let len = (self.count as usize).checked_mul(width)?;
        if len == 0 || len > CTL_VALUE_MAX {
            None
        } else {
            Some(len)
        }
    }
}

/// Everything the device reported about jacks, channel maps and control
/// elements, plus the live jack status the event queue maintains.
struct MixerState {
    jacks: Vec<JackInfo>,
    chmaps: Vec<ChmapInfo>,
    controls: Vec<CtlInfo>,
}

/// Build the ALSA control elements for the enumerated jacks and controls.
///
/// Called from `init_pci` on the local vectors *before* they move into
/// `MixerState`: the public `jacks()`/`controls()` accessors go through the
/// `VIRTIO_SND` global, which is only installed after the card registers.
/// Every element carries the device id in `Element.index`, so the ALSA id
/// bytes match the hardware id the read/write arms look up.
///
/// Only single-member 32-bit controls are expressible: `Element` carries one
/// i32 and `ctl_read`/`ctl_write` exchange exactly one 32-bit word for
/// BOOLEAN/INTEGER/ENUMERATED members. A BOOLEAN is a switch with the
/// identity 0..=1 range; INTEGER/ENUMERATED use the device's min/max.
/// INTEGER64/BYTES/IEC958 and multi-member controls are skipped.
fn mixer_elements(jacks: &[JackInfo], controls: &[CtlInfo]) -> Vec<Element> {
    let mut elements = Vec::new();
    for j in jacks {
        elements.push(Element {
            name: "Virtio Jack",
            index: j.id,
            kind: ElementKind::VirtioJackPresent { index: j.id },
            min: 0,
            max: 1,
        });
    }
    for c in controls {
        // One i32 per element: a multi-member control's value would not fit
        // the read/write arms' 4-byte buffer.
        if c.count != 1 {
            continue;
        }
        let (kind, min, max) = match c.kind {
            CTL_TYPE_BOOLEAN => (ElementKind::VirtioCtlSwitch { index: c.id }, 0, 1),
            CTL_TYPE_INTEGER | CTL_TYPE_ENUMERATED => {
                // The device range is u32, `Element` is i32: clamp, and skip
                // a malformed range -- `Element::write` clamps with
                // `i32::clamp`, which panics when min > max.
                let lo = c.min.min(i32::MAX as u32) as i32;
                let hi = c.max.min(i32::MAX as u32) as i32;
                if lo > hi {
                    continue;
                }
                (ElementKind::VirtioCtlVolume { index: c.id }, lo, hi)
            }
            _ => continue,
        };
        elements.push(Element {
            name: "Virtio Control",
            index: c.id,
            kind,
            min,
            max,
        });
    }
    elements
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

/// Event queue state: the queue itself, the device-writable event slots, and
/// how many descriptors are currently posted. Guarded by its own spinlock.
struct EventState {
    q: VirtQueue,
    /// EVENT_BUFS 8-byte event slots inside one page-sized DMA buffer.
    buf: DmaBuf,
    /// Descriptor slots posted to the device (clamped to the queue size).
    posted: usize,
}

impl EventState {
    /// Fill the event queue with device-writable event slots and kick it.
    /// One kick for the whole batch; the device retires them one by one.
    fn post_all(&mut self) {
        let bufs = EVENT_BUFS.min(self.q.queue_size() as usize);
        for i in 0..bufs {
            self.q.post_buffer(
                i as u16,
                self.buf.phys().0 + (i * EVENT_SIZE) as u64,
                EVENT_SIZE as u32,
                VIRTQ_DESC_F_WRITE,
            );
        }
        self.posted = bufs;
        if bufs > 0 {
            self.q.notify();
        }
    }
}

pub struct VirtioSnd {
    /// Control virtqueue: one request at a time, serialised by `ctl_mutex`.
    control: SpinLock<VirtQueue>,
    /// Event virtqueue: device notifications. None when the device offers no
    /// event queue (the driver then has no jack/period events).
    event: Option<SpinLock<EventState>>,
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
    /// Jack/chmap/control-element metadata and live jack status. Leaf lock:
    /// taken inside an event-queue drain (event lock held) or an accessor
    /// (VIRTIO_SND lock dropped first), never the other way round.
    mixer: SpinLock<MixerState>,
    /// Event counters for diagnostics: PCM period elapsed, PCM xrun,
    /// jack connect/disconnect.
    evt_period: AtomicU64,
    evt_xrun: AtomicU64,
    evt_jack: AtomicU64,
    /// ISR status window mapped at probe (0 when the function has no ISR
    /// capability); reading it acknowledges the device interrupt.
    isr_base: u64,
    /// IDT vector the IRQ handler was registered on (0 = polled mode).
    irq: AtomicU32,
    /// The registered PCM substreams (indexed PLAYBACK/CAPTURE), for the
    /// IRQ handler's period-elapsed call. Weak: the card registry owns
    /// them, and a strong ref here would close the cycle
    /// Substream -> backend -> VirtioSnd -> Substream.
    substreams: [SpinLock<Option<Weak<Substream>>>; 2],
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
            // Drain the event queue between polls: the wait is where device
            // events would otherwise sit unnoticed for a whole request.
            self.poll_events();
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

    /// One item-information query: request `{code, start_id, count, size}`
    /// answered by a status header followed by `count * size` payload bytes.
    /// Returns the payload of item `id` as a slice of `resp` when the device
    /// accepted the request.
    fn query_item<'a>(&self, code: u32, id: u32, size: u32, resp: &'a mut [u8]) -> Option<&'a [u8]> {
        let mut req = [0u8; 16];
        req[0..4].copy_from_slice(&code.to_le_bytes());
        req[4..8].copy_from_slice(&id.to_le_bytes()); // start_id
        req[8..12].copy_from_slice(&1u32.to_le_bytes()); // count
        req[12..16].copy_from_slice(&size.to_le_bytes()); // entry size
        self.control(&req, resp).ok()?;
        let status = u32::from_le_bytes(resp[0..4].try_into().unwrap());
        if status != S_OK {
            return None;
        }
        Some(&resp[4..4 + size as usize])
    }

    /// Enumerate the physical jacks (`VIRTIO_SND_R_JACK_INFO`).
    fn query_jack_info(&self, count: u32) -> Vec<JackInfo> {
        let mut jacks = Vec::new();
        for id in 0..count {
            let mut resp = [0u8; 4 + JACK_INFO_SIZE as usize];
            let Some(e) = self.query_item(R_JACK_INFO, id, JACK_INFO_SIZE, &mut resp) else {
                crate::dprintln!("[virtio-snd] jack {} info unavailable", id);
                continue;
            };
            // struct virtio_snd_jack_info: hda_fn_nid(0), features(4),
            // hda_reg_defconf(8), hda_reg_caps(12), connected(16),
            // padding(17..24).
            jacks.push(JackInfo {
                id,
                features: u32::from_le_bytes(e[4..8].try_into().unwrap()),
                defconf: u32::from_le_bytes(e[8..12].try_into().unwrap()),
                caps: u32::from_le_bytes(e[12..16].try_into().unwrap()),
                connected: e[16] != 0,
            });
        }
        jacks
    }

    /// Enumerate the channel maps (`VIRTIO_SND_R_CHMAP_INFO`).
    fn query_chmap_info(&self, count: u32) -> Vec<ChmapInfo> {
        let mut chmaps = Vec::new();
        for id in 0..count {
            let mut resp = [0u8; 4 + CHMAP_INFO_SIZE as usize];
            let Some(e) = self.query_item(R_CHMAP_INFO, id, CHMAP_INFO_SIZE, &mut resp) else {
                crate::dprintln!("[virtio-snd] chmap {} info unavailable", id);
                continue;
            };
            // struct virtio_snd_chmap_info: hda_fn_nid(0), direction(4),
            // channels(5), positions(6..24).
            let mut positions = [0u8; 18];
            positions.copy_from_slice(&e[6..24]);
            chmaps.push(ChmapInfo {
                id,
                direction: e[4],
                channels: e[5],
                positions,
            });
        }
        chmaps
    }

    /// Enumerate the control elements (`VIRTIO_SND_R_CTL_INFO`), only when
    /// the device offered VIRTIO_SND_F_CTLS.
    fn query_ctl_info(&self, count: u32) -> Vec<CtlInfo> {
        let mut controls = Vec::new();
        for id in 0..count {
            let mut resp = [0u8; 4 + CTL_INFO_SIZE as usize];
            let Some(e) = self.query_item(R_CTL_INFO, id, CTL_INFO_SIZE, &mut resp) else {
                crate::dprintln!("[virtio-snd] control {} info unavailable", id);
                continue;
            };
            // struct virtio_snd_ctl_info: hda_fn_nid(0), role(4), type(8),
            // access(12), count(16), index(20), name(24..68), value union
            // (integer min/max/step at 68/72/76).
            let mut name = [0u8; 44];
            name.copy_from_slice(&e[24..68]);
            controls.push(CtlInfo {
                id,
                role: u32::from_le_bytes(e[4..8].try_into().unwrap()),
                kind: u32::from_le_bytes(e[8..12].try_into().unwrap()),
                access: u32::from_le_bytes(e[12..16].try_into().unwrap()),
                count: u32::from_le_bytes(e[16..20].try_into().unwrap()),
                index: u32::from_le_bytes(e[20..24].try_into().unwrap()),
                name,
                min: u32::from_le_bytes(e[68..72].try_into().unwrap()),
                max: u32::from_le_bytes(e[72..76].try_into().unwrap()),
                step: u32::from_le_bytes(e[76..80].try_into().unwrap()),
            });
        }
        controls
    }

    /// The enumerated metadata of control element `ctl_id`, if the device
    /// reported one. Takes `mixer` briefly and drops it: callers must not
    /// hold it across `control()`, whose event drain takes it again
    /// (AGENTS.md §16.12, and `mixer` is a non-reentrant leaf).
    fn ctl_info(&self, ctl_id: u32) -> Option<CtlInfo> {
        self.mixer.lock().controls.iter().find(|c| c.id == ctl_id).copied()
    }

    /// Drain completed event buffers, dispatch them and re-post them.
    /// Returns whether any used entry was consumed. Never blocks and takes
    /// only the event-queue and mixer locks (both leaves), so it is safe
    /// from the PCM pointer path (runtime lock held) and from the IRQ
    /// handler (interrupt-gate context).
    fn poll_events(&self) -> bool {
        let Some(events) = self.event.as_ref() else { return false };
        let mut ev = events.lock();
        let mut reposted = false;
        let mut drained = false;
        // At most `posted` entries can be complete; the bound also stops a
        // misbehaving device from keeping this loop alive forever.
        for _ in 0..ev.posted {
            let Some((id, len)) = ev.q.try_pop_used() else { break };
            drained = true;
            let idx = id as usize;
            if idx >= ev.posted {
                // A used id we never posted: nothing to re-post, and the
                // descriptor index would be out of range.
                continue;
            }
            if len as usize >= EVENT_SIZE {
                let base = ev.buf.virt_addr().0 as usize + idx * EVENT_SIZE;
                // SAFETY: idx < posted <= EVENT_BUFS slots fit in the
                // page-sized DMA buffer, and the device wrote at least
                // EVENT_SIZE bytes (checked above). Both words are
                // naturally aligned: the base is page-aligned.
                let (code, data) = unsafe {
                    (
                        core::ptr::read_volatile(base as *const u32),
                        core::ptr::read_volatile((base + 4) as *const u32),
                    )
                };
                self.dispatch_event(code, data);
            }
            // Hoisted: ev.buf must be read before ev.q is mutably borrowed
            // (both are fields of ev, so the combined expression is E0502).
            let ev_phys = ev.buf.phys().0 + (idx * EVENT_SIZE) as u64;
            ev.q.post_buffer(id as u16, ev_phys, EVENT_SIZE as u32, VIRTQ_DESC_F_WRITE);
            reposted = true;
        }
        if reposted {
            ev.q.notify();
        }
        drained
    }

    /// Apply one `virtio_snd_event` to the driver's state. Called with the
    /// event queue lock held; the mixer lock is a leaf under it.
    fn dispatch_event(&self, code: u32, data: u32) {
        match code {
            EVT_JACK_CONNECTED | EVT_JACK_DISCONNECTED => {
                let connected = code == EVT_JACK_CONNECTED;
                {
                    let mut m = self.mixer.lock();
                    if let Some(j) = m.jacks.iter_mut().find(|j| j.id == data) {
                        j.connected = connected;
                    }
                }
                // A jack change is a SNDRV_CTL_EVENT_ELEM for the matching
                // element, but the notify path is not wired yet: ctl.rs's
                // push_event is private (notify_elem needs the card number,
                // which this driver does not store). The element's value is
                // still live where the mixer is enumerated.
                self.evt_jack.fetch_add(1, Ordering::Relaxed);
            }
            EVT_PCM_PERIOD_ELAPSED => {
                // One-shot bring-up trace: proves the IRQ path delivered a
                // PCM event without printing once per period (event counts
                // are not exposed to user space yet - see the report).
                if self.evt_period.fetch_add(1, Ordering::Relaxed) == 0 {
                    crate::dprintln!(
                        "[virtio-snd] first PCM period-elapsed event (stream {})",
                        data
                    );
                }
            }
            EVT_PCM_XRUN => {
                self.evt_xrun.fetch_add(1, Ordering::Relaxed);
            }
            _ => {}
        }
    }

    /// Read (and thereby clear) the device's ISR status byte. Returns 0
    /// when no ISR capability was mapped.
    fn ack_isr(&self) -> u8 {
        if self.isr_base == 0 {
            return 0;
        }
        // SAFETY: isr_base is the ISR config window mapped at probe; the
        // read is the documented interrupt acknowledgement and has no
        // side effect beyond clearing the status bits.
        unsafe { core::ptr::read_volatile(self.isr_base as *const u8) }
    }

    /// The registered PCM substream for one direction, if the card is up.
    fn substream(&self, slot: usize) -> Option<Arc<Substream>> {
        // Bind and drop the guard before `upgrade` hands out the Arc
        // (AGENTS.md §16.12: no lock temporary may outlive its statement).
        let weak = { self.substreams[slot].lock().clone() };
        weak?.upgrade()
    }

    /// Run one interrupt: acknowledge the device, drain the event queue,
    /// and tell the PCM core that a period may have elapsed. Returns
    /// whether the interrupt looked like ours.
    ///
    /// Called from the KPI pool trampoline (`linuxkpi/irq.rs`) in
    /// interrupt-gate context (IF=0): only plain spinlocks are taken,
    /// never a waiting lock. `period_elapsed` is the documented IRQ-side
    /// entry (`pcm.rs:494-504`); it re-enters `Backend::pointer`, which
    /// drains the event queue itself, so the event lock is released first.
    fn service_irq(&self) -> bool {
        let isr = self.ack_isr();
        let drained = self.poll_events();
        // A delivered interrupt means a queue advanced (or config
        // changed): recompute the pointer for both streams. period_elapsed
        // is state-gated, so an idle stream costs one lock.
        for slot in [PLAYBACK, CAPTURE] {
            if let Some(pcm) = self.substream(slot) {
                pcm.period_elapsed();
            }
        }
        isr != 0 || drained
    }
}

/// The registered device, if any. The `VIRTIO_SND` guard is dropped before
/// returning: every caller below then takes `mixer` on its own (AGENTS.md
/// §16.12 - no lock temporary may outlive its statement into a second lock).
fn registered() -> Option<Arc<VirtioSnd>> {
    let dev = { VIRTIO_SND.lock().clone() };
    dev
}

/// KPI IRQ handler for the virtio-snd function. The pool trampolines in
/// `linuxkpi/irq.rs` call it with IF=0 and the kernel GS active, and send the
/// LAPIC EOI after dispatch, so the handler takes no PIC/LAPIC action.
extern "C" fn virtio_snd_irq(_irq: c_int, _dev_id: *mut c_void) -> c_int {
    let Some(dev) = registered() else { return IRQ_NONE };
    if dev.service_irq() {
        IRQ_HANDLED
    } else {
        IRQ_NONE
    }
}

/// Presence of jack `index`: `Some(connected)` when the device reported that
/// jack, `None` otherwise (or before the card is registered). This is the
/// hardware read behind `ctl::ElementKind::VirtioJackPresent`.
/// Matched by device id, not list position: a jack whose info query failed
/// is absent from the list without renumbering the others.
pub fn jack_present(index: u32) -> Option<bool> {
    let dev = registered()?;
    let m = dev.mixer.lock();
    m.jacks.iter().find(|j| j.id == index).map(|j| j.connected)
}

/// Snapshot of the jacks the device reported, with live connection status.
pub fn jacks() -> Vec<JackInfo> {
    let Some(dev) = registered() else { return Vec::new() };
    dev.mixer.lock().jacks.clone()
}

/// Snapshot of the channel maps the device reported.
pub fn chmaps() -> Vec<ChmapInfo> {
    let Some(dev) = registered() else { return Vec::new() };
    dev.mixer.lock().chmaps.clone()
}

/// Snapshot of the control-element metadata the device reported.
pub fn controls() -> Vec<CtlInfo> {
    let Some(dev) = registered() else { return Vec::new() };
    dev.mixer.lock().controls.clone()
}

/// Read control element `ctl_id` into `value` (`VIRTIO_SND_R_CTL_READ`),
/// returning the number of value bytes written.
///
/// Layout (linux/virtio_snd.h): the request is one `virtio_snd_ctl_hdr`
/// (`code`, `control_id`); the device answers a `virtio_snd_hdr` status
/// followed by a `virtio_snd_ctl_value`, both device-written into the one
/// inbound descriptor. The existing one-out/one-in `control()` helper
/// therefore expresses the request as-is -- no third descriptor is needed.
///
/// `ctl_id` must be one the init-time enumeration reported, and `value`
/// must hold at least the element's value size (its `virtio_snd_ctl_info`
/// type times member count): the element's count is validated against the
/// 512-byte `virtio_snd_ctl_value` union before any request is sent.
/// Returns `EINVAL` for an unknown id or a short buffer, `ENODEV` before the
/// card is registered, and `EIO` when the queue or the device status fails.
pub fn ctl_read(ctl_id: u32, value: &mut [u8]) -> KResult<usize> {
    let dev = registered().ok_or(ENODEV)?;
    let info = dev.ctl_info(ctl_id).ok_or(EINVAL)?;
    let len = info.value_len().ok_or(EINVAL)?;
    if value.len() < len {
        return Err(EINVAL);
    }
    // struct virtio_snd_ctl_hdr: hdr.code, control_id.
    let mut req = [0u8; 8];
    req[0..4].copy_from_slice(&R_CTL_READ.to_le_bytes());
    req[4..8].copy_from_slice(&ctl_id.to_le_bytes());
    // Response: 4-byte status header, then the value payload.
    let mut resp = [0u8; 4 + CTL_VALUE_MAX];
    dev.control(&req, &mut resp[..4 + len]).map_err(|_| EIO)?;
    if u32::from_le_bytes(resp[0..4].try_into().unwrap()) != S_OK {
        return Err(EIO);
    }
    value[..len].copy_from_slice(&resp[4..4 + len]);
    Ok(len)
}

/// Write `value` to control element `ctl_id` (`VIRTIO_SND_R_CTL_WRITE`).
///
/// Layout: the request is one `virtio_snd_ctl_hdr` immediately followed by
/// the `virtio_snd_ctl_value` payload in the same outbound descriptor; the
/// device answers the 4-byte `virtio_snd_hdr` status only. As for
/// `ctl_read`, `ctl_id` must be an enumerated element and the payload is
/// validated against its `virtio_snd_ctl_info`; `value` must be exactly the
/// element's value size (a longer slice would silently drop trailing bytes).
/// Returns `EINVAL` for an unknown id or a size mismatch, `ENODEV` before
/// registration and `EIO` when the queue or the device status fails.
pub fn ctl_write(ctl_id: u32, value: &[u8]) -> KResult<()> {
    let dev = registered().ok_or(ENODEV)?;
    let info = dev.ctl_info(ctl_id).ok_or(EINVAL)?;
    let len = info.value_len().ok_or(EINVAL)?;
    if value.len() != len {
        return Err(EINVAL);
    }
    let mut req = [0u8; 8 + CTL_VALUE_MAX];
    req[0..4].copy_from_slice(&R_CTL_WRITE.to_le_bytes());
    req[4..8].copy_from_slice(&ctl_id.to_le_bytes());
    req[8..8 + len].copy_from_slice(value);
    let mut resp = [0u8; 4];
    dev.control(&req[..8 + len], &mut resp).map_err(|_| EIO)?;
    if u32::from_le_bytes(resp[0..4].try_into().unwrap()) != S_OK {
        return Err(EIO);
    }
    Ok(())
}

/// Event counters: (PCM period elapsed, PCM xrun, jack connect/disconnect).
pub fn event_counters() -> (u64, u64, u64) {
    let Some(dev) = registered() else { return (0, 0, 0) };
    (
        dev.evt_period.load(Ordering::Relaxed),
        dev.evt_xrun.load(Ordering::Relaxed),
        dev.evt_jack.load(Ordering::Relaxed),
    )
}

/// IRQ vector registered for the virtio-snd function (0 = polled mode, the
/// bounded-park fallback).
pub fn irq_vector() -> u32 {
    let Some(dev) = registered() else { return 0 };
    dev.irq.load(Ordering::Acquire)
}

/// Hardware position in frames inside the ring buffer, from the byte
/// counters.
///
/// `completed` accumulates the descriptor lengths (bytes) and `buffer_bytes`
/// is the ring size in bytes, but `Backend::pointer` is specified in frames
/// (pcm.rs: `Hardware position in frames inside the ring buffer`): the PCM
/// core's `hw_ptr`/`appl_ptr` arithmetic, its period/buffer sizes, `min_align`
/// and the `pos >= buffer_size` clamp in `update_hw_ptr0` are all frame-based.
/// Returning bytes here made every completed period (period_bytes, e.g. 4096
/// bytes, is never below buffer_size frames for the periods the core picks)
/// clamp to position 0, so `hw_ptr` never moved: capture reads timed out with
/// EIO even while the device was retiring rx buffers.
fn ring_pos_frames(completed: usize, buffer_bytes: usize, frame_bytes: usize) -> usize {
    if buffer_bytes == 0 || frame_bytes == 0 {
        0
    } else {
        (completed % buffer_bytes) / frame_bytes
    }
}

/// Surface the device's completion status for a retired xfer chain.
///
/// The 8-byte status descriptor is device-writable and QEMU fills it with
/// `VIRTIO_SND_S_OK` (0x8000) on success, `VIRTIO_SND_S_IO_ERR`/`BAD_MSG`/...
/// on failure (virtio spec 5.14.6.6.6). `Backend::pointer` has no error return,
/// so a non-OK status is logged rather than silently dropped.
fn check_xfer_status(headers: &DmaBuf, slot: usize, dir: &str) {
    // SAFETY: `headers` is a page-sized DMA buffer with one 16-byte header per
    // slot, so slot * 16 + 8 is inside it; the device wrote the status word
    // when it retired the chain (the caller only calls this post-retire).
    let status = unsafe {
        core::ptr::read_volatile(
            (headers.virt_addr().0 as usize + slot * 16 + 8) as *const u32,
        )
    };
    if status != S_OK {
        crate::dprintln!(
            "[virtio-snd] {} slot {} retired with device status {:#x}",
            dir, slot, status
        );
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
                    check_xfer_status(&st.headers, i, "tx");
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
        let pos = ring_pos_frames(st.completed, st.buffer_bytes, st.frame_bytes);
        // The pointer path is the one the PCM core calls continuously while
        // a stream runs, so it is also where device events get drained.
        self.dev.poll_events();
        pos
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
                    check_xfer_status(&st.headers, i, "rx");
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
        let pos = ring_pos_frames(st.completed, st.buffer_bytes, st.frame_bytes);
        // See the playback pointer: events drain with the pointer polls.
        self.dev.poll_events();
        pos
    }
}

/// The linuxkpi `pci_dev` describing this function, for the virtio IRQ KPI.
///
/// The in-tree driver talks to the arch PCI layer directly, so no `PciDev`
/// was ever allocated for it (`linuxkpi/pci.rs` only builds one during probe
/// dispatch). `kpi_virtio_irq_vector` reads exactly `bdf` and `irq` and may
/// write `irq` back (linuxkpi/virtio.rs:347-367), so a stack copy carrying
/// the real identity is a faithful `pci_dev` for that call; the vector it
/// allocates is recorded in the KPI transport slot keyed by bdf, not in
/// this copy.
fn kpi_pci_dev(bus: u8, device: u8, function: u8) -> PciDev {
    PciDev {
        vendor: VIRTIO_VENDOR_ID,
        device: VIRTIO_DEVICE_SOUND,
        class_code: 0x04_01_00, // multimedia audio controller
        bdf: (u32::from(bus) << 16) | (u32::from(device) << 8) | u32::from(function),
        dev: Device {
            init_name: core::ptr::null(),
            parent: core::ptr::null_mut(),
            driver_data: core::ptr::null_mut(),
            power: DevPmInfo {
                can_wakeup: false,
                wakeup_enabled: false,
            },
        },
        irq: 0,
        revision: 0,
        subsystem_vendor: 0,
        subsystem_device: 0,
        devfn: (u32::from(device) << 3) | u32::from(function),
        cfg_size: 256,
        bus: core::ptr::null_mut(),
        multifunction: 0,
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
    // ISR status window (optional capability): the IRQ handler reads one
    // byte from it to acknowledge the device. 0 when the function has none.
    let isr_base = match find_cap(&addr, CAP_ISR_CFG) {
        Some(isr_cap) => get_bar(isr_cap.bar)
            .map(|bar| bar.0 + u64::from(isr_cap.offset))
            .unwrap_or(0),
        None => 0,
    };

    let cfg = |off: u32| -> u32 {
        // SAFETY: `off` is a 4-byte-aligned field of the mapped device
        // config BAR, read as a volatile device register.
        unsafe { core::ptr::read_volatile((device_cfg.0 + u64::from(off)) as *const u32) }
    };

    // Reset, then acknowledge + driver, as virtio §3.1.1 requires.
    unsafe {
        common.write_u8(REG_DEVICE_STATUS, 0);
        common.write_u8(REG_DEVICE_STATUS, STATUS_ACKNOWLEDGE);
        common.write_u8(REG_DEVICE_STATUS, STATUS_ACKNOWLEDGE | STATUS_DRIVER);
    }
    // Feature negotiation: VIRTIO_F_VERSION_1 (bit 32) is required.
    // VIRTIO_SND_F_CTLS (bit 0) is accepted when offered so the
    // control-element count in the device config is valid; the elements
    // themselves are only exposed once the ALSA control core can describe
    // them.
    let ctl_feature = {
        // SAFETY: feature registers belong to the device's common config,
        // which is mapped and idle (no other driver owns this device).
        unsafe {
            common.write_u32(REG_DEVICE_FEATURE_SELECT, 1);
            if common.read_u32(REG_DEVICE_FEATURE) & 1 == 0 {
                return false;
            }
            common.write_u32(REG_DEVICE_FEATURE_SELECT, 0);
            common.read_u32(REG_DEVICE_FEATURE) & F_CTLS != 0
        }
    };
    // SAFETY: same registers; the driver feature words mirror the bits
    // accepted above, and the status write is the feature handshake.
    unsafe {
        common.write_u32(REG_DRIVER_FEATURE_SELECT, 1);
        common.write_u32(REG_DRIVER_FEATURE, 1);
        common.write_u32(REG_DRIVER_FEATURE_SELECT, 0);
        common.write_u32(REG_DRIVER_FEATURE, if ctl_feature { F_CTLS } else { 0 });
        common.write_u8(
            REG_DEVICE_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
        );
        if common.read_u8(REG_DEVICE_STATUS) & STATUS_FEATURES_OK == 0 {
            return false;
        }
    }

    // Queue 0: control; queue 1: event; queue 2: tx (playback); queue 3: rx
    // (capture). Each queue is selected, sized, set up and enabled before
    // moving on.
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
    // The event queue is optional like rx: without it the driver simply has
    // no device notifications (jack state stays at its init-time snapshot).
    let event = mk_queue(1);
    // Capture is optional: a device without an rx queue still plays back.
    let rx = mk_queue(3).map(SpinLock::new);

    // SAFETY: all queues are configured; enter the driver-ok state.
    unsafe {
        common.write_u8(
            REG_DEVICE_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
        );
    }

    // struct virtio_snd_config: jacks(0), streams(4), chmaps(8),
    // controls(12, only when VIRTIO_SND_F_CTLS is negotiated). Read after
    // DRIVER_OK, like Linux's probe: the counts are device configuration
    // the device may only publish once it is live.
    let jack_count = cfg(0);
    let stream_count = cfg(4);
    let chmap_count = cfg(8);
    let ctl_count = if ctl_feature { cfg(12) } else { 0 };

    let (Some(ctl_req), Some(ctl_resp)) = (DmaBuf::new(4096), DmaBuf::new(4096)) else {
        return false;
    };
    let mut dev = VirtioSnd {
        control: SpinLock::new(control),
        event: None,
        tx: SpinLock::new(tx),
        rx,
        ctl_mutex: Mutex::new(),
        wedged: AtomicBool::new(false),
        ctl_req,
        ctl_resp,
        streams: Vec::new(),
        mixer: SpinLock::new(MixerState {
            jacks: Vec::new(),
            chmaps: Vec::new(),
            controls: Vec::new(),
        }),
        evt_period: AtomicU64::new(0),
        evt_xrun: AtomicU64::new(0),
        evt_jack: AtomicU64::new(0),
        isr_base,
        irq: AtomicU32::new(0),
        substreams: [SpinLock::new(None), SpinLock::new(None)],
    };
    let streams = dev.query_pcm_info(stream_count);
    dev.streams = streams;
    // Jack/chmap/control-element enumeration. Each query is a normal control
    // request; a device that does not implement the family answers NOT_SUPP
    // and the count stays zero (QEMU 11.1.4: all three are unimplemented).
    let jacks = if jack_count > 0 { dev.query_jack_info(jack_count) } else { Vec::new() };
    let chmaps = if chmap_count > 0 { dev.query_chmap_info(chmap_count) } else { Vec::new() };
    let controls = if ctl_count > 0 { dev.query_ctl_info(ctl_count) } else { Vec::new() };
    let (jack_total, chmap_total, ctl_total) = (jacks.len(), chmaps.len(), controls.len());
    // Element list from the same locals the mixer state gets: the public
    // accessors would need VIRTIO_SND, installed only after registration.
    let elements = mixer_elements(&jacks, &controls);
    *dev.mixer.lock() = MixerState { jacks, chmaps, controls };
    // Event queue: fill it with device-writable 8-byte slots. The device
    // retires them as events arrive and `poll_events` re-posts them.
    if let (Some(q), Some(buf)) = (event, DmaBuf::new(4096)) {
        let mut ev = EventState { q, buf, posted: 0 };
        ev.post_all();
        dev.event = Some(SpinLock::new(ev));
    }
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
            let substream = Substream::new(meta(PLAYBACK, "VirtioSnd"), Arc::new(backend));
            *dev.substreams[PLAYBACK].lock() = Some(Arc::downgrade(&substream));
            Some(substream)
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
            let substream = Substream::new(meta(CAPTURE, "VirtioSnd Capture"), Arc::new(backend));
            *dev.substreams[CAPTURE].lock() = Some(Arc::downgrade(&substream));
            Some(substream)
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
        // One element per enumerated jack and per single-member 32-bit
        // control; the read/write arms resolve the device lazily through
        // VIRTIO_SND (installed below, after this registration).
        elements,
        pcms: Vec::from([Pcm {
            device: 0,
            id: String::from("VirtioSnd"),
            name: String::from("Virtio Sound"),
            dev_class: 0,
            dev_subclass: 0,
            streams: [playback, capture],
        }]),
    });
    // Interrupt delivery: resolve this function's KPI pool vector and
    // register the event handler. The KPI records the MSI-X table entry
    // during the call and arms it inside request_irq (linuxkpi/virtio.rs)
    // -- after the device reset above, which would otherwise clear the
    // per-queue MSI-X vectors. With no vector (pool exhausted, or neither
    // MSI-X nor an INTx line) the bounded 5 ms parks stay the only wake
    // mechanism, exactly as before.
    let mut pdev = kpi_pci_dev(bus, device, function);
    // SAFETY: `pdev` describes this live PCI function; the KPI only reads
    // its bdf/irq fields and may write irq back (linuxkpi/virtio.rs:347-367).
    let vector = unsafe { kpi_virtio_irq_vector(&mut pdev) };
    dev.irq.store(vector, Ordering::Release);
    *VIRTIO_SND.lock() = Some(dev);
    crate::println!(
        "[virtio-snd] card {} registered (playback={:?} capture={:?} jacks={} chmaps={} controls={})",
        number,
        pb_id,
        cap_id,
        jack_total,
        chmap_total,
        ctl_total
    );
    if vector != 0 {
        // Caller contract of request_irq: the handler is valid for
        // `vector` (the KPI trampoline dispatches it), the dev_id cookie is
        // a static that outlives the registration, and the name is copied.
        let rc = request_irq(
            vector,
            Some(virtio_snd_irq),
            0,
            IRQ_NAME.as_ptr() as *const c_char,
            core::ptr::addr_of!(IRQ_COOKIE) as *mut c_void,
        );
        if rc == 0 {
            crate::dprintln!("[virtio-snd] irq {:#x} registered", vector);
        } else {
            crate::dprintln!(
                "[virtio-snd] request_irq({:#x}) failed rc={}; polled mode",
                vector,
                rc
            );
        }
    } else {
        crate::dprintln!("[virtio-snd] no irq vector; polled mode (5 ms parks)");
    }
    true
}
