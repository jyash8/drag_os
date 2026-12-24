//! Minimal xHCI (USB 3.x / 2.x) host controller driver.
//!
//! Supports HID boot-protocol keyboards and mice end-to-end:
//! controller reset → port reset → enable-slot → address-device →
//! control transfers (descriptors, SET_CONFIG, SET_PROTOCOL boot) →
//! interrupt IN endpoints polled by the timer tick, feeding per-device evdev
//! nodes (/dev/input/eventN, one minor per physical device) and stdin.
//!
//! ponytail: polled event ring (no MSI/MSI-X), boot protocol only.
//! Hotplug connect/disconnect is detected in the timer tick but serviced from
//! the idle loop (service_hotplug): input_alloc/free + uevent broadcast take
//! SCHEDULER and heap-allocate, both banned in IRQ context. Upgrade path:
//! MSI + full HID report-descriptor parsing when a consumer appears.

#![allow(unused)]

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use alloc::collections::VecDeque;

use crate::sync::spinlock::SpinLock;
use crate::arch::x86_64::pci::{self, PciAddress};
use crate::drivers::virtio::DmaBuf;

use shared::boot::boot_info::HHDM_BASE;
use shared::memory::address::VirtAddr;
use shared::memory::allocator::FrameAllocator;

// ── Capability registers (mmio base + …) ─────────────────────────────────────
const CAPLENGTH: usize = 0x00; // u8: op-reg base
const HCSPARAMS1: usize = 0x04; // MaxSlots [7:0], MaxPorts [31:24]
const HCCPARAMS1: usize = 0x10; // CSZ bit2
const DBOFF: usize = 0x14; // ×4
const RTSOFF: usize = 0x18; // ×4

// ── Operational registers ────────────────────────────────────────────────────
const OP_USBCMD: usize = 0x00;
const OP_PAGESIZE: usize = 0x08;
const OP_USBSTS: usize = 0x04;
const OP_CRCR: usize = 0x18;
const OP_DCBAAP: usize = 0x30;
const OP_CONFIG: usize = 0x38;
const OP_PORTS: usize = 0x400;

const USBCMD_RS: u32 = 1 << 0;
const USBCMD_HCRST: u32 = 1 << 1;
const USBSTS_CNR: u32 = 1 << 10;

const PSC_CCS: u32 = 1 << 0;
const PSC_PED: u32 = 1 << 1;
const PSC_PR: u32 = 1 << 4;
const PSC_PP: u32 = 1 << 9;
const PSC_CSC: u32 = 1 << 17;
const PSC_PEC: u32 = 1 << 18;
const PSC_SPEED_SHIFT: u32 = 10;

// ── Runtime registers (rt_base + …) ──────────────────────────────────────────
const RT_IR0: usize = 0x20;
const IR_IMAN: usize = 0x00;
const IR_IMOD: usize = 0x04;
const IR_ERSTSZ: usize = 0x08;
const IR_ERSTBA: usize = 0x10;
const IR_ERDP: usize = 0x18;

// ── TRB types ([15:10] of control word) ──────────────────────────────────────
const TRB_NORMAL: u32 = 1;
const TRB_SETUP_STAGE: u32 = 2;
const TRB_DATA_STAGE: u32 = 3;
const TRB_STATUS_STAGE: u32 = 4;
const TRB_LINK: u32 = 6;
const TRB_ENABLE_SLOT: u32 = 9;
const TRB_ADDRESS_DEVICE: u32 = 11;
const TRB_CONFIG_EP: u32 = 12;
const TRB_EVALUATE_CTX: u32 = 13;
const TRB_RESET_EP: u32 = 14;
const TRB_SET_DEQ: u32 = 16; // Set TR Dequeue Pointer (15 = Stop EP; xHCI spec Table 6-2)
const TRB_DISABLE_SLOT: u32 = 10;
const TRB_TRANSFER_EVENT: u32 = 32;
const TRB_CMD_COMPLETION: u32 = 33;

const F_CH: u32 = 1 << 4;
const F_IOC: u32 = 1 << 5;
const F_IDT: u32 = 1 << 6;
const F_DIR_IN: u32 = 1 << 16;
/// Start Isoch ASAP: the controller may begin the isoch TD at the next
/// service opportunity instead of waiting for the Frame ID written in the
/// TRB status dword. We never schedule against absolute frame numbers.
const F_SIA: u32 = 1 << 31;

// ── Endpoint types (EP context DW1 bits 5:3, xHCI Table 6-8) ─────────────────
const EP_TYPE_ISOC_OUT: u32 = 1;
const EP_TYPE_ISOC_IN: u32 = 5;

/// Isochronous packets kept in flight per endpoint. Eight microframes is
/// ~1 ms of bus time at high speed: enough to survive one idle-loop pass
/// without stalling, small enough that a stopped stream drains quickly.
const MAX_ISOC_INFLIGHT: usize = 8;
/// Isochronous IN staging packets (each `packet_bytes` long) and the
/// completed-packet queue the class driver drains.
const MAX_ISOC_IN_PACKETS: usize = 16;
const MAX_ISOC_DONE: usize = 32;

/// How long a runtime isoc reconfigure waits for the controller to retire the
/// TRBs it already owns, in TICKS (1000 Hz). A full staging ring is sixteen
/// packets -- ~2 ms at high-speed microframe cadence -- so 100 ms is generous
/// headroom for a loaded controller while still bounding a wedged one. The
/// wait parks between polls (XHCI released), so the deadline really advances.
const ISOC_RECONFIG_DRAIN_TICKS: u64 = 100;

const CC_SUCCESS: u8 = 1;
const CC_SHORT_PACKET: u8 = 13;

/// Human name for an xHCI completion code (spec Table 6-90), for traces.
fn cc_name(cc: u8) -> &'static str {
    match cc {
        1 => "success",
        2 => "data buffer error",
        3 => "babble",
        4 => "usb transaction error",
        5 => "trb error",
        6 => "stall",
        7 => "resource error",
        8 => "bandwidth error",
        9 => "no slots",
        11 => "slot not enabled",
        12 => "ep not enabled",
        13 => "short packet",
        14 => "ring underrun",
        15 => "ring overrun",
        17 => "parameter error",
        19 => "context state error",
        20 => "no ping response",
        21 => "event ring full",
        23 => "missed service",
        24 => "cmd ring stopped",
        25 => "cmd aborted",
        26 => "stopped",
        27 => "stopped length invalid",
        31 => "event lost",
        36 => "split transaction error",
        _ => "unknown cc",
    }
}

const TRBS_PER_RING: usize = 256;
const MAX_SLOTS: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum DevKind {
    Keyboard,
    Mouse,
    Tablet,
    MassStorage,
    Audio,
    Video,
    Unknown,
}

/// Parameters captured at enumeration for a mass-storage device, consumed
/// by `drivers::usb::msc` registration after the XHCI lock is dropped.
#[derive(Clone, Copy, Debug)]
pub struct MscParams {
    pub iface: u8,
    pub in_dci: u32,
    pub out_dci: u32,
    pub capacity: u64, // sectors
    pub sector_size: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct ReportField {
    pub usage_page: u16,
    pub usage: u16,
    pub bit_off: u16,
    pub bit_size: u8,
    pub logical_min: i32,
    pub logical_max: i32,
    pub is_variable: bool,
}

#[derive(Clone, Debug)]
pub struct ReportLayout {
    pub fields: alloc::vec::Vec<ReportField>,
    pub total_bits: u16,
    pub has_keyboard: bool,
    pub has_pointer: bool,
    pub is_absolute: bool,
}

/// Parse a HID report descriptor into a layout describing each input field.
/// Short items only: Usage Page (0x04), Usage (0x08), Usage Min/Max (0x18/0x28),
/// Logical Min/Max (0x14/0x24), Report Size (0x74), Report Count (0x94), Input (0x80),
/// Collection (0xA0), End Collection (0xC0).
pub fn parse_report_map(desc: &[u8]) -> Option<ReportLayout> {
    let mut fields = alloc::vec::Vec::new();
    let mut cur_bit_off: u16 = 0;

    let mut usage_page: u16 = 0;
    let mut logical_min: i32 = 0;
    let mut logical_max: i32 = 0;
    let mut report_size: u32 = 0;
    let mut report_count: u32 = 0;
    let mut usages: alloc::vec::Vec<u16> = alloc::vec::Vec::new();
    let mut usage_min: Option<u16> = None;
    let mut usage_max: Option<u16> = None;

    let mut has_keyboard = false;
    let mut has_pointer = false;
    let mut is_absolute = false;

    let mut i = 0;
    while i < desc.len() {
        let b = desc[i];
        if b == 0xFE {
            // Long item: 0xFE, size, tag, data...
            if i + 1 >= desc.len() {
                break;
            }
            let data_size = desc[i + 1] as usize;
            i += 3 + data_size;
            continue;
        }

        let b_size = (b & 0x03) as usize;
        let data_len = if b_size == 3 { 4 } else { b_size };
        let b_type = (b >> 2) & 0x03;
        let b_tag = (b >> 4) & 0x0F;

        if i + 1 + data_len > desc.len() {
            break;
        }

        let raw_data = &desc[i + 1..i + 1 + data_len];
        let unsigned_val: u32 = match data_len {
            0 => 0,
            1 => raw_data[0] as u32,
            2 => u16::from_le_bytes([raw_data[0], raw_data[1]]) as u32,
            4 => u32::from_le_bytes([raw_data[0], raw_data[1], raw_data[2], raw_data[3]]),
            _ => 0,
        };
        let signed_val: i32 = match data_len {
            0 => 0,
            1 => raw_data[0] as i8 as i32,
            2 => i16::from_le_bytes([raw_data[0], raw_data[1]]) as i32,
            4 => i32::from_le_bytes([raw_data[0], raw_data[1], raw_data[2], raw_data[3]]),
            _ => 0,
        };

        match (b_type, b_tag) {
            // Global items
            (1, 0x00) => {
                // Usage Page
                usage_page = unsigned_val as u16;
            }
            (1, 0x01) => {
                // Logical Minimum
                logical_min = signed_val;
            }
            (1, 0x02) => {
                // Logical Maximum
                logical_max = signed_val;
            }
            (1, 0x07) => {
                // Report Size (bits)
                report_size = unsigned_val;
            }
            (1, 0x09) => {
                // Report Count
                report_count = unsigned_val;
            }

            // Local items
            (2, 0x00) => {
                // Usage
                usages.push(unsigned_val as u16);
            }
            (2, 0x01) => {
                // Usage Minimum
                usage_min = Some(unsigned_val as u16);
            }
            (2, 0x02) => {
                // Usage Maximum
                usage_max = Some(unsigned_val as u16);
            }

            // Main items
            (0, 0x08) => {
                // Input (flags in unsigned_val)
                let is_constant = (unsigned_val & 0x01) != 0;
                let is_variable = (unsigned_val & 0x02) != 0;

                // Expand usages
                if let (Some(umin), Some(umax)) = (usage_min, usage_max) {
                    if umax >= umin {
                        for u in umin..=umax {
                            usages.push(u);
                        }
                    }
                }

                for field_idx in 0..report_count {
                    if fields.len() >= 64 {
                        break;
                    }
                    let usage = if !usages.is_empty() {
                        if (field_idx as usize) < usages.len() {
                            usages[field_idx as usize]
                        } else {
                            *usages.last().unwrap()
                        }
                    } else {
                        0
                    };

                    if !is_constant && report_size > 0 {
                        if usage_page == 0x07 {
                            has_keyboard = true;
                        } else if usage_page == 0x01 {
                            if usage == 0x30 || usage == 0x31 {
                                has_pointer = true;
                                if logical_max > 255 || logical_min < -128 {
                                    is_absolute = true;
                                }
                            }
                        } else if usage_page == 0x09 {
                            // Buttons
                            has_pointer = true;
                        }

                        fields.push(ReportField {
                            usage_page,
                            usage,
                            bit_off: cur_bit_off,
                            bit_size: report_size as u8,
                            logical_min,
                            logical_max,
                            is_variable,
                        });
                    }
                    cur_bit_off = cur_bit_off.saturating_add(report_size as u16);
                }

                usages.clear();
                usage_min = None;
                usage_max = None;
            }
            (0, 0x09) => {
                // Output report fields belong to host->device OUT reports (e.g. keyboard LEDs).
                // They do NOT occupy bits in the device->host INPUT report.
                usages.clear();
                usage_min = None;
                usage_max = None;
            }
            (0, 0x0B) => {
                // Feature - skip bits
                usages.clear();
                usage_min = None;
                usage_max = None;
            }
            (0, 0x0A) | (0, 0x0C) => {
                // Collection / End Collection
                usages.clear();
                usage_min = None;
                usage_max = None;
            }
            _ => {}
        }

        i += 1 + data_len;
    }

    if fields.is_empty() {
        return None;
    }

    Some(ReportLayout {
        fields,
        total_bits: cur_bit_off,
        has_keyboard,
        has_pointer,
        is_absolute,
    })
}


struct Ring {
    buf: DmaBuf,
    cycle: u8,
    enq: usize,
}

impl Ring {
    fn new() -> Option<Self> {
        // ponytail: 64K-align everything; real controllers may report a
        // PAGESIZE up to 64K and require ring/context alignment to match.
        Some(Self { buf: DmaBuf::new_aligned(TRBS_PER_RING * 16, 64 * 1024)?, cycle: 1, enq: 0 })
    }

    #[inline]
    fn trb_ptr(&self, i: usize) -> *mut u64 {
        unsafe { self.buf.as_mut_ptr().add(i * 16) as *mut u64 }
    }

    fn phys(&self) -> u64 {
        self.buf.phys().0
    }

    /// Enqueue one TRB, handling the ring wrap with a LINK TRB. Returns the
    /// physical address the TRB was written at (for completion matching).
    /// Layout: [0..8]=parameter, [8..12]=status, [12..16]=control; the
    /// ring's cycle bit goes into control bit 0.
    /// ponytail: 255 usable slots (0..254); slot 255 always holds the LINK
    /// with TC=1. The old write+advance wrote a live TRB at 255, clobbered
    /// it with a LINK whose TC bit was 0 (must be 1), so after the first
    /// wrap the controller ignored every TRB and the endpoint died silently
    /// (~235 tablet reports + boot traffic, no error, no log).
    pub fn push_trb(&mut self, param: u64, status: u32, mut control: u32) -> u64 {
        if self.enq == TRBS_PER_RING - 1 {
            // LINK TRB cycle bit MUST match controller's CURRENT CCS (old cycle).
            // Controller reads Link TRB with old CCS, sees TC=1, toggles CCS for next TRB.
            // Driver then toggles its cycle to match controller's new CCS.
            let link_control = (TRB_LINK << 10) | (1 << 1) | self.cycle as u32;
            unsafe {
                core::ptr::write_volatile(self.trb_ptr(self.enq), self.phys());
                // ponytail: control goes in the HIGH dword (like normal TRBs below);
                // writing it raw put Type/TC in the status dword, so the controller
                // never saw a Link and the endpoint died silently at first wrap (~255).
                core::ptr::write_volatile(
                    self.trb_ptr(self.enq).add(1),
                    (link_control as u64) << 32,
                );
            }
            self.enq = 0;
            self.cycle ^= 1;
        }
        control |= self.cycle as u32;
        let sc = (control as u64) << 32 | status as u64;
        let at = self.phys() + (self.enq * 16) as u64;
        unsafe {
            core::ptr::write_volatile(self.trb_ptr(self.enq), param);
            core::ptr::write_volatile(self.trb_ptr(self.enq).add(1), sc);
        }
        self.enq += 1;
        at
    }


    /// Dequeue pointer for a Set TR Dequeue Pointer command after a halt:
    /// the next TRB to execute (`enq`), not the ring base. Pointing at the
    /// base made the controller re-execute every stale TRB of the current
    /// cycle (re-sending old CBWs / control SETUPs) instead of skipping the
    /// failed TD. DCS must match the cycle bit at that slot: a slot not yet
    /// written this cycle still holds the previous cycle's bit, so a
    /// mismatch reads as an empty ring until the next push rewrites it.
    fn deq_with_cycle(&self) -> u64 {
        (self.phys() + (self.enq * 16) as u64) | self.cycle as u64
    }
}

/// Isochronous OUT (playback) engine state for one endpoint.
///
/// The PCM backend hands us the ALSA ring's physical span; NORMAL isoch
/// TRBs are submitted straight out of it (no bounce copy: the ring is
/// physically contiguous DMA memory owned by the sound core). Completion
/// events advance [`ISOC_OUT_CONSUMES`], which is the only thing the PCM
/// `pointer()` callback reads, so that callback never takes the XHCI lock.
struct IsocOutState {
    dci: u32,
    /// Transfer ring. Kept for the lifetime of the device: after a stop the
    /// controller's dequeue pointer may still name a slot in it, and there is
    /// no safe way to prove otherwise, so it is never freed (same trade-off
    /// as the MSC bulk rings on probe failure).
    ring: Ring,
    /// ALSA data ring physical base/size and frame size (0 until configured).
    data_pa: u64,
    data_bytes: usize,
    frame_bytes: usize,
    /// Bytes per isochronous packet (wMaxPacketSize * mult).
    packet_bytes: usize,
    started: bool,
    /// Ring byte offset of the next packet to submit.
    next_off: usize,
    /// Total bytes submitted since configure (monotonic).
    submitted: u64,
    /// (TRB address, transfer length) of packets the controller owns.
    inflight: VecDeque<(u64, u32)>,
}

/// Isochronous IN (capture) engine state for one endpoint.
struct IsocInState {
    dci: u32,
    ring: Ring,
    /// Staging buffer: `MAX_ISOC_IN_PACKETS` packets of `packet_bytes`.
    buf: DmaBuf,
    packet_bytes: usize,
    started: bool,
    /// (TRB address, buffer offset, transfer length) in flight.
    inflight: VecDeque<(u64, usize, u32)>,
    /// (buffer offset, received length) completed packets, oldest first.
    done: VecDeque<(usize, usize)>,
}

/// Bytes the isochronous OUT device has consumed, per slot. Written only by
/// the event drain (under the XHCI lock), read lock-free by the PCM pointer.
pub static ISOC_OUT_CONSUMES: [core::sync::atomic::AtomicU64; MAX_SLOTS] =
    [const { core::sync::atomic::AtomicU64::new(0) }; MAX_SLOTS];

/// Largest data length one NORMAL TRB can carry: the xHCI TRB length field is
/// 17 bits but bit 16 is reserved, so 64 KiB is the ceiling (Linux
/// `TRB_MAX_BUFF_SIZE`). Also the size of each persistent bulk staging buffer.
const BULK_MAX_TRB_BYTES: usize = 65_536;

/// Deadline for one synchronous bulk transfer, in milliseconds. `TICKS` is
/// 1000 Hz (`time.rs:7`), so this many TICKS == this many milliseconds. 5 s
/// matches Linux usb-storage's per-phase BOT timeout and is orders of
/// magnitude above a healthy 64 KiB bulk transfer.
const BULK_TIMEOUT_MS: usize = 5_000;

/// Bulk-path diag counters (MSC-PLAN G7). `BULK_XFERS`: transfers attempted;
/// `BULK_TIMEOUTS`: transfers that hit the deadline; `BULK_MAX_SPIN`: largest
/// event-poll iteration count seen at a transfer exit. Relaxed: statistics.
static BULK_XFERS: AtomicUsize = AtomicUsize::new(0);
static BULK_TIMEOUTS: AtomicUsize = AtomicUsize::new(0);
static BULK_MAX_SPIN: AtomicUsize = AtomicUsize::new(0);

/// Isochronous runtime-reconfigure diag counters (UVC alt switching):
/// `ISOC_RECONFIGURES` successful endpoint reprograms, `ISOC_RECONFIGURE_FAILS`
/// failed ones (any reason: drain timeout, allocation, Configure Endpoint).
/// Relaxed: statistics, printed by the `[XHCI]` diag line.
static ISOC_RECONFIGURES: AtomicUsize = AtomicUsize::new(0);
static ISOC_RECONFIGURE_FAILS: AtomicUsize = AtomicUsize::new(0);

/// Ring one endpoint doorbell without borrowing the controller.
#[inline]
fn ring_doorbell(db_base: usize, target: u32, task: u32) {
    // SAFETY: db_base is the controller's doorbell array (MMIO mapped in
    // init_controller); target is a slot index < MAX_SLOTS (or 0 for the
    // command ring) and every doorbell is one 32-bit register, so the write
    // stays inside the array.
    unsafe { core::ptr::write_volatile((db_base + 4 * target as usize) as *mut u32, task) };
}

/// Context sizes: 32 or 64 bytes depending on HCCPARAMS1.CSZ.
struct Ctx {
    buf: *mut u8,
    size: usize,
}

impl Ctx {
    /// Offset of context #n within a context block.
    #[inline]
    fn off(&self, n: usize) -> usize {
        n * self.size
    }

    unsafe fn wr32(&self, off: usize, val: u32) {
        unsafe { core::ptr::write_volatile(self.buf.add(off) as *mut u32, val) };
    }
}

struct UsbDevice {
    kind: DevKind,
    vid: u16,
    pid: u16,
    speed: u32,
    bulk_in_ring: Option<Ring>,
    bulk_out_ring: Option<Ring>,
    bulk_in_addr: u8,
    bulk_out_addr: u8,
    /// Persistent 64 KiB staging buffers for the two bulk pipes, installed by
    /// `attach_msc` and reused by every transfer on this device (the XHCI
    /// lock serializes them). `DmaBuf` has no free path
    /// (`drivers/virtio/mod.rs:83-85`), so allocating per transfer leaked a
    /// whole DMA block per transfer; these are freed explicitly on detach.
    bulk_in_buf: Option<DmaBuf>,
    bulk_out_buf: Option<DmaBuf>,
    /// Quarantine for the staging buffers, one flag per direction: set when a
    /// transfer ended in error and the RESET_EP/SET_DEQ recovery did not fully
    /// succeed, because the controller may still own the abandoned TD whose
    /// TRB points into that buffer. While set, `bulk_xfer` uses a fresh
    /// (leaked) buffer for that direction; a successful transfer on the same
    /// direction or a successful recovery clears it.
    bulk_in_torn: bool,
    bulk_out_torn: bool,
    msc: Option<MscParams>,
    /// Audio-class parameters captured during enumeration, registered with
    /// the sound core after the XHCI lock is dropped.
    uac: Option<super::uaudio::UacParams>,
    /// Video-class parameters captured during enumeration, registered with
    /// the media registry after the XHCI lock is dropped.
    uvc: Option<super::uvc::UvcParams>,
    /// Isochronous playback (OUT) and capture (IN) engines.
    isoc_out: Option<IsocOutState>,
    isoc_in: Option<IsocInState>,
    /// Root-hub port index (0-based) this device is attached to.
    port: usize,
    /// This device's own evdev minor (2+); decode_* push only here, never to
    /// an aggregate. usize::MAX until finish_attach runs (process context).
    evdev_minor: usize,
    ep0: Ring,
    int_ring: Option<Ring>,
    int_ep_addr: u8,
    iface_num: u8,
    report_buf: Option<DmaBuf>,
    report_len: usize,
    last_mods: u8,
    last_keys: [u8; 6],
    last_buttons: u8,
    last_x: u16,
    last_y: u16,
    last_pos_valid: bool,
    // ponytail: sub-pixel remainders for tablet HID-unit → screen-px scaling
    rem_x: i32,
    rem_y: i32,
    layout: Option<ReportLayout>,
}

pub struct Xhci {
    mmio: VirtAddr,
    op_base: usize,
    rt_base: usize,
    db_base: usize,
    max_ports: usize,
    ctx_size: usize,
    dcbaa: DmaBuf,
    input_ctx: DmaBuf,
    cmd_ring: Ring,
    event_ring: DmaBuf,
    event_cycle: u8,
    event_idx: usize,
    devices: [Option<UsbDevice>; MAX_SLOTS],
    pub msi_x: bool,
}

static XHCI: SpinLock<Option<Xhci>> = SpinLock::new(None);
static XHCI_PRESENT: AtomicBool = AtomicBool::new(false);

// ponytail: IRQ→process handoff for hotplug. scan_hotplug runs in the LAPIC
// timer-tick path (IF=0): it only acks the PORTSC change bits and sets this.
// The idle loop (cpu_idle_loop, no locks held) sees it and runs
// service_hotplug, which does the MMIO + input_alloc/free + broadcast +
// sysfs work. No heap, no SCHEDULER in IRQ context (AGENTS.md §1-2).
static HOTPLUG_DIRTY: AtomicBool = AtomicBool::new(false);

pub fn present() -> bool {
    XHCI_PRESENT.load(Ordering::Relaxed)
}

/// Forward LED state to all USB HID keyboard devices (P3 Task 3).
///
/// Sends a SET_REPORT control transfer (bmRequestType=0x21, bRequest=0x09,
/// wValue=0x0200, wIndex=interface number, data=[led_state]) to every
/// boot-protocol keyboard attached via XHCI.
pub fn set_keyboard_leds(led_state: u8) {
    let mut xhci = XHCI.lock();
    let Some(hc) = xhci.as_mut() else { return };
    // Collect keyboard targets first, then issue transfers (avoids double
    // mutable borrow of hc.devices and hc.ctrl_xfer).
    let targets: alloc::vec::Vec<(u8, u16)> = (0..MAX_SLOTS)
        .filter_map(|slot| {
            let dev = hc.devices.get(slot)?.as_ref()?;
            if dev.kind != DevKind::Keyboard {
                return None;
            }
            Some((slot as u8, dev.iface_num as u16))
        })
        .collect();
    for (slot, iface_num) in targets {
        let mut data = [led_state];
        let _ = hc.ctrl_xfer(slot, 0x21, 0x09, 0x0200, iface_num, 1, &mut data);
    }
}

impl Xhci {
    #[inline]
    fn rd(&self, off: usize) -> u32 {
        unsafe { core::ptr::read_volatile((self.mmio.0 + off as u64) as *const u32) }
    }
    #[inline]
    fn wr32(&self, off: usize, v: u32) {
        unsafe { core::ptr::write_volatile((self.mmio.0 + off as u64) as *mut u32, v) }
    }
    #[inline]
    fn op_rd(&self, off: usize) -> u32 {
        self.rd(self.op_base + off)
    }
    #[inline]
    fn op_wr(&self, off: usize, v: u32) {
        self.wr32(self.op_base + off, v);
    }
    #[inline]
    fn portsc(&self, port: usize) -> u32 {
        self.rd(self.op_base + OP_PORTS + port * 16)
    }
    #[inline]
    fn portsc_set(&self, port: usize, bits: u32, clear: u32) {
        let v = self.portsc(port);
        self.wr32(self.op_base + OP_PORTS + port * 16, (v | bits) & !clear);
    }
    #[inline]
    fn doorbell(&self, target: u32, task: u32) {
        // Doorbell 0 must be rung with value 0 (QEMU: val==0 → process cmds).
        // EP doorbells carry the endpoint ID (nonzero).
        ring_doorbell(self.db_base, target, task);
    }

    // ── Input-context helpers ────────────────────────────────────────────

    fn input_ctx(&self) -> Ctx {
        Ctx { buf: self.input_ctx.as_mut_ptr(), size: self.ctx_size }
    }

    /// Zero the whole input context block (control + 33 contexts).
    fn clear_input_ctx(&self) {
        unsafe { core::ptr::write_bytes(self.input_ctx.as_mut_ptr(), 0, self.input_ctx.len()) };
    }

    // ── Event ring ───────────────────────────────────────────────────────

    fn next_event(&mut self) -> Option<(u64, u32, u32)> {
        let trb_phys = self.event_ring.phys().0 + (self.event_idx * 16) as u64;
        let ptr = (HHDM_BASE.0 + trb_phys) as *const u64;
        let sc = unsafe { core::ptr::read_volatile(ptr.add(1)) };
        let control = (sc >> 32) as u32;
        if (control & 1) as u8 != self.event_cycle {
            return None;
        }
        let param = unsafe { core::ptr::read_volatile(ptr) };
        let status = sc as u32;

        self.event_idx += 1;
        if self.event_idx == TRBS_PER_RING {
            // ponytail: single ERST segment of TRBS_PER_RING TRBs with NO
            // link TRB — the controller uses all 256 slots (0..255). The old
            // `- 1` skipped slot 255 every cycle, orphaning one completion
            // per wrap; its endpoint was never refilled and went silent
            // forever (tablet death at ~235 reports + boot events).
            self.event_idx = 0;
            self.event_cycle ^= 1;
        }
        // Advance ERDP (64-bit split regs) so the host can reuse entries.
        // Bit 3 (EHB) must be written as 1 to clear Event Handler Busy:
        // the controller will not raise the next interrupt while EHB stays
        // set (QEMU's xhci_intr_raise refuses), which made MSI-X effectively
        // one-shot after the first event -- later draining then depended on
        // the idle-loop poll and a busy compositor could starve it,
        // mimicking a dead keyboard. ERDP is 64-byte aligned, so the address
        // bits below 4 are zero and OR-ing EHB in is exact.
        let erdp = self.event_ring.phys().0 + (self.event_idx * 16) as u64;
        self.wr32(self.rt_base + RT_IR0 + IR_ERDP, (erdp as u32) | 8);
        self.wr32(self.rt_base + RT_IR0 + IR_ERDP + 4, (erdp >> 32) as u32);
        Some((param, status, control))
    }

    fn drain_events(&mut self) {
        loop {
            let ev = match self.next_event() {
                Some(e) => e,
                None => break,
            };
            let (param, status, control) = ev;
            let ty = (control >> 10) & 0x3F;
            if ty != TRB_TRANSFER_EVENT {
                continue;
            }
            let cc = (status >> 24) as u8;
            let ep_id = ((control >> 16) & 0x1F) as usize;
            let slot = (control >> 24) as usize;
            if cc != CC_SUCCESS && cc != CC_SHORT_PACKET {
                // ponytail: never silently drop — one transient error here
                // (STALL / MISSED_SERVICE under load) permanently silenced
                // the endpoint: no re-arm, no log, tablet dead while kernel
                // queues stayed perfect. Recover like EP0, then re-arm so
                // traffic resumes; the dprintln names future offenders.
                crate::dprintln!("[XHCI] int_xfer cc={} ({}) slot={} ep={}", cc, cc_name(cc), slot, ep_id);
                // Endpoints owned by drain_events (interrupt IN, isoc IN/OUT)
                // are recovered here; bulk completions belong to synchronous
                // bulk_xfer callers and EP0 is polled synchronously.
                let isoc_deq = self.devices.get(slot).and_then(|d| d.as_ref()).and_then(|d| {
                    if d.isoc_out.as_ref().map(|s| s.dci == ep_id as u32).unwrap_or(false) {
                        d.isoc_out.as_ref().map(|s| s.ring.deq_with_cycle())
                    } else if d.isoc_in.as_ref().map(|s| s.dci == ep_id as u32).unwrap_or(false) {
                        d.isoc_in.as_ref().map(|s| s.ring.deq_with_cycle())
                    } else {
                        None
                    }
                });
                if let Some(deq) = isoc_deq {
                    self.recover_ep(slot as u8, ep_id as u32, deq);
                    self.isoc_recover(slot);
                    continue;
                }
                let int_deq = self.devices.get(slot).and_then(|d| d.as_ref())
                    .and_then(|d| d.int_ring.as_ref())
                    .map(|r| r.deq_with_cycle());
                if let Some(deq) = int_deq {
                    self.recover_ep(slot as u8, ep_id as u32, deq);
                    self.refill_int_ring(slot as u8);
                }
                continue;
            }
            if ep_id == 1 {
                continue; // ep0 (control) completions are polled synchronously
            }
            // Bulk completions are consumed synchronously by bulk_xfer;
            // never mistake them for HID reports.
            let is_bulk = self.devices.get(slot).and_then(|d| d.as_ref())
                .map(|d| Some(ep_id as u32) == d.bulk_in_dci() || Some(ep_id as u32) == d.bulk_out_dci())
                .unwrap_or(false);
            if is_bulk {
                continue;
            }
            // Isochronous completions belong to the isoc engines: OUT
            // advances the consumed counter, IN re-arms and queues the
            // packet. Never let them fall through to the HID delivery arm.
            let (is_isoc_out, is_isoc_in) = self.devices.get(slot)
                .and_then(|d| d.as_ref())
                .map(|d| (
                    d.isoc_out.as_ref().map(|s| s.dci == ep_id as u32).unwrap_or(false),
                    d.isoc_in.as_ref().map(|s| s.dci == ep_id as u32).unwrap_or(false),
                ))
                .unwrap_or((false, false));
            if is_isoc_out {
                self.isoc_out_complete(slot, param, status);
                continue;
            }
            if is_isoc_in {
                self.isoc_in_complete(slot, param, status);
                continue;
            }
            // Deliver report, then refill the ring. The refill stays OUTSIDE
            // the delivery guard: re-arming must never depend on the device
            // lookup or on the decode path succeeding.
            if let Some(Some(dev)) = self.devices.get_mut(slot) {
                dev.deliver_report();
            }
            self.refill_int_ring(slot as u8);
        }
    }

    /// Route a transfer event that a synchronous waiter did not claim to the
    /// asynchronous engine that owns it (isoc IN/OUT, HID interrupt IN).
    /// Errors are only traced: recovery calls `submit_cmd`, and doing that
    /// from inside another waiter's event loop could recurse; the next
    /// `drain_events` pass owns recovery.
    fn route_async_event(&mut self, param: u64, status: u32, control: u32) {
        let cc = (status >> 24) as u8;
        let ep_id = ((control >> 16) & 0x1F) as usize;
        let slot = ((control >> 24) & 0xFF) as usize;
        if slot >= MAX_SLOTS || ep_id == 1 {
            return;
        }
        let (is_bulk, is_isoc_out, is_isoc_in, has_int) = self
            .devices
            .get(slot)
            .and_then(|d| d.as_ref())
            .map(|d| {
                (
                    Some(ep_id as u32) == d.bulk_in_dci() || Some(ep_id as u32) == d.bulk_out_dci(),
                    d.isoc_out.as_ref().map(|s| s.dci == ep_id as u32).unwrap_or(false),
                    d.isoc_in.as_ref().map(|s| s.dci == ep_id as u32).unwrap_or(false),
                    d.int_ring.is_some(),
                )
            })
            .unwrap_or((false, false, false, false));
        if is_bulk {
            return;
        }
        if cc != CC_SUCCESS && cc != CC_SHORT_PACKET {
            crate::dprintln!("[XHCI] async cc={} ({}) slot={} ep={}", cc, cc_name(cc), slot, ep_id);
            // This event is consumed here; drain_events will never see it
            // again. Recover and re-arm the interrupt endpoint now (gated on
            // its DCI, so an isoc error never SET_DEQs the int ring), or a
            // halted HID endpoint stays silent with an empty ring forever.
            // RESET_EP nukes the pending transfer, so this cannot recurse
            // without bound.
            let int = self.devices.get(slot).and_then(|d| d.as_ref())
                .and_then(|d| d.int_ring.as_ref().map(|r| (d.int_ep_addr, r.deq_with_cycle())));
            if let Some((addr, deq)) = int {
                if ep_id as u32 == 2 * (addr & 0x0F) as u32 + 1 {
                    self.recover_ep(slot as u8, ep_id as u32, deq);
                    self.refill_int_ring(slot as u8);
                }
            }
            return;
        }
        if is_isoc_out {
            self.isoc_out_complete(slot, param, status);
        } else if is_isoc_in {
            self.isoc_in_complete(slot, param, status);
        } else if has_int {
            if let Some(Some(dev)) = self.devices.get_mut(slot) {
                dev.deliver_report();
            }
            self.refill_int_ring(slot as u8);
        }
    }

    fn refill_int_ring(&mut self, slot: u8) {
        let (ep_addr,) = match self.devices.get(slot as usize).and_then(|d| d.as_ref()) {
            Some(d) => match d.int_ring.is_some() {
                true => (d.int_ep_addr,),
                false => return,
            },
            None => return,
        };
        let dev = self.devices.get_mut(slot as usize).and_then(|d| d.as_mut()).unwrap();
        let ring = dev.int_ring.as_mut().unwrap();
        let buf_phys = dev.report_buf.as_ref().map(|b| b.phys().0).unwrap_or(0);
        ring.push_trb(buf_phys, dev.report_len as u32, (TRB_NORMAL << 10) | F_IOC);
        let db = ((ep_addr & 0x0F) as u32) * 2 + 1;
        self.doorbell(slot as u32, db);
    }

    /// Clear a HALT on an endpoint: RESET_ENDPOINT, then SET_DEQUEUE_POINTER
    /// past the dead transfer (the controller rewinds dequeue to the failed
    /// TD on stall — without this, every retry re-executes the stale SETUP).
    /// Returns true only if both commands completed with CC_SUCCESS: until
    /// then the controller may still own the abandoned TD (and the staging
    /// buffer its TRB points into).
    fn recover_ep(&mut self, slot: u8, ep_id: u32, deq: u64) -> bool {
        let ctl = (TRB_RESET_EP << 10) | ((slot as u32) << 24) | (ep_id << 16);
        let r1 = self.submit_cmd(0, 0, ctl);
        crate::dprintln!("[XHCI] reset_ep slot={} ep={} -> {:?}", slot, ep_id, r1.map(|(_, c)| c));
        let ctl = (TRB_SET_DEQ << 10) | ((slot as u32) << 24) | (ep_id << 16);
        let r2 = self.submit_cmd(deq & !0xF | (deq & 1), 0, ctl);
        crate::dprintln!("[XHCI] set_deq -> {:?}", r2.map(|(_, c)| c));
        matches!(r1, Some((_, CC_SUCCESS))) && matches!(r2, Some((_, CC_SUCCESS)))
    }

    // ── Isochronous engines ─────────────────────────────────────────────

    /// Completion for an isoc OUT packet: account the bytes the device
    /// consumed. The TRB address identifies the packet; a completion whose
    /// address is not in flight is logged and dropped (never credited).
    fn isoc_out_complete(&mut self, slot: usize, trb: u64, status: u32) {
        let Some(dev) = self.devices[slot].as_mut() else { return };
        let Some(st) = dev.isoc_out.as_mut() else { return };
        let Some(pos) = st.inflight.iter().position(|(a, _)| *a == trb) else {
            crate::dprintln!("[XHCI] isoc OUT completion for unknown TRB {:#x}", trb);
            return;
        };
        let Some((_, len)) = st.inflight.remove(pos) else { return };
        let residual = status & 0x00FF_FFFF;
        let done = len.saturating_sub(residual.min(len));
        ISOC_OUT_CONSUMES[slot].fetch_add(done as u64, Ordering::AcqRel);
    }

    /// Completion for an isoc IN packet: queue the received bytes and
    /// immediately re-arm the same staging slot, so capture never gaps while
    /// user space is slow (the bounded queue drops the oldest packet instead).
    ///
    /// Runs in event-drain context (possibly the MSI-X IRQ): every container
    /// was pre-sized at open, so nothing here allocates.
    fn isoc_in_complete(&mut self, slot: usize, trb: u64, status: u32) {
        let db_base = self.db_base;
        let Some(dev) = self.devices[slot].as_mut() else { return };
        let Some(st) = dev.isoc_in.as_mut() else { return };
        let Some(pos) = st.inflight.iter().position(|(a, _, _)| *a == trb) else {
            crate::dprintln!("[XHCI] isoc IN completion for unknown TRB {:#x}", trb);
            return;
        };
        let Some((_, off, len)) = st.inflight.remove(pos) else { return };
        let residual = status & 0x00FF_FFFF;
        let got = len.saturating_sub(residual.min(len)) as usize;
        if got > 0 {
            if st.done.len() >= MAX_ISOC_DONE {
                st.done.pop_front();
            }
            st.done.push_back((off, got));
        }
        if st.started {
            let pa = st.buf.phys().0 + off as u64;
            let new_trb = st.ring.push_trb(pa, len, (TRB_NORMAL << 10) | F_IOC | F_SIA);
            st.inflight.push_back((new_trb, off, len));
            ring_doorbell(db_base, slot as u32, st.dci);
        }
    }

    /// Re-arm the isoc engines after a halt: the controller discarded their
    /// queued TRBs, so the bookkeeping must be rebuilt from scratch.
    fn isoc_recover(&mut self, slot: usize) {
        let db_base = self.db_base;
        let Some(dev) = self.devices[slot].as_mut() else { return };
        let mut in_db: Option<u32> = None;
        if let Some(st) = dev.isoc_in.as_mut() {
            st.inflight.clear();
            st.done.clear();
            if st.started {
                for i in 0..MAX_ISOC_IN_PACKETS {
                    let off = i * st.packet_bytes;
                    let pa = st.buf.phys().0 + off as u64;
                    let trb = st.ring.push_trb(pa, st.packet_bytes as u32, (TRB_NORMAL << 10) | F_IOC | F_SIA);
                    st.inflight.push_back((trb, off, st.packet_bytes as u32));
                }
                in_db = Some(st.dci);
            }
        }
        if let Some(st) = dev.isoc_out.as_mut() {
            st.inflight.clear();
            let consumed = ISOC_OUT_CONSUMES[slot].load(Ordering::Acquire);
            st.submitted = consumed;
            st.next_off = if st.data_bytes > 0 { (consumed as usize) % st.data_bytes } else { 0 };
        }
        if let Some(dci) = in_db {
            ring_doorbell(db_base, slot as u32, dci);
        }
    }

    /// Refill isoc OUT packets from the ALSA ring. Runs from `poll()` in the
    /// idle loop (XHCI held): it only touches DMA memory and atomics.
    fn service_isoc_out(&mut self) {
        let db_base = self.db_base;
        for slot in 0..MAX_SLOTS {
            let Some(dev) = self.devices[slot].as_mut() else { continue };
            let Some(st) = dev.isoc_out.as_mut() else { continue };
            if !st.started || st.data_bytes == 0 || st.frame_bytes == 0 || st.packet_bytes == 0 {
                continue;
            }
            let consumed = ISOC_OUT_CONSUMES[slot].load(Ordering::Acquire);
            let mut rang = false;
            while st.inflight.len() < MAX_ISOC_INFLIGHT {
                // Keep at most MAX_ISOC_INFLIGHT packets ahead of the device.
                if st.submitted.saturating_sub(consumed) as usize >= MAX_ISOC_INFLIGHT * st.packet_bytes {
                    break;
                }
                if st.next_off >= st.data_bytes {
                    st.next_off = 0;
                }
                let len = st.packet_bytes.min(st.data_bytes - st.next_off);
                if len == 0 {
                    break;
                }
                let pa = st.data_pa + st.next_off as u64;
                let trb = st.ring.push_trb(pa, len as u32, (TRB_NORMAL << 10) | F_IOC | F_SIA);
                st.inflight.push_back((trb, len as u32));
                st.submitted += len as u64;
                st.next_off += len;
                rang = true;
            }
            if rang {
                ring_doorbell(db_base, slot as u32, st.dci);
            }
        }
    }

    /// Program one isochronous endpoint context and commit it. `ring` must
    /// outlive the endpoint (the controller keeps its dequeue pointer).
    fn config_isoc_ep(
        &mut self,
        slot: u8,
        speed: u32,
        ep_addr: u8,
        mps: u16,
        interval: u8,
        mult: u8,
        dir_in: bool,
        ring: &Ring,
    ) -> bool {
        let ep_index = 2 * (ep_addr & 0x0F) as usize + if dir_in { 1 } else { 0 };
        let deq = ring.deq_with_cycle();
        self.clear_input_ctx();
        {
            let ctx = self.input_ctx();
            // Same interval encoding as the interrupt path: HS descriptors
            // already encode 2^(bInterval-1) microframes, so the context
            // exponent is bInterval-1; FS/LS are plain 1 ms frames.
            let ivf = match speed {
                3 => interval.saturating_sub(1) as u32,
                _ => interval.max(1) as u32,
            };
            let etype = if dir_in { EP_TYPE_ISOC_IN } else { EP_TYPE_ISOC_OUT };
            let mps = mps as u32 & 0x7FF;
            let mult = (mult as u32) & 3;
            // High-speed isoc may carry several transactions per microframe
            // (wMaxPacketSize bits 12:11); DW4 Max ESIT Payload is the total.
            let esit = if speed == 3 { mps * (mult + 1) } else { mps };
            // SAFETY: `input_ctx` is a 4096-byte DMA block (allocated in
            // init_controller); ep_index is 2*ep_number+direction <= 31, so
            // the highest context index written (ep_index + 1 = 32) starts at
            // 32*ctx_size <= 2048 and every wr32 stays inside 4096 bytes,
            // 4-byte aligned as the volatile u32 writes require.
            unsafe {
                ctx.wr32(ctx.off(0) + 4, (1 << ep_index) | 1);
                ctx.wr32(ctx.off(1) + 8, (speed << 20) | (((ep_index + 1) as u32) << 27));
                let o = ctx.off(ep_index + 1);
                ctx.wr32(o + 0, (ivf << 16) | (mult << 8));
                ctx.wr32(o + 4, (etype << 3) | (mps << 16));
                ctx.wr32(o + 8, ((deq & !0xF) as u32) | (deq & 1) as u32);
                ctx.wr32(o + 12, (deq >> 32) as u32);
                ctx.wr32(o + 16, (esit << 16) | 8);
            }
        }
        let ip = self.input_ctx.phys().0;
        match self.submit_cmd(ip, 0, (TRB_CONFIG_EP << 10) | (slot as u32) << 24) {
            Some((_, CC_SUCCESS)) => true,
            Some((_, cc)) => {
                crate::dprintln!("[XHCI] isoc config_ep cc={} ({})", cc, cc_name(cc));
                false
            }
            None => false,
        }
    }

    /// Configure an isochronous OUT endpoint and create its transfer ring.
    /// Called from the class attach paths during enumeration (`&mut Xhci`).
    pub(crate) fn open_isoc_out(
        &mut self,
        slot: u8,
        speed: u32,
        ep_addr: u8,
        mps: u16,
        interval: u8,
        mult: u8,
    ) -> bool {
        let ring = match Ring::new() {
            Some(r) => r,
            None => return false,
        };
        if !self.config_isoc_ep(slot, speed, ep_addr, mps, interval, mult, false, &ring) {
            return false;
        }
        let dci = 2 * (ep_addr & 0x0F) as u32;
        let packet_bytes = (mps as usize & 0x7FF) * ((mult as usize & 3) + 1);
        let Some(dev) = self.devices[slot as usize].as_mut() else { return false };
        dev.isoc_out = Some(IsocOutState {
            dci,
            ring,
            data_pa: 0,
            data_bytes: 0,
            frame_bytes: 0,
            packet_bytes,
            started: false,
            next_off: 0,
            submitted: 0,
            inflight: VecDeque::with_capacity(MAX_ISOC_INFLIGHT),
        });
        ISOC_OUT_CONSUMES[slot as usize].store(0, Ordering::Release);
        true
    }

    /// Configure an isochronous IN endpoint, its transfer ring and staging
    /// buffer. Packets are captured continuously once started.
    pub(crate) fn open_isoc_in(
        &mut self,
        slot: u8,
        speed: u32,
        ep_addr: u8,
        mps: u16,
        interval: u8,
        mult: u8,
    ) -> bool {
        let ring = match Ring::new() {
            Some(r) => r,
            None => return false,
        };
        let packet_bytes = (mps as usize & 0x7FF) * ((mult as usize & 3) + 1);
        if packet_bytes == 0 {
            return false;
        }
        let buf = match DmaBuf::new(MAX_ISOC_IN_PACKETS * packet_bytes) {
            Some(b) => b,
            None => return false,
        };
        if !self.config_isoc_ep(slot, speed, ep_addr, mps, interval, mult, true, &ring) {
            return false;
        }
        let dci = 2 * (ep_addr & 0x0F) as u32 + 1;
        let Some(dev) = self.devices[slot as usize].as_mut() else { return false };
        dev.isoc_in = Some(IsocInState {
            dci,
            ring,
            buf,
            packet_bytes,
            started: false,
            inflight: VecDeque::with_capacity(MAX_ISOC_IN_PACKETS),
            done: VecDeque::with_capacity(MAX_ISOC_DONE),
        });
        true
    }

    // ── Commands ─────────────────────────────────────────────────────────

    fn submit_cmd(&mut self, param: u64, status: u32, control: u32) -> Option<(u8, u8)> {
        let trb_addr = self.cmd_ring.push_trb(param, status, control);
        self.doorbell(0, 0);

        let deadline = 50_000_000usize;
        for _ in 0..deadline {
            if let Some((p, s, c)) = self.next_event() {
                let ty = (c >> 10) & 0x3F;
                if ty == TRB_CMD_COMPLETION && p == trb_addr {
                    return Some(((c >> 24) as u8, (s >> 24) as u8));
                }
                if ty == TRB_TRANSFER_EVENT {
                    // Not ours: hand it to the async engine owner instead of
                    // dropping a completion (isoc bookkeeping would leak an
                    // in-flight slot forever; HID would lose a report).
                    self.route_async_event(p, s, c);
                }
            }
        }
        let sts = self.op_rd(OP_USBSTS);
        let crcr_lo = self.op_rd(OP_CRCR);
        let ir = self.rt_base + RT_IR0;
        let ev0 = unsafe {
            let p = (HHDM_BASE.0 + self.event_ring.phys().0) as *const u64;
            (core::ptr::read_volatile(p), core::ptr::read_volatile(p.add(1)))
        };
        crate::dprintln!(
            "[XHCI] cmd timeout: hch={} cnr={} crcr={:#x} iman={:#x} erdp={:#x} ev0={:#x}/{:#x}",
            sts & 1, (sts >> 10) & 1,
            ((self.op_rd(OP_CRCR + 4) as u64) << 32) | crcr_lo as u64,
            self.rd(ir),
            ((self.rd(ir + IR_ERDP + 4) as u64) << 32) | self.rd(ir + IR_ERDP) as u64,
            ev0.0, ev0.1
        );
        None
    }

    /// Synchronous control transfer on EP0 of `slot`. `data` is in/out.
    pub(crate) fn ctrl_xfer(
        &mut self,
        slot: u8,
        bm_request_type: u8,
        b_request: u8,
        w_value: u16,
        w_index: u16,
        w_length: u16,
        data: &mut [u8],
    ) -> bool {
        let dir_in = bm_request_type & 0x80 != 0;
        let len = w_length as usize;
        let dev = match self.devices.get_mut(slot as usize).and_then(|d| d.as_mut()) {
            Some(d) => d,
            None => return false,
        };

        let stage_buf = if len > 0 {
            match DmaBuf::new(len.max(64)) {
                Some(b) => Some(b),
                None => return false,
            }
        } else {
            None
        };
        if let (Some(buf), false) = (&stage_buf, dir_in) {
            unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), buf.as_mut_ptr(), len) };
        }

        // SETUP (immediate data).
        let setup_param = bm_request_type as u64
            | (b_request as u64) << 8
            | (w_value as u64) << 16
            | (w_index as u64) << 32
            | (len as u64) << 48;
        let c = (TRB_SETUP_STAGE << 10) | F_IDT | if len > 0 { F_CH } else { 0 };
        dev.ep0.push_trb(setup_param, 8, c);

        // DATA stage (only when there is a payload).
        if len > 0 {
            let buf = stage_buf.as_ref().unwrap();
            let c = (TRB_DATA_STAGE << 10) | F_CH | if dir_in { F_DIR_IN } else { 0 };
            dev.ep0.push_trb(buf.phys().0, len as u32, c);
        }

        // STATUS stage, opposite direction, IOC.
        let sc = (TRB_STATUS_STAGE << 10)
            | if dir_in { 0 } else { F_DIR_IN }
            | F_IOC;
        dev.ep0.push_trb(0, 0, sc);
        self.doorbell(slot as u32, 1); // control EP doorbell target = 1

        let deadline = 50_000_000usize;
        for _ in 0..deadline {
            if let Some((p, s, c)) = self.next_event() {
                if (c >> 10) & 0x3F != TRB_TRANSFER_EVENT {
                    continue;
                }
                let ev_slot = ((c >> 24) & 0xFF) as usize;
                let ev_ep = ((c >> 16) & 0x1F) as usize;
                if ev_slot != slot as usize || ev_ep != 1 {
                    // A completion for another endpoint (isoc/HID/bulk):
                    // route it instead of stealing it. Losing an isoc event
                    // strands an in-flight slot forever.
                    self.route_async_event(p, s, c);
                    continue;
                }
                let cc = (s >> 24) as u8;
                if cc != CC_SUCCESS && cc != CC_SHORT_PACKET {
                    crate::dprintln!("[XHCI] ctrl_xfer cc={} ({}) req={:#x}", cc, cc_name(cc), b_request);
                    // A STALL halts EP0 and rewinds its ring; point it past
                    // the dead transfer so later transfers work.
                    let deq = self
                        .devices
                        .get_mut(slot as usize)
                        .and_then(|d| d.as_ref())
                        .map(|d| d.ep0.deq_with_cycle())
                        .unwrap_or(0);
                    self.recover_ep(slot, 1, deq);
                    return false;
                }
                if let Some(buf) = stage_buf.as_ref() {
                    if dir_in && len > 0 {
                        unsafe {
                            core::ptr::copy_nonoverlapping(
                                buf.as_mut_ptr(),
                                data.as_mut_ptr(),
                                len,
                            );
                        }
                    }
                }
                return true;
            }
        }
        crate::dprintln!("[XHCI] ctrl_xfer timeout req={:#x}", b_request);
        false
    }

    /// Synchronous bulk transfer on endpoint `dci` of `slot`, `ctrl_xfer`-style:
    /// one NORMAL TRB with IOC into the endpoint's persistent staging buffer,
    /// then poll the event ring until completion or a wall-clock deadline.
    /// Caller must hold the XHCI lock (method receiver) — never call from
    /// IRQ context. Returns bytes actually transferred.
    ///
    /// Lock discipline (AGENTS.md §1; MSC-PLAN G7): the XHCI lock is held
    /// across the wait, and it has to be. The event ring is the single
    /// completion mailbox, and every other consumer *discards* bulk transfer
    /// events it did not submit itself (`drain_events`; `route_async_event`
    /// returns for bulk endpoints). A concurrent consumer (idle-loop `poll`,
    /// MSI-X `handle_interrupt`) that reaped our event while the lock was
    /// dropped would destroy the completion we are waiting for. Releasing the
    /// lock around the wait is only safe after every event consumer deposits
    /// unclaimed completions into a per-endpoint slot -- a redesign, not a
    /// local change.
    pub(crate) fn bulk_xfer(
        &mut self,
        slot: u8,
        dci: u32,
        dir_in: bool,
        buf: &mut [u8],
    ) -> Result<usize, &'static str> {
        if buf.is_empty() {
            return Ok(0);
        }
        // One NORMAL TRB carries one TD: cap at 64 KiB (Linux
        // TRB_MAX_BUFF_SIZE). MSC chunks its transfers to this bound.
        if buf.len() > BULK_MAX_TRB_BYTES {
            return Err("bulk buffer exceeds one TRB");
        }
        BULK_XFERS.fetch_add(1, Ordering::Relaxed);
        // Staging: the persistent per-direction buffer installed by
        // attach_msc. A bulk user without one gets a one-shot allocation
        // (leaked -- DmaBuf has no free path) rather than a new failure mode.
        let mut fallback: Option<DmaBuf> = None;
        let (stage_ptr, stage_phys) = {
            let dev = self
                .devices
                .get_mut(slot as usize)
                .and_then(|d| d.as_mut())
                .ok_or("bulk no slot")?;
            let torn = if dir_in { dev.bulk_in_torn } else { dev.bulk_out_torn };
            let persistent = if torn {
                // A previous transfer may still have a TD owned by the
                // controller pointing into this direction's buffer: do not
                // reuse it until recovery is proven (see the quarantine
                // fields).
                None
            } else if dir_in {
                dev.bulk_in_buf.as_ref()
            } else {
                dev.bulk_out_buf.as_ref()
            };
            match persistent {
                Some(b) if b.len() >= buf.len() => (b.as_mut_ptr(), b.phys().0),
                _ => {
                    let b = DmaBuf::new(buf.len().max(64)).ok_or("bulk dma alloc")?;
                    let r = (b.as_mut_ptr(), b.phys().0);
                    fallback = Some(b);
                    r
                }
            }
        };
        if !dir_in {
            // SAFETY: `stage_ptr` is the base of a DMA allocation of at
            // least `buf.len()` bytes (the persistent buffer is checked
            // above; the fallback is sized from it), and `buf` is a distinct
            // caller allocation, so the copy is in bounds and
            // non-overlapping.
            unsafe {
                core::ptr::copy_nonoverlapping(buf.as_ptr(), stage_ptr, buf.len())
            };
        }
        let trb = {
            let dev = self
                .devices
                .get_mut(slot as usize)
                .and_then(|d| d.as_mut())
                .ok_or("bulk no slot")?;
            let ring = if dir_in {
                dev.bulk_in_ring.as_mut()
            } else {
                dev.bulk_out_ring.as_mut()
            }
            .ok_or("bulk no ep")?;
            ring.push_trb(stage_phys, buf.len() as u32, (TRB_NORMAL << 10) | F_IOC)
        };
        self.doorbell(slot as u32, dci);

        // Deadline: TICKS is the clock of record (1000 Hz, time.rs:7), but
        // this loop runs with IF=0 under the XHCI spinlock, so on CPU0 the
        // timer tick that advances TICKS cannot run. The invariant TSC --
        // the same clock the tick accounts milliseconds with (time.rs:696)
        // -- closes that hole: elapsed is the larger of the two clocks, both
        // converted to milliseconds.
        let start_ticks = crate::time::TICKS.load(Ordering::Relaxed);
        let start_tsc = <crate::arch::Current as crate::arch::Arch>::cycles();
        let tsc_khz = crate::prof::tsc_khz().max(1);
        let mut spins = 0usize;
        let mut timed_out = false;
        // Whether the endpoint is proven clean of the abandoned TD; see the
        // quarantine update after the loop.
        let mut recovered = true;
        let result = loop {
            spins += 1;
            // Periodic: rdtsc is not free and both clocks have millisecond
            // resolution.
            if (spins & 0xFF) == 0 {
                let ticks_ms = crate::time::TICKS
                    .load(Ordering::Relaxed)
                    .wrapping_sub(start_ticks);
                let tsc_ms = (<crate::arch::Current as crate::arch::Arch>::cycles()
                    .wrapping_sub(start_tsc)
                    / tsc_khz) as usize;
                if ticks_ms.max(tsc_ms) >= BULK_TIMEOUT_MS {
                    timed_out = true;
                    break Err("bulk timeout");
                }
            }
            if let Some((p, s, c)) = self.next_event() {
                if (c >> 10) & 0x3F != TRB_TRANSFER_EVENT {
                    continue;
                }
                if p != trb {
                    // Not ours: route it to the async engine owner (isoc
                    // bookkeeping / HID delivery) instead of losing it.
                    self.route_async_event(p, s, c);
                    continue;
                }
                let cc = (s >> 24) as u8;
                if cc != CC_SUCCESS && cc != CC_SHORT_PACKET {
                    crate::dprintln!(
                        "[XHCI] bulk_xfer cc={} ({}) slot={} ep={}",
                        cc,
                        cc_name(cc),
                        slot,
                        dci
                    );
                    let deq = self
                        .devices
                        .get(slot as usize)
                        .and_then(|d| d.as_ref())
                        .and_then(|d| {
                            if dir_in {
                                d.bulk_in_ring.as_ref()
                            } else {
                                d.bulk_out_ring.as_ref()
                            }
                        })
                        .map(|r| r.deq_with_cycle())
                        .unwrap_or(0);
                    recovered = self.recover_ep(slot, dci, deq);
                    break Err("bulk cc");
                }
                let residual = (s & 0x00FF_FFFF) as usize;
                let done = buf.len().saturating_sub(residual.min(buf.len()));
                if dir_in {
                    // Copy only what arrived; the tail is stale DMA.
                    // SAFETY: `done <= buf.len()` and the staging
                    // allocation is at least `buf.len()` bytes (see above),
                    // so a `done`-byte non-overlapping copy is in bounds for
                    // both distinct allocations.
                    unsafe {
                        core::ptr::copy_nonoverlapping(stage_ptr, buf.as_mut_ptr(), done)
                    };
                }
                break Ok(done);
            }
        };
        BULK_MAX_SPIN.fetch_max(spins, Ordering::Relaxed);
        // The staging fallback (if any) is done being read: release it here.
        // The persistent buffer stays owned by the device.
        drop(fallback);
        if timed_out {
            BULK_TIMEOUTS.fetch_add(1, Ordering::Relaxed);
            crate::dprintln!(
                "[XHCI] bulk_xfer timeout slot={} ep={} spins={} xfers={} timeouts={} max_spin={}",
                slot,
                dci,
                spins,
                BULK_XFERS.load(Ordering::Relaxed),
                BULK_TIMEOUTS.load(Ordering::Relaxed),
                BULK_MAX_SPIN.load(Ordering::Relaxed)
            );
            // Same recovery as a completion error: RESET_EP + SET_DEQ past
            // the abandoned TRB so the endpoint can be used again.
            let deq = self
                .devices
                .get(slot as usize)
                .and_then(|d| d.as_ref())
                .and_then(|d| {
                    if dir_in {
                        d.bulk_in_ring.as_ref()
                    } else {
                        d.bulk_out_ring.as_ref()
                    }
                })
                .map(|r| r.deq_with_cycle())
                .unwrap_or(0);
            recovered = self.recover_ep(slot, dci, deq);
        }
        // Buffer quarantine (per direction): reuse is only safe while the
        // endpoint is known to have dropped every abandoned TD. A successful
        // completion or a fully successful RESET_EP + SET_DEQ proves that;
        // otherwise the next transfer on this direction falls back to a fresh
        // (leaked) buffer so a stale TD can never read or write the live
        // staging area.
        if let Some(dev) = self.devices.get_mut(slot as usize).and_then(|d| d.as_mut()) {
            if dir_in {
                dev.bulk_in_torn = !recovered;
            } else {
                dev.bulk_out_torn = !recovered;
            }
        }
        result
    }
}

/// Lock-taking bulk transfer for `drivers::usb::msc` (runtime path; the
/// enumeration probe uses `&mut Xhci` directly). Caller must not hold XHCI.
pub fn bulk_xfer_sync(slot: u8, dci: u32, dir_in: bool, buf: &mut [u8]) -> Result<usize, &'static str> {
    let mut g = XHCI.lock();
    g.as_mut().ok_or("no xhci")?.bulk_xfer(slot, dci, dir_in, buf)
}

/// Bulk-path diagnostics snapshot: (transfers attempted, timeouts, max
/// event-poll iterations observed). Lock-free; for traces and probes.
pub fn bulk_stats() -> (usize, usize, usize) {
    (
        BULK_XFERS.load(Ordering::Relaxed),
        BULK_TIMEOUTS.load(Ordering::Relaxed),
        BULK_MAX_SPIN.load(Ordering::Relaxed),
    )
}

/// Reset (STOP + SET_DEQ) an endpoint: used by MSC CSW-error recovery.
pub fn reset_ep_sync(slot: u8, dci: u32) {
    let mut g = XHCI.lock();
    let Some(hc) = g.as_mut() else { return };
    let deq = hc
        .devices
        .get(slot as usize)
        .and_then(|d| d.as_ref())
        .and_then(|d| {
            if dci == 1 {
                Some(d.ep0.deq_with_cycle())
            } else if Some(dci) == d.bulk_in_dci() {
                d.bulk_in_ring.as_ref().map(|r| r.deq_with_cycle())
            } else if Some(dci) == d.bulk_out_dci() {
                d.bulk_out_ring.as_ref().map(|r| r.deq_with_cycle())
            } else if d.isoc_out.as_ref().map(|s| s.dci == dci).unwrap_or(false) {
                d.isoc_out.as_ref().map(|s| s.ring.deq_with_cycle())
            } else {
                d.isoc_in.as_ref().filter(|s| s.dci == dci).map(|s| s.ring.deq_with_cycle())
            }
        })
        .unwrap_or(0);
    if deq != 0 {
        hc.recover_ep(slot, dci, deq);
    }
}

/// Copy out (slot, params) for every enumerated mass-storage device and
/// clear their pending slots. Called with no locks held by
/// `msc::register_pending_from_xhci`; the XHCI lock is taken internally
/// and dropped before returning, so the MSC registry lock is never taken
/// under XHCI (lock order MSC_BLOCKS -> XHCI at runtime).
pub fn take_msc_params() -> alloc::vec::Vec<(u8, MscParams)> {
    let mut g = XHCI.lock();
    let mut out = alloc::vec::Vec::new();
    if let Some(hc) = g.as_mut() {
        for (i, d) in hc.devices.iter_mut().enumerate() {
            if let Some(dev) = d.as_mut() {
                if let Some(p) = dev.msc.take() {
                    out.push((i as u8, p));
                }
            }
        }
    }
    out
}

/// Control transfer from a runtime class driver (audio volume/mute, UVC
/// probe/commit/SET_INTERFACE). Caller must not hold XHCI.
pub fn ctrl_xfer_sync(
    slot: u8,
    bm_request_type: u8,
    b_request: u8,
    w_value: u16,
    w_index: u16,
    w_length: u16,
    data: &mut [u8],
) -> bool {
    let mut g = XHCI.lock();
    match g.as_mut() {
        Some(hc) => hc.ctrl_xfer(slot, bm_request_type, b_request, w_value, w_index, w_length, data),
        None => false,
    }
}

/// Copy out the audio-class parameters captured during enumeration and clear
/// their pending slots. Called with no locks held by
/// `uaudio::register_pending_from_xhci`, so the sound-core registry lock is
/// never taken under XHCI (lock order SND_CARDS -> XHCI at runtime).
pub fn take_uac_params() -> alloc::vec::Vec<(u8, super::uaudio::UacParams)> {
    let mut g = XHCI.lock();
    let mut out = alloc::vec::Vec::new();
    if let Some(hc) = g.as_mut() {
        for (i, d) in hc.devices.iter_mut().enumerate() {
            if let Some(dev) = d.as_mut() {
                if let Some(p) = dev.uac.take() {
                    out.push((i as u8, p));
                }
            }
        }
    }
    out
}

/// Video-class counterpart of [`take_uac_params`], drained by
/// `uvc::register_pending_from_xhci`.
pub fn take_uvc_params() -> alloc::vec::Vec<(u8, super::uvc::UvcParams)> {
    let mut g = XHCI.lock();
    let mut out = alloc::vec::Vec::new();
    if let Some(hc) = g.as_mut() {
        for (i, d) in hc.devices.iter_mut().enumerate() {
            if let Some(dev) = d.as_mut() {
                if let Some(p) = dev.uvc.take() {
                    out.push((i as u8, p));
                }
            }
        }
    }
    out
}

/// Point the isoc OUT engine at the ALSA ring. The ring is physically
/// contiguous DMA memory owned by the sound core; the controller reads it
/// directly. Must be called with the stream stopped and drained.
pub fn isoc_out_configure(
    slot: u8,
    dci: u32,
    data_pa: u64,
    data_bytes: usize,
    frame_bytes: usize,
    packet_bytes: usize,
) -> Result<(), &'static str> {
    if data_bytes == 0 || frame_bytes == 0 || packet_bytes == 0 {
        return Err("isoc out bad params");
    }
    let mut g = XHCI.lock();
    let hc = g.as_mut().ok_or("no xhci")?;
    let dev = hc.devices.get_mut(slot as usize).and_then(|d| d.as_mut()).ok_or("isoc out no slot")?;
    let st = dev.isoc_out.as_mut().ok_or("isoc out no ep")?;
    if st.started {
        return Err("isoc out busy");
    }
    if st.dci != dci {
        return Err("isoc out dci mismatch");
    }
    if !st.inflight.is_empty() {
        return Err("isoc out still draining");
    }
    st.data_pa = data_pa;
    st.data_bytes = data_bytes;
    st.frame_bytes = frame_bytes;
    st.packet_bytes = packet_bytes;
    st.next_off = 0;
    st.submitted = 0;
    ISOC_OUT_CONSUMES[slot as usize].store(0, Ordering::Release);
    Ok(())
}

/// Let `poll()` start feeding the isoc OUT ring.
pub fn isoc_out_start(slot: u8) {
    let mut g = XHCI.lock();
    let Some(hc) = g.as_mut() else { return };
    if let Some(st) = hc.devices.get_mut(slot as usize).and_then(|d| d.as_mut()).and_then(|d| d.isoc_out.as_mut()) {
        st.started = true;
    }
}

/// Stop feeding the isoc OUT ring (packets already submitted still complete).
pub fn isoc_out_stop(slot: u8) {
    let mut g = XHCI.lock();
    let Some(hc) = g.as_mut() else { return };
    if let Some(st) = hc.devices.get_mut(slot as usize).and_then(|d| d.as_mut()).and_then(|d| d.isoc_out.as_mut()) {
        st.started = false;
    }
}

/// Bytes consumed by the isoc OUT device so far (lock-free: the PCM
/// `pointer()` callback may run under the PCM runtime spinlock).
pub fn isoc_out_consumed_bytes(slot: u8) -> u64 {
    ISOC_OUT_CONSUMES
        .get(slot as usize)
        .map(|a| a.load(Ordering::Acquire))
        .unwrap_or(0)
}

/// Stop isoc OUT and wait (bounded by a TICKS deadline) for the packets the
/// controller already owns to complete, before the caller's ALSA ring may be
/// freed. The XHCI lock is released while parked, so a TICKS deadline can
/// actually advance.
pub fn isoc_out_close(slot: u8, timeout_ticks: u64) -> Result<(), &'static str> {
    isoc_out_stop(slot);
    let now = crate::time::TICKS.load(Ordering::Relaxed) as u64;
    let deadline = now.saturating_add(timeout_ticks);
    loop {
        let pending = {
            let mut g = XHCI.lock();
            let hc = g.as_mut().ok_or("no xhci")?;
            hc.drain_events();
            match hc
                .devices
                .get_mut(slot as usize)
                .and_then(|d| d.as_mut())
                .and_then(|d| d.isoc_out.as_mut())
            {
                Some(st) if st.inflight.is_empty() => {
                    // The caller's ALSA ring may be freed now: forget its
                    // span so a later start without configure cannot submit
                    // into freed memory.
                    st.data_pa = 0;
                    st.data_bytes = 0;
                    0
                }
                Some(st) => st.inflight.len(),
                None => 0,
            }
        };
        if pending == 0 {
            return Ok(());
        }
        let now = crate::time::TICKS.load(Ordering::Relaxed) as u64;
        if now >= deadline {
            return Err("isoc out drain timeout");
        }
        // One-tick sleep slice; the tick sweep wakes Sleep waiters. No lock
        // is held here (the XHCI guard was scoped and dropped above).
        crate::tasks::block_current_thread(crate::tasks::PendingBlock::Sleep { deadline: now + 1 });
    }
}

/// Arm isoc IN capture: queue `MAX_ISOC_IN_PACKETS` staging packets.
pub fn isoc_in_start(slot: u8) {
    let mut g = XHCI.lock();
    let Some(hc) = g.as_mut() else { return };
    let db_base = hc.db_base;
    let Some(st) = hc.devices.get_mut(slot as usize).and_then(|d| d.as_mut()).and_then(|d| d.isoc_in.as_mut()) else {
        return;
    };
    if st.started {
        return;
    }
    st.started = true;
    for i in 0..MAX_ISOC_IN_PACKETS {
        let off = i * st.packet_bytes;
        let pa = st.buf.phys().0 + off as u64;
        let trb = st.ring.push_trb(pa, st.packet_bytes as u32, (TRB_NORMAL << 10) | F_IOC | F_SIA);
        st.inflight.push_back((trb, off, st.packet_bytes as u32));
    }
    let dci = st.dci;
    ring_doorbell(db_base, slot as u32, dci);
}

/// Stop isoc IN capture. Queued completions stay readable.
pub fn isoc_in_stop(slot: u8) {
    let mut g = XHCI.lock();
    let Some(hc) = g.as_mut() else { return };
    let Some(st) = hc.devices.get_mut(slot as usize).and_then(|d| d.as_mut()).and_then(|d| d.isoc_in.as_mut()) else {
        return;
    };
    st.started = false;
}

/// Reconfigure the running isoc IN endpoint for a different streaming
/// alternate setting (UVC alt switch): quiesce the old ring, reprogram the
/// endpoint context (max packet size, interval, mult), install a fresh ring
/// and staging buffer, and restart if the stream was running.
///
/// Process context only. The XHCI lock is released around every park, so the
/// bounded drain can make progress while the controller retires the TRBs it
/// already owns. Returns false on any failure; the old ring is then left
/// intact and stopped -- the state is replaced only after the Configure
/// Endpoint command succeeded, so a failure never leaves the driver
/// bookkeeping half-matched to the controller's.
pub fn isoc_in_reconfigure(slot: u8, mps: u16, interval: u8, mult: u8) -> bool {
    let ok = reconfigure_isoc_in(slot, mps, interval, mult);
    if ok {
        let n = ISOC_RECONFIGURES.fetch_add(1, Ordering::Relaxed) + 1;
        crate::dprintln!(
            "[XHCI] isoc_in_reconfigure slot={} mps={} interval={} mult={} ok (reconfigures={})",
            slot, mps, interval, mult, n
        );
    } else {
        let n = ISOC_RECONFIGURE_FAILS.fetch_add(1, Ordering::Relaxed) + 1;
        crate::dprintln!(
            "[XHCI] isoc_in_reconfigure slot={} mps={} interval={} mult={} FAILED (fails={})",
            slot, mps, interval, mult, n
        );
    }
    ok
}

/// Body of [`isoc_in_reconfigure`]: true only when the new ring is installed.
fn reconfigure_isoc_in(slot: u8, mps: u16, interval: u8, mult: u8) -> bool {
    let packet_bytes = (mps as usize & 0x7FF) * ((mult as usize & 3) + 1);
    if slot as usize >= MAX_SLOTS || packet_bytes == 0 {
        return false;
    }

    // Phase 1 -- quiesce. `started = false` stops both doorbell sites (the
    // arm loop and `isoc_in_complete`'s re-arm); the TRBs the controller
    // already owns retire into `inflight` as their completion events drain.
    // The guard is scoped so the park below never holds XHCI.
    let deadline = crate::time::TICKS.load(Ordering::Relaxed) as u64 + ISOC_RECONFIG_DRAIN_TICKS;
    let mut was_started = false;
    loop {
        let pending = {
            let mut g = XHCI.lock();
            let Some(hc) = g.as_mut() else { return false };
            {
                let Some(st) = hc
                    .devices
                    .get_mut(slot as usize)
                    .and_then(|d| d.as_mut())
                    .and_then(|d| d.isoc_in.as_mut())
                else {
                    return false;
                };
                // A concurrent start during the drain is folded into the
                // restart: its TRBs are abandoned by the Configure Endpoint
                // below (old ring), so re-arming afterwards cannot alias its
                // staging slots.
                was_started |= st.started;
                st.started = false; // stop doorbells before draining
            }
            hc.drain_events();
            hc.devices
                .get_mut(slot as usize)
                .and_then(|d| d.as_mut())
                .and_then(|d| d.isoc_in.as_mut())
                .map(|st| st.inflight.len())
                .unwrap_or(0)
        };
        if pending == 0 {
            break;
        }
        let now = crate::time::TICKS.load(Ordering::Relaxed) as u64;
        if now >= deadline {
            crate::dprintln!(
                "[XHCI] isoc_in_reconfigure slot={}: drain timeout, {} packet(s) still owned; ring left stopped",
                slot,
                pending
            );
            return false;
        }
        // One-tick slice: the tick sweep wakes Sleep waiters, and the MSI-X
        // handler / idle poll drain the completions meanwhile.
        crate::tasks::block_current_thread(crate::tasks::PendingBlock::Sleep { deadline: now + 1 });
    }

    // Phase 2 -- reprogram under one guard, so no completion or start can
    // interleave between the Configure Endpoint command and the state swap.
    let mut g = XHCI.lock();
    let Some(hc) = g.as_mut() else { return false };
    let (speed, dci) = {
        let Some(dev) = hc.devices.get(slot as usize).and_then(|d| d.as_ref()) else {
            return false;
        };
        let Some(st) = dev.isoc_in.as_ref() else { return false };
        (dev.speed, st.dci)
    };
    let ep_addr = (dci.saturating_sub(1) / 2) as u8;
    let Some(ring) = Ring::new() else {
        crate::dprintln!("[XHCI] isoc_in_reconfigure slot={}: ring alloc failed", slot);
        return false;
    };
    let Some(buf) = DmaBuf::new(MAX_ISOC_IN_PACKETS * packet_bytes) else {
        crate::dprintln!("[XHCI] isoc_in_reconfigure slot={}: staging alloc failed", slot);
        return false;
    };
    if !hc.config_isoc_ep(slot, speed, ep_addr, mps, interval, mult, true, &ring) {
        crate::dprintln!(
            "[XHCI] isoc_in_reconfigure slot={}: config_ep failed (mps={} interval={} mult={})",
            slot, mps, interval, mult
        );
        return false;
    }
    let db_base = hc.db_base;
    let Some(st) = hc
        .devices
        .get_mut(slot as usize)
        .and_then(|d| d.as_mut())
        .and_then(|d| d.isoc_in.as_mut())
    else {
        // The device cannot vanish while XHCI is held. If it somehow did, the
        // freshly configured ring is leaked (DmaBuf has no free path) rather
        // than freed under the controller.
        return false;
    };
    st.ring = ring;
    st.buf = buf;
    st.packet_bytes = packet_bytes;
    // Configure Endpoint moved the controller's dequeue to the new ring: the
    // old TRBs are abandoned, and the old ring/buffer leak by design (DmaBuf
    // has no free path, see the bulk-buffer note). A late completion for one
    // of them finds no in-flight entry and is logged, never copied from the
    // old staging buffer.
    st.inflight.clear();
    st.done.clear();
    if was_started {
        st.started = true;
        for i in 0..MAX_ISOC_IN_PACKETS {
            let off = i * st.packet_bytes;
            let pa = st.buf.phys().0 + off as u64;
            let trb = st.ring.push_trb(pa, st.packet_bytes as u32, (TRB_NORMAL << 10) | F_IOC | F_SIA);
            st.inflight.push_back((trb, off, st.packet_bytes as u32));
        }
        ring_doorbell(db_base, slot as u32, st.dci);
    }
    true
}

/// Pop one completed isoc IN packet into `out`. Returns the copied length.
/// Process context only (takes the XHCI lock).
pub fn isoc_in_recv(slot: u8, out: &mut [u8]) -> Option<usize> {
    let mut g = XHCI.lock();
    let hc = g.as_mut()?;
    let dev = hc.devices.get_mut(slot as usize)?.as_mut()?;
    let st = dev.isoc_in.as_mut()?;
    let (off, len) = st.done.pop_front()?;
    let n = len.min(out.len());
    if n == 0 {
        return Some(0);
    }
    // SAFETY: `off + len` lies inside the staging DmaBuf (armed packets use
    // offsets `i * packet_bytes` for i < MAX_ISOC_IN_PACKETS, and the buffer
    // is exactly MAX_ISOC_IN_PACKETS * packet_bytes). `n <= len`, and `out`
    // is a distinct caller buffer with at least `n` bytes.
    unsafe {
        core::ptr::copy_nonoverlapping(st.buf.as_mut_ptr().add(off), out.as_mut_ptr(), n);
    }
    Some(n)
}

// ── Init & enumeration ───────────────────────────────────────────────────────

const PCI_MAX_BUSES: u8 = 255;
const PCI_MAX_DEVICES: u8 = 32;
const PCI_MAX_FUNCTIONS: u8 = 8;

pub fn init() -> bool {
    let mut found = false;
    for bus in 0..PCI_MAX_BUSES {
        for device in 0..PCI_MAX_DEVICES {
            for function in 0..PCI_MAX_FUNCTIONS {
                let addr = PciAddress::new(bus, device, function);
                if !addr.present() {
                    continue;
                }
                let (base, sub, prog_if) = addr.class_code();
                if base == 0x0C && sub == 0x03 {
                    crate::dprintln!("[XHCI] probe bus {} dev {} fn {}: prog_if={:#x}", bus, device, function, prog_if);
                }
                if base == 0x0C && sub == 0x03 && prog_if == 0x30 {
                    found |= init_controller(addr);
                }
            }
        }
    }
    XHCI_PRESENT.store(found, Ordering::Relaxed);
    found
}

fn init_controller(addr: PciAddress) -> bool {
    crate::dprintln!("[XHCI] init_controller: probing");
    addr.enable_memory_and_master();
    let mmio = match addr.map_bar(0) {
        Ok((v, _)) => v,
        Err(e) => {
            crate::dprintln!("[XHCI] map_bar failed: {}", e);
            return false;
        }
    };

    unsafe {
        let caplength = core::ptr::read_volatile(mmio.0 as *const u8) as usize;
        let hcs1 = core::ptr::read_volatile((mmio.0 + HCSPARAMS1 as u64) as *const u32);
        let hcc1 = core::ptr::read_volatile((mmio.0 + HCCPARAMS1 as u64) as *const u32);
        // DBOFF/RTSOFF are already byte offsets (bits [3:0] reserved).
        let dboff =
            core::ptr::read_volatile((mmio.0 + DBOFF as u64) as *const u32) as usize & !0xF;
        let rtsoff =
            core::ptr::read_volatile((mmio.0 + RTSOFF as u64) as *const u32) as usize & !0xF;

        let op_base = caplength;
        let cmd_reg = mmio.0 + (op_base + OP_USBCMD) as u64;
        let sts_reg = mmio.0 + (op_base + OP_USBSTS) as u64;

        // HCRST, wait for it to complete.
        core::ptr::write_volatile((cmd_reg as *mut u32), core::ptr::read_volatile(cmd_reg as *const u32) | USBCMD_HCRST);
        let mut n = 0;
        while core::ptr::read_volatile(cmd_reg as *const u32) & USBCMD_HCRST != 0 && n < 1_000_000 {
            core::hint::spin_loop();
            n += 1;
        }
        n = 0;
        while core::ptr::read_volatile(sts_reg as *const u32) & USBSTS_CNR != 0 && n < 1_000_000 {
            core::hint::spin_loop();
            n += 1;
        }
        if n >= 1_000_000 {
            crate::dprintln!("[XHCI] controller reset timeout");
            return false;
        }

        crate::dprintln!("[XHCI] caps ok: ports={} slots={} csz={}", (hcs1 >> 24) as usize, hcs1 & 0xFF, if hcc1 & 4 != 0 {64} else {32});
        if hcc1 & 1 == 0 {
            crate::dprintln!("[XHCI] WARNING: controller lacks 64-bit DMA (AC64=0); buffers above 4GB will corrupt");
        }
        let pagesz = core::ptr::read_volatile((mmio.0 + op_base as u64 + OP_PAGESIZE as u64) as *const u32);
        crate::dprintln!("[XHCI] pagesize reg={:#x}", pagesz);
        crate::dprintln!(
            "[XHCI] caps: caplength={:#x} dboff={:#x} rtsoff={:#x}",
            caplength, dboff, rtsoff
        );
        let max_slots = (hcs1 & 0xFF) as usize;
        let max_ports = (hcs1 >> 24) as usize;
        let ctx_size = if hcc1 & (1 << 2) != 0 { 64 } else { 32 };

        let dcbaa = match DmaBuf::new_aligned(4096, 64 * 1024) {
            Some(b) => b,
            None => {
                crate::dprintln!("[XHCI] dcbaa alloc failed");
                return false;
            }
        };
        let input_ctx = match DmaBuf::new_aligned(4096, 64 * 1024) {
            Some(b) => b,
            None => {
                crate::dprintln!("[XHCI] input_ctx alloc failed");
                return false;
            }
        };
        let cmd_ring = match Ring::new() {
            Some(r) => r,
            None => {
                crate::dprintln!("[XHCI] cmd_ring alloc failed");
                return false;
            }
        };
        let event_ring = match DmaBuf::new_aligned(TRBS_PER_RING * 16, 64 * 1024) {
            Some(b) => b,
            None => {
                crate::dprintln!("[XHCI] event_ring alloc failed");
                return false;
            }
        };

        let mut hc = Xhci {
            mmio,
            op_base,
            rt_base: rtsoff,
            db_base: mmio.0 as usize + dboff,
            max_ports,
            ctx_size,
            dcbaa,
            input_ctx,
            cmd_ring,
            event_ring,
            event_cycle: 1,
            event_idx: 0,
            devices: Default::default(),
            msi_x: false,
        };

        // Check for MSI-X capability (0x11).
        let mut msi_x_enabled = false;
        if let Some(cap_off) = addr.find_capability(0x11) {
            let ctrl = addr.read_config_u16(cap_off as u32 + 2);
            let table_info = addr.read_config_u32(cap_off as u32 + 4);
            let table_bir = (table_info & 0x7) as u32;
            let table_offset = (table_info & !0x7) as usize;

            crate::dprintln!(
                "[XHCI] MSI-X cap found at {:#x}: ctrl={:#x}, bir={}, offset={:#x}",
                cap_off, ctrl, table_bir, table_offset
            );

            // Table BIR is typically BAR 0 (or another memory BAR).
            let table_vaddr = if table_bir == 0 {
                Some(mmio.0 + table_offset as u64)
            } else {
                addr.map_bar(table_bir).ok().map(|(v, _)| v.0 + table_offset as u64)
            };

            if let Some(tbl_ptr) = table_vaddr {
                // Table Entry 0:
                // Offset 0: Message Address (Lower 32 bits)
                // Offset 4: Message Upper Address
                // Offset 8: Message Data
                // Offset 12: Vector Control (bit 0 = Mask)
                let lapic_id = crate::arch::x86_64::apic::lapic_id();
                let msg_addr = 0xFEE0_0000u64 | ((lapic_id as u64) << 12);
                let msg_data = crate::interrupts::XHCI_INTERRUPT_ID as u32;

                unsafe {
                    let entry_ptr = tbl_ptr as *mut u32;
                    core::ptr::write_volatile(entry_ptr.add(0), msg_addr as u32);
                    core::ptr::write_volatile(entry_ptr.add(1), (msg_addr >> 32) as u32);
                    core::ptr::write_volatile(entry_ptr.add(2), msg_data);
                    core::ptr::write_volatile(entry_ptr.add(3), 0); // Unmask entry 0
                }

                // Enable MSI-X in PCI capability (bit 15 = MSI-X Enable, bit 14 = Function Mask clear)
                let new_ctrl = (ctrl | (1 << 15)) & !(1 << 14);
                unsafe { addr.write_config_u16(cap_off as u32 + 2, new_ctrl) };

                msi_x_enabled = true;
                hc.msi_x = true;
                crate::dprintln!("[XHCI] MSI-X enabled: lapic_id={} vector={:#x}", lapic_id, msg_data);
            }
        }

        hc.op_wr(OP_CONFIG, max_slots.min(MAX_SLOTS) as u32);

        let p = hc.dcbaa.phys().0;
        hc.op_wr(OP_DCBAAP, p as u32);
        hc.op_wr(OP_DCBAAP + 4, (p >> 32) as u32);

        crate::dprintln!("[XHCI] stage: regs written");
        // CRCR with Ring Cycle State = 1 (initial cycle).
        let crcr = hc.cmd_ring.phys() | 1;
        hc.op_wr(OP_CRCR, crcr as u32);
        hc.op_wr(OP_CRCR + 4, (crcr >> 32) as u32);

        // Event ring segment table (single segment).
        let erst = match DmaBuf::new_aligned(64, 64 * 1024) {
            Some(b) => b,
            None => {
                crate::dprintln!("[XHCI] erst alloc failed");
                return false;
            }
        };
        unsafe {
            let e = erst.as_mut_ptr() as *mut u64;
            let seg = hc.event_ring.phys().0;
            core::ptr::write_volatile(e, seg);
            core::ptr::write_volatile(e.add(1), TRBS_PER_RING as u64);
        }
        let ir = hc.rt_base + RT_IR0;
        // If MSI-X is enabled, set Interrupt Enable (bit 1) and ack pending (bit 0); otherwise polled (IE=0).
        let iman_val = if msi_x_enabled { 3 } else { 1 };
        hc.wr32(ir + IR_IMAN, iman_val);
        hc.wr32(ir + IR_ERSTSZ, 1);
        let ba = erst.phys().0;
        hc.wr32(ir + IR_ERSTBA, ba as u32);
        hc.wr32(ir + IR_ERSTBA + 4, (ba >> 32) as u32);
        let dp = hc.event_ring.phys().0;
        hc.wr32(ir + IR_ERDP, dp as u32);
        hc.wr32(ir + IR_ERDP + 4, (dp >> 32) as u32);

        crate::dprintln!("[XHCI] stage: rings programmed (iman={:#x})", iman_val);
        // Run (RS=1, and if MSI-X enabled, INTE=1).
        let usbcmd = hc.op_rd(OP_USBCMD) | USBCMD_RS | if msi_x_enabled { (1 << 2) /* INTE */ } else { 0 };
        hc.op_wr(OP_USBCMD, usbcmd);
        crate::dprintln!("[XHCI] controller running (usbcmd={:#x})", usbcmd);

        // Power ports, ack change bits.
        for i in 0..hc.max_ports {
            hc.portsc_set(i, PSC_PP, 0);
            hc.portsc_set(i, PSC_CSC | PSC_PEC, 0);
        }
        spin_delay_ms(100);

        crate::dprintln!("[XHCI] stage: ports powered");
        let mut any = false;
        for i in 0..hc.max_ports {
            if hc.portsc(i) & PSC_CCS == 0 {
                continue;
            }
            if enumerate_port(&mut hc, i) {
                finish_attach(&mut hc, i);
                any = true;
                crate::dprintln!("[XHCI] port {}: device online", i + 1);
            }
        }

        if !any {
            crate::dprintln!("[XHCI] no devices attached");
        }
        *XHCI.lock() = Some(hc);
        // Register any mass-storage/audio/video devices found during
        // enumeration (XHCI guard above is a dropped statement temporary).
        crate::drivers::usb::msc::register_pending_from_xhci();
        crate::drivers::usb::uaudio::register_pending_from_xhci();
        crate::drivers::usb::uvc::register_pending_from_xhci();
        true
    }
}

fn spin_delay_ms(ms: u64) {
    // ponytail: TICKS isn't ticking yet during early boot (pci scan runs
    // before lapic_timer_start), so use a calibrated busy-wait.
    // ~200k iterations ≈ 1ms at typical TSC speeds under KVM.
    let iters = ms * 200_000;
    for _ in 0..iters {
        core::hint::spin_loop();
    }
}

/// Reset port, assign a slot, address the device, read descriptors,
/// SET_CONFIG, switch to boot protocol, open the interrupt IN endpoint.
fn enumerate_port(hc: &mut Xhci, port: usize) -> bool {
    // Reset.
    hc.portsc_set(port, PSC_PR, 0);
    spin_delay_ms(30);
    let mut enabled = false;
    for _ in 0..20 {
        if hc.portsc(port) & PSC_PED != 0 {
            enabled = true;
            break;
        }
        spin_delay_ms(5);
    }
    if !enabled {
        crate::dprintln!("[XHCI] port {}: no enable after reset", port + 1);
        return false;
    }
    let speed = (hc.portsc(port) >> PSC_SPEED_SHIFT) & 0xF;

    // Enable slot.
    let (slot, cc) = match hc.submit_cmd(0, 0, TRB_ENABLE_SLOT << 10) {
        Some(v) => v,
        None => return false,
    };
    if cc != CC_SUCCESS || slot == 0 || slot as usize >= MAX_SLOTS {
        crate::dprintln!("[XHCI] enable_slot cc={}", cc);
        return false;
    }

    // Output device context page for this slot.
    let dev_ctx = match DmaBuf::new_aligned(4096, 64 * 1024) {
        Some(b) => b,
        None => return false,
    };
    unsafe {
        let e = (hc.dcbaa.as_mut_ptr() as *mut u64).add(slot as usize);
        core::ptr::write_volatile(e, dev_ctx.phys().0);
    }

    let mps0: u32 = match speed {
        1 => 8,   // low-speed
        2 => 64,  // full-speed
        3 => 64,  // high-speed
        _ => 512, // super-speed
    };

    // EP0 transfer ring must exist before ADDRESS_DEVICE (its dequeue goes
    // into the input context).
    let ep0_ring = match Ring::new() {
        Some(r) => r,
        None => return false,
    };

    // ADDRESS_DEVICE with input context: slot ctx (A0) + EP0 ctx (A1).
    hc.clear_input_ctx();
    {
        let ctx = hc.input_ctx();
        let deq = ep0_ring.deq_with_cycle();
        unsafe {
            ctx.wr32(ctx.off(0) + 4, 0b11); // ADD flags: slot + ep0
            // Slot context.
            ctx.wr32(ctx.off(1) + 0, 0); // route string
            ctx.wr32(ctx.off(1) + 4, (port as u32 + 1) << 16); // RH port
            ctx.wr32(
                ctx.off(1) + 8,
                (speed << 20) | (1 << 27),
            ); // speed, context entries = 1
            write_ep_ctx(&ctx, 2, mps0, 4, 0, 8, deq);
        }
    }
    let ip = hc.input_ctx.phys().0;
    match hc.submit_cmd(ip, 0, (TRB_ADDRESS_DEVICE << 10) | (slot as u32) << 24) {
        Some((_slot2, CC_SUCCESS)) => {}
        Some((_, cc)) => {
            crate::dprintln!("[XHCI] address_device cc={}", cc);
            return false;
        }
        None => return false,
    }

    let dev = UsbDevice {
        kind: DevKind::Unknown,
        vid: 0,
        pid: 0,
        speed,
        bulk_in_ring: None,
        bulk_out_ring: None,
        bulk_in_addr: 0,
        bulk_out_addr: 0,
        bulk_in_buf: None,
        bulk_out_buf: None,
        bulk_in_torn: false,
        bulk_out_torn: false,
        msc: None,
        uac: None,
        uvc: None,
        isoc_out: None,
        isoc_in: None,
        port,
        evdev_minor: usize::MAX,
        ep0: ep0_ring,
        int_ring: None,
        int_ep_addr: 0,
        iface_num: 0,
        report_buf: None,
        report_len: 0,
        last_mods: 0,
        last_keys: [0; 6],
        last_buttons: 0,
        last_x: 0,
        last_y: 0,
        last_pos_valid: false,
        rem_x: 0,
        rem_y: 0,
        layout: None,
    };
    hc.devices[slot as usize] = Some(dev);

    // Read first 8 bytes of the device descriptor → bMaxPacketSize0.
    let mut dd = [0u8; 8];
    if !hc.ctrl_xfer(slot, 0x80, 0x06, 0x0100, 0, 8, &mut dd) {
        return false;
    }
    let real_mps = dd[7] as u32;
    if real_mps > 0 && real_mps != mps0 {
        hc.clear_input_ctx();
        let ctx = hc.input_ctx();
        let deq = hc.devices[slot as usize]
            .as_ref()
            .map(|d| d.ep0.deq_with_cycle())
            .unwrap_or(0);
        unsafe {
            ctx.wr32(ctx.off(0) + 4, 0b11);
            ctx.wr32(ctx.off(1) + 8, (speed << 20) | (1 << 27));
            write_ep_ctx(&ctx, 2, real_mps, 4, 0, 8, deq);
        }
        let ip = hc.input_ctx.phys().0;
        let _ = hc.submit_cmd(ip, 0, (TRB_EVALUATE_CTX << 10) | (slot as u32) << 24);
    }

    // Full device descriptor (for logging/class info).
    let mut dd18 = [0u8; 18];
    let _ = hc.ctrl_xfer(slot, 0x80, 0x06, 0x0100, 0, 18, &mut dd18);
    if let Some(dev) = hc.devices[slot as usize].as_mut() {
        dev.vid = u16::from_le_bytes([dd18[8], dd18[9]]);
        dev.pid = u16::from_le_bytes([dd18[10], dd18[11]]);
    }

    // Config descriptor header → total length.
    let mut cfg_hdr = [0u8; 9];
    if !hc.ctrl_xfer(slot, 0x80, 0x06, 0x0200, 0, 9, &mut cfg_hdr) {
        return false;
    }
    let total = u16::from_le_bytes([cfg_hdr[2], cfg_hdr[3]]) as usize;
    // 4 KiB cap: UVC/audio config descriptor sets (class-specific VC/VS/AC/AS
    // descriptors plus every alt setting) routinely exceed the old 512.
    let total = total.clamp(9, 4096);
    let mut cfg = alloc::vec![0u8; total];
    if !hc.ctrl_xfer(slot, 0x80, 0x06, 0x0200, 0, total as u16, &mut cfg) {
        return false;
    }

    // Walk descriptors: find HID interface + its interrupt-IN endpoint and HID descriptor.
    let mut iface_num: u8 = 0;
    let mut iface_proto: u8 = 0;
    let mut iface_sub: u8 = 0;
    let mut hid_iface = false;
    let mut msc_iface = false;
    let mut msc_iface_num: u8 = 0;
    let mut audio_iface = false;
    let mut video_iface = false;
    let mut bulk_in: Option<(u8, u16)> = None;
    let mut bulk_out: Option<(u8, u16)> = None;
    let mut ep_addr: u8 = 0;
    let mut ep_interval: u8 = 8;
    let mut hid_report_desc_len: usize = 0;
    let mut i = 0usize;
    while i + 2 <= cfg.len() {
        let dlen = cfg[i] as usize;
        let dtype = cfg[i + 1];
        if dlen < 2 || i + dlen > cfg.len() {
            break;
        }
        match dtype {
            0x04 => {
                // Interface descriptor
                hid_iface = cfg[i + 5] == 0x03; // bInterfaceClass == HID
                // Audio (0x01) and Video (0x0E) class interfaces: the class
                // drivers parse the whole config blob themselves.
                if cfg[i + 5] == 0x01 {
                    audio_iface = true;
                }
                if cfg[i + 5] == 0x0E {
                    video_iface = true;
                }
                // Mass storage, SCSI transparent (proto 0x50) or unspecified (0x00).
                msc_iface = cfg[i + 5] == 0x08 && (cfg[i + 7] == 0x50 || cfg[i + 7] == 0x00);
                if msc_iface {
                    msc_iface_num = cfg[i + 2];
                }
                iface_num = cfg[i + 2];
                iface_proto = cfg[i + 7]; // 1=boot keyboard, 2=boot mouse
                iface_sub = cfg[i + 6];   // 1=boot keyboard, 2=boot mouse
            }
            0x21 => {
                // HID descriptor: wDescriptorLength at offset 7..9
                if hid_iface && dlen >= 9 {
                    hid_report_desc_len = u16::from_le_bytes([cfg[i + 7], cfg[i + 8]]) as usize;
                }
            }
            0x05 => {
                // Endpoint descriptor
                let attr = cfg[i + 3];
                let addr_ = cfg[i + 2];
                if hid_iface && attr & 0x03 == 0x03 && addr_ & 0x80 != 0 {
                    ep_addr = addr_;
                    ep_interval = cfg[i + 6];
                }
                if msc_iface && attr & 0x03 == 0x02 {
                    // bulk endpoint on the MSC interface
                    let mps = u16::from_le_bytes([cfg[i + 4], cfg[i + 5]]);
                    if addr_ & 0x80 != 0 {
                        bulk_in = Some((addr_, mps));
                    } else {
                        bulk_out = Some((addr_, mps));
                    }
                }
            }
            _ => {}
        }
        i += dlen;
    }
    // Audio and video devices own their whole configuration (multiple
    // interfaces, class-specific descriptors, isochronous endpoints); the
    // class drivers parse `cfg` and configure their endpoints. Checked
    // before the MSC bulk heuristic so a camera/audio device with bulk
    // pipes is never misclassified as storage.
    if audio_iface {
        return match super::uaudio::attach(hc, slot, speed, &cfg) {
            Some(p) => {
                if let Some(dev) = hc.devices[slot as usize].as_mut() {
                    dev.kind = DevKind::Audio;
                    dev.uac = Some(p);
                }
                true
            }
            None => {
                crate::dprintln!("[USB-AUDIO] slot {}: attach failed", slot);
                false
            }
        };
    }
    if video_iface {
        return match super::uvc::attach(hc, slot, speed, &cfg) {
            Some(p) => {
                if let Some(dev) = hc.devices[slot as usize].as_mut() {
                    dev.kind = DevKind::Video;
                    dev.uvc = Some(p);
                }
                true
            }
            None => {
                crate::dprintln!("[USB-UVC] slot {}: attach failed", slot);
                false
            }
        };
    }
    // Mass-storage devices have no HID endpoint: attach via bulk pipes.
    if let (Some((in_addr, in_mps)), Some((out_addr, out_mps))) = (bulk_in, bulk_out) {
        return attach_msc(hc, slot, port, speed, msc_iface_num, in_addr, in_mps, out_addr, out_mps);
    }
    if ep_addr == 0 {
        crate::dprintln!("[XHCI] slot {}: no HID interrupt-IN endpoint", slot);
        return false;
    }

    // Classify from descriptor bytes only (no GET_PROTOCOL probe: unsupported
    // class requests STALL EP0 and complicate recovery).
    // ponytail: boot subclass(1)+proto decides; old (1,_)->kbd arm swallowed boot mice.
    let boot_kind = match (iface_sub, iface_proto) {
        (1, 2) => DevKind::Mouse, // boot mouse (usb-mouse: sub=1, proto=2)
        (1, _) => DevKind::Keyboard,
        (_, 2) => DevKind::Mouse,
        _ => DevKind::Tablet, // no boot protocol: absolute HID pointer
    };
    let boot_report_len = match boot_kind {
        DevKind::Keyboard => 8,
        DevKind::Mouse => 4,
        DevKind::Tablet => 8,
        DevKind::MassStorage | DevKind::Audio | DevKind::Video | DevKind::Unknown => 8,
    };

    // SET_CONFIGURATION(1).
    if !hc.ctrl_xfer(slot, 0x00, 0x09, 1, 0, 0, &mut []) {
        let mut probe = [0u8; 1];
        let proto_ok = hc.ctrl_xfer(slot, 0xA1, 0x03, 0, iface_num as u16, 1, &mut probe);
        crate::dprintln!(
            "[XHCI] slot {}: SET_CONFIG failed (post-probe GET_PROTOCOL ok={} val={})",
            slot, proto_ok, probe[0]
        );
    }

    // Fetch and parse HID report descriptor if advertised
    let mut parsed_layout: Option<ReportLayout> = None;
    if hid_report_desc_len > 0 {
        let rlen = hid_report_desc_len.clamp(1, 512);
        let mut rdesc = alloc::vec![0u8; rlen];
        if hc.ctrl_xfer(
            slot,
            0x81,
            0x06,
            0x2200,
            iface_num as u16,
            rlen as u16,
            &mut rdesc,
        ) {
            if let Some(layout) = parse_report_map(&rdesc) {
                crate::dprintln!(
                    "[XHCI] slot {}: report layout {} fields {} bits (kbd={} ptr={} abs={})",
                    slot,
                    layout.fields.len(),
                    layout.total_bits,
                    layout.has_keyboard,
                    layout.has_pointer,
                    layout.is_absolute,
                );
                parsed_layout = Some(layout);
            } else {
                crate::dprintln!("[XHCI] slot {}: report-desc parse failed, boot fallback", slot);
            }
        } else {
            crate::dprintln!("[XHCI] slot {}: GET_DESCRIPTOR(HID_REPORT) failed, boot fallback", slot);
        }
    }

    let (kind, report_len) = if let Some(ref layout) = parsed_layout {
        let k = if layout.has_keyboard {
            DevKind::Keyboard
        } else if layout.has_pointer {
            if layout.is_absolute {
                DevKind::Tablet
            } else {
                DevKind::Mouse
            }
        } else {
            boot_kind
        };
        let rlen = ((layout.total_bits as usize + 7) / 8).max(boot_report_len);
        (k, rlen)
    } else {
        crate::dprintln!("[XHCI] slot {}: report-desc parse failed, boot fallback", slot);
        // SET_PROTOCOL(boot) — class request to interface.
        let mut none = [];
        let _ = hc.ctrl_xfer(slot, 0x21, 0x0B, 0, iface_num as u16, 0, &mut none);
        (boot_kind, boot_report_len)
    };

    // Open the interrupt IN endpoint via CONFIG_ENDPOINT.
    let report_buf = match DmaBuf::new_aligned(64, 64 * 1024) {
        Some(b) => b,
        None => return false,
    };
    let int_ring = match Ring::new() {
        Some(r) => r,
        None => return false,
    };

    hc.clear_input_ctx();
    {
        let ctx = hc.input_ctx();
        let ep_index = 2 * (ep_addr & 0x0F) as usize + 1; // IN ep1 → 3
        let deq = int_ring.deq_with_cycle();
        unsafe {
            ctx.wr32(ctx.off(0) + 4, (1 << ep_index) | 1); // add slot + this EP
            ctx.wr32(
                ctx.off(1) + 8,
                (speed << 20) | (((ep_index + 1) as u32) << 27),
            );
            // Input-side EP contexts sit one index above the completion
            // index (ctrl=0, slot=1, ep0=2, ...): QEMU reads EP comp-index i
            // at ictx + 32*(i+1).
            // Context interval encoding differs by bus speed:
            // FS/LS: period in 1ms frames. HS: exponent, period = 2^p μframes
            // while the descriptor already encodes 2^(bInterval-1).
            let ivf = match speed {
                3 => ep_interval.saturating_sub(1) as u32,
                _ => ep_interval.max(1) as u32,
            };
            write_ep_ctx(&ctx, ep_index + 1, 8, 7 /*interrupt IN*/, ivf, 8, deq);
        }
    }
    let ip = hc.input_ctx.phys().0;
    match hc.submit_cmd(ip, 0, (TRB_CONFIG_EP << 10) | (slot as u32) << 24) {
        Some((_, CC_SUCCESS)) => {}
        Some((_, cc)) => {
            crate::dprintln!("[XHCI] config_ep cc={}", cc);
            return false;
        }
        None => return false,
    }

    // Fill device record, queue the first NORMAL TRB, ring the doorbell.
    {
        unsafe { core::ptr::write_bytes(report_buf.as_mut_ptr(), 0, 64) };
        let dev = hc.devices[slot as usize].as_mut().unwrap();
        dev.kind = kind;
        dev.int_ep_addr = ep_addr;
        dev.iface_num = iface_num;
        dev.report_buf = Some(report_buf);
        dev.report_len = report_len;
        dev.int_ring = Some(int_ring);
        dev.layout = parsed_layout;
    }
    // Arm two reports so a keystroke landing right after CONFIG_EP isn't
    // NAK'd while the timer refills.
    hc.refill_int_ring(slot);
    hc.refill_int_ring(slot);

    crate::dprintln!(
        "[XHCI] slot {} port {}: {:?} (ep {:#x}, interval {})",
        slot, port + 1, kind, ep_addr, ep_interval
    );
    true
}

/// Mass-storage attach: SET_CONFIGURATION, bulk rings, CONFIG_ENDPOINT for
/// both bulk pipes, then the SCSI probe (INQUIRY/TUR/READ CAPACITY) in
/// drivers::usb::msc. Mirrors the HID CONFIG_EP construction above.
fn attach_msc(
    hc: &mut Xhci,
    slot: u8,
    port: usize,
    speed: u32,
    iface: u8,
    in_addr: u8,
    in_mps: u16,
    out_addr: u8,
    out_mps: u16,
) -> bool {
    if !hc.ctrl_xfer(slot, 0x00, 0x09, 1, 0, 0, &mut []) {
        crate::dprintln!("[XHCI] slot {}: MSC SET_CONFIGURATION failed", slot);
        return false;
    }
    let in_ring = match Ring::new() {
        Some(r) => r,
        None => return false,
    };
    let out_ring = match Ring::new() {
        Some(r) => r,
        None => return false,
    };
    let in_dci = 2 * (in_addr & 0x0F) as usize + 1;
    let out_dci = 2 * (out_addr & 0x0F) as usize;
    hc.clear_input_ctx();
    {
        let ctx = hc.input_ctx();
        let deq_in = in_ring.deq_with_cycle();
        let deq_out = out_ring.deq_with_cycle();
        let entries = (in_dci.max(out_dci) + 1) as u32;
        unsafe {
            ctx.wr32(ctx.off(0) + 4, 1 | (1 << in_dci) | (1 << out_dci));
            ctx.wr32(ctx.off(1) + 8, (speed << 20) | (entries << 27));
            write_ep_ctx(&ctx, in_dci + 1, in_mps as u32, 6 /* bulk IN */, 0, 8, deq_in);
            write_ep_ctx(&ctx, out_dci + 1, out_mps as u32, 2 /* bulk OUT */, 0, 8, deq_out);
        }
    }
    let ip = hc.input_ctx.phys().0;
    match hc.submit_cmd(ip, 0, (TRB_CONFIG_EP << 10) | (slot as u32) << 24) {
        Some((_, CC_SUCCESS)) => {}
        Some((_, cc)) => {
            crate::dprintln!("[XHCI] slot {}: MSC config_ep cc={} ({})", slot, cc, cc_name(cc));
            return false;
        }
        None => return false,
    }
    // Install the bulk rings on the device BEFORE the SCSI probe: probe's
    // transfers go through `bulk_xfer`, which looks the rings up on the
    // device record. With the rings only stored after a successful probe
    // every probe transfer failed with "bulk no ep" and no MSC device was
    // ever registered.
    if let Some(dev) = hc.devices[slot as usize].as_mut() {
        dev.iface_num = iface;
        dev.bulk_in_ring = Some(in_ring);
        dev.bulk_out_ring = Some(out_ring);
        dev.bulk_in_addr = in_addr;
        dev.bulk_out_addr = out_addr;
        // Persistent bulk staging: one 64 KiB buffer per direction, reused
        // by every transfer (bulk_xfer). 64 KiB is the one-TRB cap, and
        // DmaBuf is page-aligned -- far beyond the 512-byte max bulk MPS
        // any TRB buffer alignment rule could ask for. Allocation failure
        // is not fatal: bulk_xfer falls back to a per-transfer buffer.
        dev.bulk_in_buf = DmaBuf::new(BULK_MAX_TRB_BYTES);
        dev.bulk_out_buf = DmaBuf::new(BULK_MAX_TRB_BYTES);
    }
    let mut params = match super::msc::probe(hc, slot, in_dci as u32, out_dci as u32) {
        Some(p) => p,
        None => {
            crate::dprintln!("[USB-MSC] slot {}: SCSI probe failed", slot);
            // Keep the rings on the record: a timed-out TRB may still hold
            // the controller's dequeue pointer into them, so freeing the
            // DMA now would be a use-after-free. The slot is disabled on
            // disconnect/teardown, which stops the pipes.
            return false;
        }
    };
    let (vid, pid) = {
        let d = hc.devices[slot as usize].as_ref().unwrap();
        (d.vid, d.pid)
    };
    // The BOT reset class request addresses the mass-storage interface:
    // probe() cannot know it, attach_msc does.
    params.iface = iface;
    if let Some(dev) = hc.devices[slot as usize].as_mut() {
        dev.kind = DevKind::MassStorage;
        dev.msc = Some(params);
    }
    crate::dprintln!(
        "[USB-MSC] slot {} port {} vid={:04x} pid={:04x} bulk-in {:#x} bulk-out {:#x} cap={} sectors",
        slot,
        port + 1,
        vid,
        pid,
        in_addr,
        out_addr,
        params.capacity
    );
    true
}

// ponytail: process-context tail of attach (boot init + service_hotplug):
// allocates this device's own evdev node, registers sysfs, stores the minor.
// Never called from the timer tick — input_alloc_node broadcasts (heap +
// SCHEDULER) and sysfs_register_input leaks the devname.
fn finish_attach(hc: &mut Xhci, port: usize) {
    let (slot, kind) = match hc
        .devices
        .iter()
        .enumerate()
        .find_map(|(s, d)| d.as_ref().filter(|d| d.port == port).map(|d| (s, d.kind)))
    {
        Some(v) => v,
        None => return,
    };
    let (name, sys_caps, caps) = match kind {
        DevKind::Keyboard => (
            "dragos-usbkbd",
            crate::fs::sysfs::EVDEV_CAPS_KBD,
            crate::drivers::keyboard::kbd_caps("dragos-usbkbd"),
        ),
        DevKind::Mouse => (
            "dragos-usbmouse",
            crate::fs::sysfs::EVDEV_CAPS_MOUSE,
            crate::drivers::keyboard::mouse_caps("dragos-usbmouse"),
        ),
        DevKind::Tablet => (
            "dragos-usbtablet",
            crate::fs::sysfs::EVDEV_CAPS_MOUSE,
            crate::drivers::keyboard::tablet_caps("dragos-usbtablet", 32767, 32767),
        ),
        DevKind::MassStorage => {
            // Registration deferred to drivers::usb::msc (never take the
            // MSC registry lock under XHCI; see msc::register_pending).
            crate::dprintln!("[USB-MSC] port {}: mass-storage attached (registration deferred)", port + 1);
            return;
        }
        DevKind::Audio => {
            // Registration deferred to drivers::usb::uaudio (sound-core
            // registry lock must never be taken under XHCI).
            crate::dprintln!("[USB-AUDIO] port {}: audio device attached (registration deferred)", port + 1);
            return;
        }
        DevKind::Video => {
            // Registration deferred to drivers::usb::uvc (media registry
            // lock must never be taken under XHCI).
            crate::dprintln!("[USB-UVC] port {}: video device attached (registration deferred)", port + 1);
            return;
        }
        DevKind::Unknown => return,
    };
    let minor = crate::drivers::keyboard::input_alloc_node(caps);
    if let Some(d) = hc.devices[slot].as_mut() {
        d.evdev_minor = minor;
    }
    crate::fs::sysfs::sysfs_register_input(minor, sys_caps);
    crate::dprintln!(
        "[XHCI] port {}: {name} attached as event{minor} (minor {minor})",
        port + 1
    );
}

fn detect_kind(hc: &mut Xhci, slot: u8, iface: u8) -> DevKind {
    // HID descriptor protocol byte requires parsing the HID class desc; the
    // lazy equivalent: issue GET_REPORT-free probe via GET_PROTOCOL.
    let mut proto = [0u8; 1];
    if hc.ctrl_xfer(slot, 0xA1, 0x03, 0, iface as u16, 1, &mut proto) {
        match proto[0] {
            1 => return DevKind::Keyboard,
            2 => return DevKind::Mouse,
            _ => {}
        }
    }
    DevKind::Unknown
}

/// Write an endpoint context at context index `n`.
/// Spec layout: DW0=interval[23:16], DW1=MPS[31:16]|type[5:3],
/// DW2/3=TR dequeue ptr (+DCS bit0), DW4=avg TRB len[31:16].
fn write_ep_ctx(
    ctx: &Ctx,
    n: usize,
    mps: u32,
    ep_type: u32,
    interval: u32,
    avg_trb: u32,
    deq: u64,
) {
    let o = ctx.off(n);
    unsafe {
        ctx.wr32(o + 0, interval << 16);
        ctx.wr32(o + 4, (ep_type << 3) | (mps << 16));
        ctx.wr32(o + 8, ((deq & !0xF) as u32) | (deq & 1) as u32);
        ctx.wr32(o + 12, (deq >> 32) as u32);
        ctx.wr32(o + 16, avg_trb << 16);
    }
}

fn extract_bits(data: &[u8], bit_off: usize, bit_size: usize) -> u32 {
    let mut val: u32 = 0;
    for b in 0..bit_size {
        let bit_index = bit_off + b;
        let byte_index = bit_index / 8;
        let bit_in_byte = bit_index % 8;
        if byte_index < data.len() {
            let bit = (data[byte_index] >> bit_in_byte) & 1;
            val |= (bit as u32) << b;
        }
    }
    val
}

fn sign_extend(val: u32, bit_size: u8) -> i32 {
    if bit_size == 0 || bit_size >= 32 {
        return val as i32;
    }
    let sign_bit = 1u32 << (bit_size - 1);
    if val & sign_bit != 0 {
        (val | !(sign_bit - 1)) as i32
    } else {
        val as i32
    }
}

// ── Report decoding & evdev injection ────────────────────────────────────────

impl UsbDevice {
    /// Copy the delivered report out of DMA and push evdev events (+stdin).
    fn bulk_in_dci(&self) -> Option<u32> {
        if self.bulk_in_addr == 0 {
            None
        } else {
            Some(2 * (self.bulk_in_addr & 0x0F) as u32 + 1)
        }
    }

    fn bulk_out_dci(&self) -> Option<u32> {
        if self.bulk_out_addr == 0 {
            None
        } else {
            Some(2 * (self.bulk_out_addr & 0x0F) as u32)
        }
    }

    fn deliver_report(&mut self) {
        let buf = match self.report_buf.as_ref() {
            Some(b) => b,
            None => return,
        };
        let len = self.report_len.min(buf.len());
        let mut report = [0u8; 64];
        let n = len.min(report.len());
        unsafe { core::ptr::copy_nonoverlapping(buf.as_mut_ptr(), report.as_mut_ptr(), n) };

        if let Some(layout) = self.layout.clone() {
            decode_layout(self, &report[..n], &layout);
            return;
        }

        match self.kind {
            DevKind::Keyboard => decode_keyboard(self, &report[..n]),
            DevKind::Mouse => decode_mouse(self, &report[..n]),
            DevKind::Tablet => decode_tablet(self, &report[..n]),
            DevKind::MassStorage | DevKind::Audio | DevKind::Video | DevKind::Unknown => {}
        }
    }
}

fn decode_layout(dev: &mut UsbDevice, report: &[u8], layout: &ReportLayout) {
    const EV_KEY: u16 = 1;
    const EV_REL: u16 = 2;
    const MOD_LSHIFT: u8 = 1 << 1;
    const MOD_RSHIFT: u8 = 1 << 5;
    const BTN_LEFT: u16 = 0x110;
    const BTN_RIGHT: u16 = 0x111;
    const BTN_MIDDLE: u16 = 0x112;
    const BTN_SIDE: u16 = 0x113;
    const BTN_EXTRA: u16 = 0x114;

    let mut current_mods: u8 = 0;
    let mut current_keys: [u8; 6] = [0; 6];
    let mut key_count = 0;

    let mut buttons: u8 = 0;
    let mut rel_dx: i32 = 0;
    let mut rel_dy: i32 = 0;
    let mut abs_x: Option<i32> = None;
    let mut abs_y: Option<i32> = None;
    let mut abs_x_max: i32 = 32767;
    let mut abs_y_max: i32 = 32767;
    let mut wheel: i32 = 0;

    let mut has_kbd_fields = false;
    let mut has_pointer_fields = false;

    for field in &layout.fields {
        let bit_off = field.bit_off as usize;
        let bit_size = field.bit_size as usize;
        if bit_size == 0 {
            continue;
        }

        match field.usage_page {
            0x07 => {
                // Keyboard / Keypad
                has_kbd_fields = true;
                if field.is_variable && field.bit_size == 1 {
                    // Modifier bit
                    let val = extract_bits(report, bit_off, 1);
                    if (0xE0..=0xE7).contains(&field.usage) {
                        let mod_idx = (field.usage - 0xE0) as u8;
                        if val != 0 {
                            current_mods |= 1 << mod_idx;
                        }
                    }
                } else if !field.is_variable {
                    // Array of keys (e.g. 8-bit usage value)
                    let usage_val = extract_bits(report, bit_off, bit_size) as u8;
                    if usage_val >= 4 && key_count < 6 {
                        current_keys[key_count] = usage_val;
                        key_count += 1;
                    }
                }
            }
            0x09 => {
                // Button page
                has_pointer_fields = true;
                let val = extract_bits(report, bit_off, bit_size.min(1));
                let btn_idx = field.usage.saturating_sub(1);
                if btn_idx < 5 && val != 0 {
                    buttons |= 1 << btn_idx;
                }
            }
            0x01 => {
                // Generic Desktop
                match field.usage {
                    0x30 => {
                        // X
                        has_pointer_fields = true;
                        if field.logical_max > 255 || field.logical_min < -128 {
                            // Absolute X
                            let raw = extract_bits(report, bit_off, bit_size);
                            abs_x = Some(raw as i32);
                            abs_x_max = (field.logical_max - field.logical_min).max(1);
                        } else {
                            // Relative X
                            let raw = extract_bits(report, bit_off, bit_size);
                            rel_dx += sign_extend(raw, field.bit_size);
                        }
                    }
                    0x31 => {
                        // Y
                        has_pointer_fields = true;
                        if field.logical_max > 255 || field.logical_min < -128 {
                            // Absolute Y
                            let raw = extract_bits(report, bit_off, bit_size);
                            abs_y = Some(raw as i32);
                            abs_y_max = (field.logical_max - field.logical_min).max(1);
                        } else {
                            // Relative Y (screen Y down -> invert standard USB HID)
                            let raw = extract_bits(report, bit_off, bit_size);
                            rel_dy -= sign_extend(raw, field.bit_size);
                        }
                    }
                    0x38 => {
                        // Wheel
                        has_pointer_fields = true;
                        let raw = extract_bits(report, bit_off, bit_size);
                        wheel += sign_extend(raw, field.bit_size);
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    // Process keyboard events
    if has_kbd_fields || layout.has_keyboard {
        let modifiers: [(u8, u16); 8] = [
            (1 << 0, 29),  // LCtrl
            (1 << 1, 42),  // LShift
            (1 << 2, 56),  // LAlt
            (1 << 3, 125), // LGUI
            (1 << 4, 97),  // RCtrl
            (1 << 5, 54),  // RShift
            (1 << 6, 100), // RAlt
            (1 << 7, 126), // RGUI
        ];
        for (bit, code) in modifiers.iter() {
            let was = dev.last_mods & bit != 0;
            let now = current_mods & bit != 0;
            if was != now {
                push_event(EV_KEY, *code, now as i32, dev.evdev_minor);
            }
        }
        for k in current_keys.iter() {
            if *k >= 4 && !dev.last_keys.contains(k) {
                press_key(*k, current_mods & (MOD_LSHIFT | MOD_RSHIFT) != 0, dev.evdev_minor);
            }
        }
        for k in dev.last_keys.iter() {
            if *k >= 4 && !current_keys.contains(k) {
                let code = hid_to_linux(*k);
                crate::dprintln!("[kbd-usb] release hid={:#02x} linux_code={} dev={}", *k, code, dev.evdev_minor);
                push_event(EV_KEY, code, 0, dev.evdev_minor);
            }
        }
        dev.last_mods = current_mods;
        dev.last_keys = current_keys;
    }

    // Process pointer events (mouse / tablet)
    if has_pointer_fields || layout.has_pointer {
        // Buttons
        let edges: [(u8, u16); 5] = [
            (1 << 0, BTN_LEFT),
            (1 << 1, BTN_RIGHT),
            (1 << 2, BTN_MIDDLE),
            (1 << 3, BTN_SIDE),
            (1 << 4, BTN_EXTRA),
        ];
        for (bit, code) in edges.iter() {
            let was = dev.last_buttons & bit != 0;
            let now = buttons & bit != 0;
            if was != now {
                push_event(EV_KEY, *code, now as i32, dev.evdev_minor);
            }
        }
        dev.last_buttons = buttons;

        // Motion
        if let (Some(x), Some(y)) = (abs_x, abs_y) {
            const EV_ABS: u16 = 3;
            push_event(EV_ABS, 0 /* ABS_X */, x, dev.evdev_minor);
            push_event(EV_ABS, 1 /* ABS_Y */, y, dev.evdev_minor);

            if dev.last_pos_valid {
                let (sw, sh) = unsafe {
                    crate::graphics::FRAMEBUFFER_INFO
                        .map(|f| (f.width as i32, f.height as i32))
                        .unwrap_or((1280, 800))
                };
                dev.rem_x += (x - dev.last_x as i32) * sw;
                dev.rem_y += (y - dev.last_y as i32) * sh;
                let dx = dev.rem_x.div_euclid(abs_x_max);
                let dy = dev.rem_y.div_euclid(abs_y_max);
                dev.rem_x -= dx * abs_x_max;
                dev.rem_y -= dy * abs_y_max;
                if dx != 0 {
                    push_event(EV_REL, 0, dx, dev.evdev_minor);
                }
                if dy != 0 {
                    push_event(EV_REL, 1, dy, dev.evdev_minor);
                }
            }
            dev.last_x = x as u16;
            dev.last_y = y as u16;
            dev.last_pos_valid = true;
        } else {
            if rel_dx != 0 {
                push_event(EV_REL, 0, rel_dx, dev.evdev_minor);
            }
            if rel_dy != 0 {
                push_event(EV_REL, 1, rel_dy, dev.evdev_minor);
            }
        }

        if wheel != 0 {
            push_event(EV_REL, 8 /* REL_WHEEL */, -wheel, dev.evdev_minor);
        }
    }

    push_syn(dev.evdev_minor);
}


/// EV_SYN/SYN_REPORT terminates an evdev report frame; libevdev withholds
/// events from libinput until it sees one.
fn push_syn(dev: usize) {
    crate::drivers::keyboard::input_push(
        crate::drivers::keyboard::InputEvent {
            time_sec: 0,
            time_usec: 0,
            type_: 0x00,
            code: 0x00,
            value: 0,
        },
        dev,
    );
    // input_push already wakes INPUT_WAIT_QUEUE and PIPE_WAIT_QUEUE.
}

fn push_event(type_: u16, code: u16, value: i32, dev: usize) {
    crate::drivers::keyboard::input_push(
        crate::drivers::keyboard::InputEvent {
            time_sec: 0,
            time_usec: 0,
            type_,
            code,
            value,
        },
        dev,
    );
    // input_push already wakes INPUT_WAIT_QUEUE and PIPE_WAIT_QUEUE.
}

fn push_char(c: char) {
    // Through the line discipline into the active VT's queue, like the PS/2
    // keyboard: echo, canonical editing and signal characters must behave the
    // same whichever keyboard produced the keystroke.
    let action = crate::tty::input_active(c as u8);
    let vt = crate::graphics::vt::active_vt_number();
    // Defer the SCHEDULER-acquiring wakes out of the XHCI lock. We are called
    // from the XHCI poll()/IRQ path with XHCI held; waking (KEYBOARD_WAIT_QUEUE
    // -> SCHEDULER) directly would take SCHEDULER under XHCI, inverting
    // AGENTS.md §1 and deadlocking cross-core. Set the unified input-wake flag
    // instead; keyboard::service_keyboard_wakeups() (idle loop, no locks)
    // drains it and wakes input/pipe/keyboard waiters in the correct order.
    crate::drivers::keyboard::INPUT_WAKE_DIRTY
        .store(true, core::sync::atomic::Ordering::Release);
    crate::tty::dispatch(action, vt);
}fn decode_keyboard(dev: &mut UsbDevice, report: &[u8]) {
    if report.len() < 8 {
        return;
    }
    const EV_KEY: u16 = 1;
    const MOD_LSHIFT: u8 = 1 << 1;
    const MOD_RSHIFT: u8 = 1 << 5;

    let mods = report[0];
    let keys: [u8; 6] = [
        report[2], report[3], report[4], report[5], report[6], report[7],
    ];
    // HID modifier bits → Linux keycodes
    // (LCtrl=29, LShift=42, LAlt=56, LGUI=125, RCtrl=97, RShift=54, RAlt=100, RGUI=126).
    let modifiers: [(u8, u16); 8] = [
        (1 << 0, 29),
        (1 << 1, 42),
        (1 << 2, 56),
        (1 << 3, 125),
        (1 << 4, 97),
        (1 << 5, 54),
        (1 << 6, 100),
        (1 << 7, 126),
    ];
    for (bit, code) in modifiers.iter() {
        let was = dev.last_mods & bit != 0;
        let now = mods & bit != 0;
        if was != now {
            push_event(EV_KEY, *code, now as i32, dev.evdev_minor);
        }
    }

    // Key edges.
    for k in keys.iter() {
        if *k >= 4 && !dev.last_keys.contains(k) {
            press_key(*k, mods & (MOD_LSHIFT | MOD_RSHIFT) != 0, dev.evdev_minor);
        }
    }
    for k in dev.last_keys.iter() {
        if *k >= 4 && !keys.contains(k) {
            let code = hid_to_linux(*k);
            crate::dprintln!("[kbd-usb] release hid={:#02x} linux_code={} dev={}", *k, code, dev.evdev_minor);
            push_event(EV_KEY, code, 0, dev.evdev_minor);
        }
    }

    dev.last_mods = mods;
    dev.last_keys = keys;
    push_syn(dev.evdev_minor);
}

/// QEMU usb-tablet (absolute HID pointer): [btn][X lo][X hi][Y lo][Y hi][wheel].
/// Converted to relative evdev deltas so consumers see uniform events.
fn decode_tablet(dev: &mut UsbDevice, report: &[u8]) {
    if report.len() < 5 {
        return;
    }
    const EV_KEY: u16 = 1;
    const EV_REL: u16 = 2;
    const BTN_LEFT: u16 = 0x110;
    const BTN_RIGHT: u16 = 0x111;
    const BTN_MIDDLE: u16 = 0x112;

    let buttons = report[0] & 0x07;
    let x = ((report[2] as u16) << 8) | report[1] as u16;
    let y = ((report[4] as u16) << 8) | report[3] as u16;
    let wheel = if report.len() > 5 { report[5] as i8 } else { 0 };

    // Button edges only.
    let edges: [(u8, u16); 3] = [(1, BTN_LEFT), (2, BTN_RIGHT), (4, BTN_MIDDLE)];
    for (bit, code) in edges.iter() {
        let was = dev.last_buttons & bit != 0;
        let now = buttons & bit != 0;
        if was != now {
            push_event(EV_KEY, *code, now as i32, dev.evdev_minor);
        }
    }

    const EV_ABS: u16 = 3;
    push_event(EV_ABS, 0 /* ABS_X */, x as i32, dev.evdev_minor);
    push_event(EV_ABS, 1 /* ABS_Y */, y as i32, dev.evdev_minor);

    if dev.last_pos_valid {
        // ponytail: tablet reports absolute 0..32767 HID units (Y down, like screen);
        // scale to screen px via boot fb size, keeping remainders so slow moves aren't lost.
        let (sw, sh) = unsafe {
            crate::graphics::FRAMEBUFFER_INFO
                .map(|f| (f.width as i32, f.height as i32))
                .unwrap_or((1280, 800))
        };
        const HID_MAX: i32 = 32767;
        dev.rem_x += (x as i32 - dev.last_x as i32) * sw;
        dev.rem_y += (y as i32 - dev.last_y as i32) * sh;
        let dx = dev.rem_x.div_euclid(HID_MAX);
        let dy = dev.rem_y.div_euclid(HID_MAX);
        dev.rem_x -= dx * HID_MAX;
        dev.rem_y -= dy * HID_MAX;
        if dx != 0 {
            push_event(EV_REL, 0, dx, dev.evdev_minor);
        }
        if dy != 0 {
            push_event(EV_REL, 1, dy, dev.evdev_minor);
        }
    }
    if wheel != 0 {
        push_event(EV_REL, 8 /* REL_WHEEL */, -(wheel as i32), dev.evdev_minor);
    }
    dev.last_x = x;
    dev.last_y = y;
    dev.last_pos_valid = true;
    dev.last_buttons = buttons;
    push_syn(dev.evdev_minor);
}

fn decode_mouse(dev: &mut UsbDevice, report: &[u8]) {
    if report.is_empty() {
        return;
    }
    const EV_KEY: u16 = 1;
    const EV_REL: u16 = 2;
    let buttons = report[0] & 0x07;
    let dx = if report.len() > 1 { report[1] as i8 as i32 } else { 0 };
    let dy = if report.len() > 2 { -(report[2] as i8 as i32) } else { 0 }; // screen Y down

    let edges: [(u8, u16); 3] = [(1, 0x110), (2, 0x111), (4, 0x112)];
    for (bit, code) in edges.iter() {
        let was = dev.last_buttons & bit != 0;
        let now = buttons & bit != 0;
        if was != now {
            push_event(EV_KEY, *code, now as i32, dev.evdev_minor);
        }
    }
    if dx != 0 { push_event(EV_REL, 0, dx, dev.evdev_minor); }
    if dy != 0 { push_event(EV_REL, 1, dy, dev.evdev_minor); }
    dev.last_buttons = buttons;
    push_syn(dev.evdev_minor);
}

/// Translate a HID usage ID to a printable char and inject into stdin +
/// evdev press event.
fn press_key(hid: u8, shift: bool, dev: usize) {
    let linux_code = hid_to_linux(hid);
    crate::dprintln!("[kbd-usb] press hid={:#02x} linux_code={} dev={}", hid, linux_code, dev);
    push_event(1, linux_code, 1, dev);
    // ponytail: console shell reads STDIN_BUFFER, foot reads its own pty —
    // separate consumers, so feeding both is correct, not a double-inject.
    // (PS/2 fed the console the same way before i8042=off.)
    if let Some(c) = hid_to_char(hid, shift) {
        push_char(c);
    }
}

fn hid_to_linux(hid: u8) -> u16 {
    // Letters a-z: HID usages run alphabetically (0x04=a..0x1D=z) but
    // Linux keycodes run by keyboard row (Q=16..P=25, A=30..L=38,
    // Z=44..M=50), so a sequential map reports the wrong key (e.g. T
    // as N). Fixed positional table instead.
    const LETTERS: [u16; 26] = [
        30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, 50, // a-m
        49, 24, 25, 16, 19, 31, 20, 22, 47, 17, 45, 21, 44, // n-z
    ];
    if (0x04..=0x1D).contains(&hid) {
        return LETTERS[(hid - 0x04) as usize];
    }
    // Digits 1..9,0: HID 0x1E..=0x27 → KEY_1(2)..KEY_0(11)
    if (0x1E..=0x27).contains(&hid) {
        return 2 + (hid - 0x1E) as u16;
    }
    // Function keys F1..F10: HID 0x3A..=0x43 → KEY_F1(59)..KEY_F10(68)
    if (0x3A..=0x43).contains(&hid) {
        return 59 + (hid - 0x3A) as u16;
    }
    // Function keys F13..F24: HID 0x68..=0x73 → KEY_F13(183)..KEY_F24(194)
    if (0x68..=0x73).contains(&hid) {
        return 183 + (hid - 0x68) as u16;
    }
    // Keypad digits 1..9: HID 0x59..=0x61 → KEY_KP1(79), KEY_KP2(80), KEY_KP3(81),
    // KEY_KP4(75), KEY_KP5(76), KEY_KP6(77), KEY_KP7(71), KEY_KP8(72), KEY_KP9(73)
    const KP_DIGITS: [u16; 9] = [79, 80, 81, 75, 76, 77, 71, 72, 73];
    if (0x59..=0x61).contains(&hid) {
        return KP_DIGITS[(hid - 0x59) as usize];
    }

    match hid {
        0x28 => 28,  // KEY_ENTER
        0x29 => 1,   // KEY_ESC
        0x2A => 14,  // KEY_BACKSPACE
        0x2B => 15,  // KEY_TAB
        0x2C => 57,  // KEY_SPACE
        0x2D => 12,  // KEY_MINUS
        0x2E => 13,  // KEY_EQUAL
        0x2F => 26,  // KEY_LEFTBRACE '['
        0x30 => 27,  // KEY_RIGHTBRACE ']'
        0x31 => 43,  // KEY_BACKSLASH '\'
        0x32 => 86,  // KEY_102ND (Non-US # and ~)
        0x33 => 39,  // KEY_SEMICOLON ';'
        0x34 => 40,  // KEY_APOSTROPHE '\''
        0x35 => 41,  // KEY_GRAVE '`'
        0x36 => 51,  // KEY_COMMA ','
        0x37 => 52,  // KEY_DOT '.'
        0x38 => 53,  // KEY_SLASH '/'
        0x39 => 58,  // KEY_CAPSLOCK

        0x44 => 87,  // KEY_F11
        0x45 => 88,  // KEY_F12

        0x46 => 99,  // KEY_SYSRQ (PrintScreen)
        0x47 => 70,  // KEY_SCROLLLOCK
        0x48 => 119, // KEY_PAUSE
        0x49 => 110, // KEY_INSERT
        0x4A => 102, // KEY_HOME
        0x4B => 104, // KEY_PAGEUP
        0x4C => 111, // KEY_DELETE
        0x4D => 107, // KEY_END
        0x4E => 109, // KEY_PAGEDOWN
        0x4F => 106, // KEY_RIGHT
        0x50 => 105, // KEY_LEFT
        0x51 => 108, // KEY_DOWN
        0x52 => 103, // KEY_UP

        0x53 => 69,  // KEY_NUMLOCK
        0x54 => 98,  // KEY_KPSLASH '/'
        0x55 => 55,  // KEY_KPASTERISK '*'
        0x56 => 74,  // KEY_KPMINUS '-'
        0x57 => 78,  // KEY_KPPLUS '+'
        0x58 => 96,  // KEY_KPENTER
        0x62 => 82,  // KEY_KP0
        0x63 => 83,  // KEY_KPDOT '.'
        0x64 => 86,  // KEY_102ND (Non-US \ and |)
        0x65 => 127, // KEY_COMPOSE (Application / Menu)
        0x66 => 116, // KEY_POWER
        0x67 => 117, // KEY_KPEQUAL '='

        // Modifiers (when reported as individual keys)
        0xE0 => 29,  // KEY_LEFTCTRL
        0xE1 => 42,  // KEY_LEFTSHIFT
        0xE2 => 56,  // KEY_LEFTALT
        0xE3 => 125, // KEY_LEFTMETA
        0xE4 => 97,  // KEY_RIGHTCTRL
        0xE5 => 54,  // KEY_RIGHTSHIFT
        0xE6 => 100, // KEY_RIGHTALT
        0xE7 => 126, // KEY_RIGHTMETA

        _ => {
            crate::dprintln!("[kbd-usb] unmapped hid={:#02x}", hid);
            0
        }
    }
}

fn hid_to_char(hid: u8, shift: bool) -> Option<char> {
    const UNSHIFTED: &[u8] = b"abcdefghijklmnopqrstuvwxyz1234567890";
    const SHIFTED: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ!@#$%^&*()";
    let idx = match hid {
        0x04..=0x1D => (hid - 0x04) as usize,
        0x1E..=0x27 => 26 + (hid - 0x1E) as usize,
        _ => return match (hid, shift) {
            (0x2C, _) => Some(' '),
            (0x28, _) => Some('\n'),
            (0x2A, _) => Some('\u{8}'),
            (0x2B, _) => Some('\t'),
            (0x2D, false) => Some('-'),
            (0x2D, true) => Some('_'),
            (0x2E, false) => Some('='),
            (0x2E, true) => Some('+'),
            (0x2F, false) => Some('['),
            (0x2F, true) => Some('{'),
            (0x30, false) => Some(']'),
            (0x30, true) => Some('}'),
            (0x31, false) => Some('\\'),
            (0x31, true) => Some('|'),
            (0x33, false) => Some(';'),
            (0x33, true) => Some(':'),
            (0x34, false) => Some('\''),
            (0x34, true) => Some('"'),
            (0x35, false) => Some('`'),
            (0x35, true) => Some('~'),
            (0x36, false) => Some(','),
            (0x36, true) => Some('<'),
            (0x37, false) => Some('.'),
            (0x37, true) => Some('>'),
            (0x38, false) => Some('/'),
            (0x38, true) => Some('?'),
            (0x54, _) => Some('/'),
            (0x55, _) => Some('*'),
            (0x56, _) => Some('-'),
            (0x57, _) => Some('+'),
            (0x58, _) => Some('\n'),
            (0x59..=0x61, _) => Some((b'1' + (hid - 0x59)) as char),
            (0x62, _) => Some('0'),
            (0x63, _) => Some('.'),
            _ => None,
        },
    };
    let table = if shift { SHIFTED } else { UNSHIFTED };
    table.get(idx).map(|&b| b as char)
}

// ── Timer-tick polling hook & MSI-X handler ─────────────────────────────────

/// MSI-X interrupt handler for xHCI event ring.
pub fn handle_interrupt() {
    if !present() {
        return;
    }
    let mut guard = XHCI.lock();
    if let Some(hc) = guard.as_mut() {
        hc.drain_events();
        // Refill isoc OUT from completions while we are here: at high-speed
        // microframe cadence the 1 ms idle-loop pass would be too coarse.
        // IRQ-safe: only DMA memory, pre-sized queues and MMIO doorbells.
        hc.service_isoc_out();
        // Ack pending interrupt in IMAN
        let ir = hc.rt_base + RT_IR0;
        let iman = hc.rd(ir + IR_IMAN);
        hc.wr32(ir + IR_IMAN, iman | 1); // write 1 to IP clears it
    }
}

/// Drain pending USB reports and service hot-plug events. Called from the
/// LAPIC timer path (~every tick).
pub fn poll() {
    if !present() {
        return;
    }
    // try_lock: called from idle-loop service (and formerly the tick
    // handler); a busy controller lock defers to the next service pass
    // instead of wedging the caller in a cli spin.
    let Some(mut guard) = XHCI.try_lock() else { return; };
    if let Some(hc) = guard.as_mut() {
        hc.drain_events();
        // Feed isoc OUT packets from the ALSA ring (no-op unless a USB
        // audio stream is running). Only DMA memory and atomics here.
        hc.service_isoc_out();
        hc.scan_hotplug();
    }
}

impl Xhci {
    /// Timer-tick hook: acknowledge PORTSC change bits and defer everything
    /// else. Runs with IF=0 — no MMIO beyond the ack, no alloc, no locks
    /// beyond XHCI itself (already held by poll), no broadcast.
    fn scan_hotplug(&mut self) {
        for port in 0..self.max_ports {
            let sc = self.portsc(port);
            if sc & PSC_CSC == 0 {
                continue;
            }
            self.portsc_set(port, PSC_CSC | PSC_PEC, 0);
            HOTPLUG_DIRTY.store(true, Ordering::Release);
        }
    }
}

/// Reconcile ports vs devices after a deferred hotplug event. Process context
/// only (called from cpu_idle_loop with no locks held): enumerate + attach new
/// devices, tear down + free removed ones.
pub fn service_hotplug() {
    if !HOTPLUG_DIRTY.swap(false, Ordering::AcqRel) {
        return;
    }
    if !present() {
        return;
    }
    let mut guard = XHCI.lock();
    let hc = match guard.as_mut() {
        Some(h) => h,
        None => return,
    };
    // Slots torn down by this pass: their MSC registry entries are
    // tombstoned after the XHCI guard is dropped (lock order MSC -> XHCI).
    let mut removed_slots: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
    // Bulk staging buffers of those slots, freed after the guard is dropped
    // (FRAME_ALLOCATOR is never taken under XHCI).
    let mut removed_dma: alloc::vec::Vec<DmaBuf> = alloc::vec::Vec::new();
    for port in 0..hc.max_ports {
        let connected = hc.portsc(port) & PSC_CCS != 0;
        let slot = hc
            .devices
            .iter()
            .position(|d| d.as_ref().map(|d| d.port == port).unwrap_or(false));
        match (connected, slot) {
            (false, Some(s)) => {
                crate::dprintln!("[XHCI] port {}: disconnected (slot {})", port + 1, s);
                // Quiesce isochronous submission and disable the slot BEFORE
                // dropping the device: its transfer rings are the
                // controller's dequeue targets while the endpoints run.
                if let Some(d) = hc.devices[s].as_mut() {
                    if let Some(st) = d.isoc_out.as_mut() {
                        st.started = false;
                    }
                    if let Some(st) = d.isoc_in.as_mut() {
                        st.started = false;
                    }
                }
                removed_slots.push(s as u8);
                let disabled = hc
                    .submit_cmd(0, 0, (TRB_DISABLE_SLOT << 10) | (s as u32) << 24)
                    .map(|(_, cc)| cc == CC_SUCCESS)
                    .unwrap_or(false);
                if let Some(d) = hc.devices[s].take() {
                    if d.evdev_minor != usize::MAX {
                        crate::drivers::keyboard::input_free_node(d.evdev_minor);
                        crate::fs::sysfs::sysfs_unregister(13, 64 + d.evdev_minor as u32);
                    }
                    // Only a confirmed slot disable proves the controller
                    // can no longer read these staging buffers. On a failed
                    // disable they are dropped (leaked) like the rings.
                    if disabled {
                        if let Some(b) = d.bulk_in_buf {
                            removed_dma.push(b);
                        }
                        if let Some(b) = d.bulk_out_buf {
                            removed_dma.push(b);
                        }
                    }
                }
                unsafe {
                    core::ptr::write_volatile(
                        (hc.dcbaa.as_mut_ptr() as *mut u64).add(s),
                        0,
                    );
                }
            }
            (true, None) => {
                crate::dprintln!("[XHCI] port {}: connect detected", port + 1);
                if enumerate_port(&mut *hc, port) {
                    finish_attach(&mut *hc, port);
                    crate::dprintln!("[XHCI] port {}: device online", port + 1);
                }
            }
            _ => {}
        }
    }
    drop(guard);
    for b in removed_dma {
        release_dma(b);
    }
    if !removed_slots.is_empty() {
        let (xfers, timeouts, max_spin) = bulk_stats();
        crate::dprintln!(
            "[XHCI] bulk diag: xfers={} timeouts={} max_spin={} isoc_reconfigures={} isoc_reconfigure_fails={}",
            xfers,
            timeouts,
            max_spin,
            ISOC_RECONFIGURES.load(Ordering::Relaxed),
            ISOC_RECONFIGURE_FAILS.load(Ordering::Relaxed)
        );
    }
    for s in removed_slots {
        crate::drivers::usb::msc::unregister_slot(s);
    }
    crate::drivers::usb::msc::register_pending_from_xhci();
    crate::drivers::usb::uaudio::register_pending_from_xhci();
    crate::drivers::usb::uvc::register_pending_from_xhci();
}

/// Return a bulk staging buffer's frames to the buddy allocator.
///
/// `DmaBuf` deliberately has no `Drop` (`drivers/virtio/mod.rs:83-85`): most
/// DMA memory here lives for the whole boot. A bulk staging buffer is
/// per-device and the device can unplug, so its owner frees it explicitly.
/// Only `DmaBuf::new` results may be freed -- `new_aligned` rounds its
/// physical base and loses the raw allocation start -- and only once the
/// controller provably no longer owns the buffer: `service_hotplug` confirms
/// the slot disable before queueing it here.
///
/// Lock order: called with no lock held; takes only `FRAME_ALLOCATOR`.
fn release_dma(b: DmaBuf) {
    let pages = b.len() / shared::memory::address::PAGE_SIZE as usize;
    crate::memory::FRAME_ALLOCATOR
        .lock()
        .dealloc_pages(b.phys(), pages);
}

