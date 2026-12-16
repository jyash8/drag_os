//! Intel Ethernet Controller I225 (IGC) NIC driver -- **compile-only**.
//!
//! Status: written for DragOS, **never compiled against the kernel and
//! never run on hardware or an emulator** (the pinned QEMU has no IGC
//! model). The only check performed on this file is a `rustfmt` parse.
//! Treat every register sequence below as best-effort.
//!
//! Clean-room in the sense that this is original Rust written for this
//! kernel; register offsets and bit meanings were cross-checked against
//! Intel's public I225 register definitions (as reflected in the
//! upstream `igc` register headers), not copied from any driver.
//!
//! Interface shape follows the sibling Intel PRO/1000 driver
//! (`crates/drivers-net/src/e1000.rs`) and the working virtio-net driver
//! (`crates/kernel/src/drivers/virtio/net.rs`): [`init`], [`poll_rx`],
//! [`with_rx_buf`], [`repost_rx`], [`send`], [`mac`], [`present`],
//! [`ack_irq`]. The kernel's net stack dispatches to this driver with the
//! same poller surface through its `crate::drivers::igc` re-export.
//!
//! What is implemented (best-effort):
//! - PCI ids 8086:15F3 (I225-V), 8086:125C (I225-LM), 8086:3100 (I225-IT).
//! - BAR0 MMIO mapping through `PciAddr::map_bar` (the I225 register
//!   file spans past 0x12000 because the NVM read register lives there).
//! - Global MAC reset (CTRL.RST), bounded NVM auto-read wait, MAC from
//!   RAL0/RAH0 with an EERD far-fallback.
//! - Legacy 16-byte RX/TX descriptor rings, DD/EOP/error validation,
//!   multi-descriptor frame discard, FCS stripping via RCTL.SECRC.
//! - INTx capture from PCI config 0x3C and an RX-only interrupt mask.
//!
//! What is deliberately NOT implemented (see
//! `artifacts/igc/DESIGN.md`):
//! - PHY/link management (MDIC, auto-negotiation), so link state is
//!   whatever the firmware left; the poll path does not depend on it.
//! - NVM checksum validation, flash updates, MAC override registers.
//! - MSI-X, RSS/multi-queue, flow control, VLAN, jumbo frames,
//!   checksum offload, TCP segmentation.
//! - Advanced descriptors / SRRCTL (legacy descriptors are used).
//!
//! Locking (AGENTS.md §1): `NET_DEVICE` is a leaf spinlock, never taken
//! while holding SCHEDULER/CPUS/wait queues and never nested in itself.
//! The IRQ acknowledgement path ([`ack_irq`]) is lock-free: it only does
//! a 32-bit volatile MMIO read of ICR from an address published once at
//! probe (`MMIO_BASE`), which is safe in interrupt context.

use alloc::vec::Vec;
use core::sync::atomic::{fence, AtomicBool, AtomicU64, Ordering};

use kernel_hal::SpinLock;

use crate::dma::DmaBuf;
use crate::{PciAddr, busy_wait_ms, publish_irq_gsi};

// -- PCI ids ----------------------------------------------------------------

pub const INTEL_VENDOR_ID: u16 = 0x8086;
/// I225-V (the 2.5 GbE copper part most consumer boards ship).
pub const IGC_DEV_I225_V: u16 = 0x15F3;
/// I225-LM.
pub const IGC_DEV_I225_LM: u16 = 0x125C;
/// I225-IT.
pub const IGC_DEV_I225_IT: u16 = 0x3100;

/// One PCI vendor/device pair this driver binds.
#[derive(Clone, Copy)]
pub struct IgcPciId {
    pub vendor: u16,
    pub device: u16,
}

const IGC_PCI_IDS: [IgcPciId; 3] = [
    IgcPciId {
        vendor: INTEL_VENDOR_ID,
        device: IGC_DEV_I225_V,
    },
    IgcPciId {
        vendor: INTEL_VENDOR_ID,
        device: IGC_DEV_I225_LM,
    },
    IgcPciId {
        vendor: INTEL_VENDOR_ID,
        device: IGC_DEV_I225_IT,
    },
];

/// PCI ids this driver binds. The caller also gates on PCI class 0x02
/// (network) so a same-id non-NIC function can never match.
pub fn is_nic(vendor: u16, device: u16) -> bool {
    IGC_PCI_IDS
        .iter()
        .any(|id| id.vendor == vendor && id.device == device)
}

// -- Register offsets (I225 register file; BAR0 MMIO) -----------------------
//
// The I225 is igb-derived but renumbers most of the ring registers
// (queues live at 0x0C000/0x0E000 rather than the 8254x addresses) and
// moves the interrupt cause/mask block to 0x1500 and the NVM read
// register to 0x12014. Offsets below are 32-bit register indices.

const REG_CTRL: u32 = 0x00000;
const REG_STATUS: u32 = 0x00008;
const REG_EECD: u32 = 0x00010;
const REG_CTRL_EXT: u32 = 0x00018;
const REG_RCTL: u32 = 0x00100;
const REG_TCTL: u32 = 0x00400;
const REG_RXPBS: u32 = 0x02404;
const REG_TXPBS: u32 = 0x03404;
const REG_RFCTL: u32 = 0x05008;
const REG_MTA: u32 = 0x05200;
const REG_RAL0: u32 = 0x05400;
const REG_RAH0: u32 = 0x05404;
const REG_ICR: u32 = 0x01500;
const REG_IMS: u32 = 0x01508;
const REG_IMC: u32 = 0x0150C;
const REG_EERD: u32 = 0x12014;
const REG_RDBAL: u32 = 0x0C000;
const REG_RDBAH: u32 = 0x0C004;
const REG_RDLEN: u32 = 0x0C008;
const REG_RDH: u32 = 0x0C010;
const REG_RDT: u32 = 0x0C018;
const REG_RXDCTL: u32 = 0x0C028;
const REG_TDBAL: u32 = 0x0E000;
const REG_TDBAH: u32 = 0x0E004;
const REG_TDLEN: u32 = 0x0E008;
const REG_TDH: u32 = 0x0E010;
const REG_TDT: u32 = 0x0E018;
const REG_TXDCTL: u32 = 0x0E028;

/// Smallest BAR0 that covers every register this driver touches (the
/// NVM read register at 0x12014 is the highest). A real I225 exposes a
/// 1 MiB BAR0; a smaller mapping means the device tree is wrong.
const MIN_BAR_LEN: usize = REG_EERD as usize + 4;

// CTRL bits.
const CTRL_GIO_MASTER_DISABLE: u32 = 0x0000_0004;
const CTRL_SLU: u32 = 0x0000_0040;
const CTRL_RST: u32 = 0x0400_0000;
const CTRL_VME: u32 = 0x4000_0000;
// CTRL_EXT bits.
const CTRL_EXT_DRV_LOAD: u32 = 0x1000_0000;
// STATUS bits.
const STATUS_LU: u32 = 0x0000_0002;
const STATUS_GIO_MASTER_ENABLE: u32 = 0x0008_0000;
// EECD bits: NVM auto-read into the receive address registers finished.
const EECD_AUTO_RD: u32 = 0x0000_0200;
// RCTL bits.
const RCTL_EN: u32 = 0x0000_0002;
const RCTL_MPE: u32 = 0x0000_0010;
const RCTL_LPE: u32 = 0x0000_0020;
const RCTL_BAM: u32 = 0x0000_8000;
const RCTL_SECRC: u32 = 0x0400_0000;
// TCTL bits: enable, pad short packets, retransmit on late collision,
// collision threshold 15 and distance 63 (half-duplex defaults).
const TCTL_EN: u32 = 0x0000_0002;
const TCTL_PSP: u32 = 0x0000_0008;
const TCTL_CT: u32 = 15 << 4;
const TCTL_COLD: u32 = 63 << 12;
const TCTL_RTLC: u32 = 0x0100_0000;
// RXDCTL/TXDCTL: prefetch/host/write-back watermarks plus queue enable.
const RXDCTL_QUEUE_ENABLE: u32 = 0x0200_0000;
const RXDCTL_PTHRESH: u32 = 8;
const RXDCTL_HTHRESH: u32 = 8;
const RXDCTL_WTHRESH: u32 = 4;
const TXDCTL_QUEUE_ENABLE: u32 = 0x0200_0000;
const TXDCTL_PTHRESH: u32 = 8;
const TXDCTL_HTHRESH: u32 = 1;
const TXDCTL_WTHRESH: u32 = 16;
// ICR/IMS bits.
const ICR_LSC: u32 = 1 << 2;
const ICR_RXDMT0: u32 = 1 << 4;
const ICR_RXO: u32 = 1 << 6;
const ICR_RXT0: u32 = 1 << 7;
// EERD bits (I225 NVM read: start at bit 0, done at bit 1, word address
// at bit 2, data at bit 16).
const EERD_START: u32 = 1 << 0;
const EERD_DONE: u32 = 1 << 1;
const EERD_ADDR_SHIFT: u32 = 2;
const EERD_DATA_SHIFT: u32 = 16;
// RAH0 bit 31: receive address valid.
const RAH0_AV: u32 = 0x8000_0000;
// RFCTL: IPv6 extension-header filter disable (I225 errata).
const RFCTL_IPV6_EX_DIS: u32 = 0x0001_0000;
// Packet buffer split defaults from the I225 software manual: 34 KiB
// express RX + 2 KiB BMC-to-OS RX; 20 KiB TX queue 0 + 4 KiB OS-to-BMC.
const RXPBS_DEFAULT: u32 = 34 | (2 << 6);
const TXPBS_DEFAULT: u32 = 20 | (4 << 24);

// Descriptor status/command bits (legacy 16-byte format).
const RXD_STAT_DD: u8 = 1 << 0;
const RXD_STAT_EOP: u8 = 1 << 1;
const TXD_CMD_EOP: u8 = 1 << 0;
const TXD_CMD_IFCS: u8 = 1 << 1;
const TXD_CMD_RS: u8 = 1 << 3;
const TXD_STAT_DD: u8 = 1 << 0;

const RX_DESC_COUNT: usize = 32;
const TX_DESC_COUNT: usize = 8;
const RX_BUF_SIZE: usize = 2048;
const TX_BUF_SIZE: usize = 2048;

// The I225 requires ring lengths that are multiples of 8 descriptors
// and RDLEN/TDLEN multiples of 128 bytes; both rings satisfy that.
const _: () = assert!(RX_DESC_COUNT % 8 == 0);
const _: () = assert!(TX_DESC_COUNT % 8 == 0);
const _: () = assert!(RX_DESC_COUNT * 16 % 128 == 0);
const _: () = assert!(TX_DESC_COUNT * 16 % 128 == 0);

// -- MMIO -------------------------------------------------------------------

/// 32-bit MMIO window on BAR0. Constructed only from
/// `PciAddr::map_bar`, which is what makes the safe accessors below
/// sound: the address is a live device mapping for the kernel's lifetime.
#[derive(Clone, Copy)]
struct Regs {
    base: u64,
}

impl Regs {
    #[inline]
    fn read(&self, reg: u32) -> u32 {
        // SAFETY: `base` is the mapped BAR0 (see struct contract), every
        // `reg` is a 4-byte-aligned constant inside the BAR, and the IGC
        // MMIO region only accepts 4-byte accesses.
        unsafe { core::ptr::read_volatile((self.base + u64::from(reg)) as *const u32) }
    }

    #[inline]
    fn write(&self, reg: u32, value: u32) {
        // SAFETY: same contract as `read`.
        unsafe {
            core::ptr::write_volatile((self.base + u64::from(reg)) as *mut u32, value);
        }
    }
}

// -- Legacy descriptor layout (16 bytes each) --------------------------------
//
// The I225 accepts the legacy descriptor formats (the advanced-descriptor
// bit is documented as "desc extension (0 = legacy)"); using them keeps
// this driver's ring code identical in shape to the e1000 sibling.

#[allow(dead_code)] // some fields are hardware-written; kept for exact layout
#[repr(C)]
#[derive(Clone, Copy)]
struct RxDesc {
    buffer_addr: u64,
    length: u16,
    checksum: u16,
    status: u8,
    errors: u8,
    vlan: u16,
}

#[allow(dead_code)]
#[repr(C)]
#[derive(Clone, Copy)]
struct TxDesc {
    buffer_addr: u64,
    length: u16,
    cso: u8,
    cmd: u8,
    status: u8,
    css: u8,
    special: u16,
}

const _: () = assert!(core::mem::size_of::<RxDesc>() == 16);
const _: () = assert!(core::mem::size_of::<TxDesc>() == 16);

// Descriptor helpers. All are bounded by the ring constants above; the
// descriptor memory is DMA (device reads/writes it), hence volatile.

fn rx_desc_ptr(ring: &DmaBuf, i: usize) -> *mut RxDesc {
    debug_assert!(i < RX_DESC_COUNT);
    // SAFETY: `ring` holds at least RX_DESC_COUNT descriptors and
    // i < RX_DESC_COUNT, so the offset stays inside the allocation.
    unsafe { (ring.as_mut_ptr() as *mut RxDesc).add(i) }
}

fn rx_desc_arm(ring: &DmaBuf, i: usize, addr: u64) {
    let d = rx_desc_ptr(ring, i);
    // SAFETY: `d` is descriptor i inside the DMA ring; volatile writes
    // because the device reads these words through DMA, and status is
    // cleared so a stale DD can never be observed after re-arming.
    unsafe {
        core::ptr::write_volatile(core::ptr::addr_of_mut!((*d).buffer_addr), addr);
        core::ptr::write_volatile(core::ptr::addr_of_mut!((*d).status), 0);
        core::ptr::write_volatile(core::ptr::addr_of_mut!((*d).errors), 0);
    }
}

/// `(status, errors, length)` of descriptor `i`; `length` is only
/// meaningful when the DD status bit is set.
fn rx_desc_read(ring: &DmaBuf, i: usize) -> (u8, u8, u16) {
    let d = rx_desc_ptr(ring, i) as *const RxDesc;
    // SAFETY: bounded descriptor as above; volatile reads observe the
    // device-written DMA state (status is written last by the device).
    unsafe {
        let status = core::ptr::read_volatile(core::ptr::addr_of!((*d).status));
        let errors = core::ptr::read_volatile(core::ptr::addr_of!((*d).errors));
        let length = core::ptr::read_volatile(core::ptr::addr_of!((*d).length));
        (status, errors, length)
    }
}

fn tx_desc_ptr(ring: &DmaBuf, i: usize) -> *mut TxDesc {
    debug_assert!(i < TX_DESC_COUNT);
    // SAFETY: `ring` holds at least TX_DESC_COUNT descriptors and
    // i < TX_DESC_COUNT, so the offset stays inside the allocation.
    unsafe { (ring.as_mut_ptr() as *mut TxDesc).add(i) }
}

fn tx_desc_fill(ring: &DmaBuf, i: usize, addr: u64, len: u16) {
    let d = tx_desc_ptr(ring, i);
    // SAFETY: descriptor i inside the DMA ring; volatile writes because
    // the device reads the descriptor through DMA. RS asks for the DD
    // write-back that `reap_tx` polls.
    unsafe {
        core::ptr::write_volatile(core::ptr::addr_of_mut!((*d).buffer_addr), addr);
        core::ptr::write_volatile(core::ptr::addr_of_mut!((*d).length), len);
        core::ptr::write_volatile(core::ptr::addr_of_mut!((*d).cso), 0);
        core::ptr::write_volatile(
            core::ptr::addr_of_mut!((*d).cmd),
            TXD_CMD_EOP | TXD_CMD_IFCS | TXD_CMD_RS,
        );
        core::ptr::write_volatile(core::ptr::addr_of_mut!((*d).status), 0);
        core::ptr::write_volatile(core::ptr::addr_of_mut!((*d).css), 0);
        core::ptr::write_volatile(core::ptr::addr_of_mut!((*d).special), 0);
    }
}

fn tx_desc_status(ring: &DmaBuf, i: usize) -> u8 {
    let d = tx_desc_ptr(ring, i) as *const TxDesc;
    // SAFETY: bounded descriptor; volatile read of the device-written DD.
    unsafe { core::ptr::read_volatile(core::ptr::addr_of!((*d).status)) }
}

fn tx_desc_clear(ring: &DmaBuf, i: usize) {
    let d = tx_desc_ptr(ring, i);
    // SAFETY: bounded descriptor; clear DD before the next fill.
    unsafe { core::ptr::write_volatile(core::ptr::addr_of_mut!((*d).status), 0) }
}

// -- Device -----------------------------------------------------------------

struct IgcDevice {
    regs: Regs,
    mac: [u8; 6],
    rx_ring: DmaBuf,
    tx_ring: DmaBuf,
    rx_bufs: Vec<DmaBuf>,
    tx_bufs: Vec<DmaBuf>,
    /// Next RX descriptor the driver will inspect (hardware's RDH chases it).
    rx_next: usize,
    /// A multi-descriptor frame was seen: drop descriptors until EOP.
    rx_discard: bool,
    /// Oldest TX descriptor not yet reclaimed.
    tx_head: usize,
    /// Next TX descriptor to submit into.
    tx_tail: usize,
    /// Submitted but not yet reaped (head..tail modulo TX_DESC_COUNT).
    tx_in_flight: usize,
}

impl IgcDevice {
    fn init(addr: PciAddr) -> Option<Self> {
        let (mmio, bar_len) = addr.map_bar(0)?;
        if bar_len < MIN_BAR_LEN {
            kernel_hal::kprintln!(
                "[igc] BAR0 is {} bytes; the I225 register file needs {}",
                bar_len,
                MIN_BAR_LEN
            );
        }
        // The NVM read register sits at 0x12014; only touch it when the
        // mapping actually covers it (a short BAR would fault).
        let nvm_accessible = bar_len >= MIN_BAR_LEN;
        let regs = Regs { base: mmio };

        // -- Quiesce -------------------------------------------------------
        // Mask interrupts, stop the rings, then reset the MAC (the order
        // the I225 reset sequence expects: rings idle, master requests
        // drained, then CTRL.RST).
        regs.write(REG_IMC, 0xFFFF_FFFF);
        regs.write(REG_RCTL, 0);
        regs.write(REG_TCTL, TCTL_PSP);
        let _ = regs.read(REG_STATUS); // flush posted writes

        busy_wait_ms(10);

        // Ask the PCIe function to stop issuing master requests so a
        // reset cannot cut a TLP mid-flight. Bounded at ~80 ms: a stuck
        // device must not hang boot.
        regs.write(REG_CTRL, regs.read(REG_CTRL) | CTRL_GIO_MASTER_DISABLE);
        let mut master_off = false;
        for _ in 0..80 {
            if regs.read(REG_STATUS) & STATUS_GIO_MASTER_ENABLE == 0 {
                master_off = true;
                break;
            }
            busy_wait_ms(1);
        }
        if !master_off {
            kernel_hal::kprintln!("[igc] GIO master still enabled; resetting anyway");
        }

        // -- Global reset --------------------------------------------------
        regs.write(REG_CTRL, regs.read(REG_CTRL) | CTRL_RST);

        // CTRL.RST self-clears. Bounded wait (10 ms) -- never spin on a
        // register that may never change.
        let mut reset_done = false;
        for _ in 0..10 {
            if regs.read(REG_CTRL) & CTRL_RST == 0 {
                reset_done = true;
                break;
            }
            busy_wait_ms(1);
        }
        if !reset_done {
            kernel_hal::kprintln!("[igc] reset timed out");
            return None;
        }

        // After reset the MAC auto-reads the NVM into RAL0/RAH0. Reading
        // the MAC before EECD.AUTO_RD could observe stale registers.
        let mut auto_rd = false;
        for _ in 0..10 {
            if regs.read(REG_EECD) & EECD_AUTO_RD != 0 {
                auto_rd = true;
                break;
            }
            busy_wait_ms(1);
        }
        if !auto_rd {
            kernel_hal::kprintln!("[igc] NVM auto-read did not complete; MAC may be unavailable");
        }

        regs.write(REG_IMC, 0xFFFF_FFFF);
        let _ = regs.read(REG_ICR);

        // -- MAC address ---------------------------------------------------
        let mac = read_mac(&regs, nvm_accessible);
        if mac == [0u8; 6] || mac == [0xFF; 6] {
            kernel_hal::kprintln!("[igc] no MAC address (RAL0/RAH0 and NVM empty)");
            return None;
        }
        // Program the unicast filter from whatever we resolved.
        regs.write(
            REG_RAL0,
            u32::from_le_bytes([mac[0], mac[1], mac[2], mac[3]]),
        );
        regs.write(
            REG_RAH0,
            RAH0_AV | u32::from(mac[4]) | (u32::from(mac[5]) << 8),
        );

        // -- I225 packet buffer split -------------------------------------
        // The reset defaults do not match the I225 software manual; split
        // the shared packet buffer explicitly (same values Linux probes).
        regs.write(REG_RXPBS, RXPBS_DEFAULT);
        regs.write(REG_TXPBS, TXPBS_DEFAULT);

        // -- Driver ownership / link --------------------------------------
        // Tell the firmware a driver is loaded (CTRL_EXT.DRV_LOAD), then
        // force link up with VLAN filtering off.
        regs.write(REG_CTRL_EXT, regs.read(REG_CTRL_EXT) | CTRL_EXT_DRV_LOAD);
        regs.write(REG_CTRL, (regs.read(REG_CTRL) & !CTRL_VME) | CTRL_SLU);
        if regs.read(REG_STATUS) & STATUS_LU == 0 {
            kernel_hal::kprintln!("[igc] link down at init (polling will still run)");
        }

        // -- Rings + packet buffers ---------------------------------------
        let rx_ring = DmaBuf::new(RX_DESC_COUNT * core::mem::size_of::<RxDesc>())?;
        let tx_ring = DmaBuf::new(TX_DESC_COUNT * core::mem::size_of::<TxDesc>())?;
        let mut rx_bufs = Vec::with_capacity(RX_DESC_COUNT);
        for _ in 0..RX_DESC_COUNT {
            rx_bufs.push(DmaBuf::new(RX_BUF_SIZE)?);
        }
        let mut tx_bufs = Vec::with_capacity(TX_DESC_COUNT);
        for _ in 0..TX_DESC_COUNT {
            tx_bufs.push(DmaBuf::new(TX_BUF_SIZE)?);
        }

        // The I225 is a 64-bit DMA master (Linux advertises HIGHDMA), so
        // no below-4GiB restriction is applied to these rings.

        // RX ring: arm every descriptor, then publish head/tail.
        for i in 0..RX_DESC_COUNT {
            rx_desc_arm(&rx_ring, i, rx_bufs[i].phys());
        }
        fence(Ordering::SeqCst);
        regs.write(REG_RDBAL, rx_ring.phys() as u32);
        regs.write(REG_RDBAH, (rx_ring.phys() >> 32) as u32);
        regs.write(
            REG_RDLEN,
            (RX_DESC_COUNT * core::mem::size_of::<RxDesc>()) as u32,
        );
        regs.write(REG_RDH, 0);
        // Tail = last descriptor handed to hardware. RDT is exclusive:
        // the descriptor at RDT is not usable until the tail moves past
        // it, leaving one slot spare (same convention as e1000/Linux).
        regs.write(REG_RDT, (RX_DESC_COUNT - 1) as u32);

        // TX ring.
        regs.write(REG_TDBAL, tx_ring.phys() as u32);
        regs.write(REG_TDBAH, (tx_ring.phys() >> 32) as u32);
        regs.write(
            REG_TDLEN,
            (TX_DESC_COUNT * core::mem::size_of::<TxDesc>()) as u32,
        );
        regs.write(REG_TDH, 0);
        regs.write(REG_TDT, 0);

        // -- Control registers --------------------------------------------
        // Queue 0 fetch stays disabled until the ring is published (the
        // I225 can otherwise write a tail before the base is configured).
        regs.write(REG_RXDCTL, 0);
        regs.write(
            REG_RCTL,
            RCTL_EN | RCTL_BAM | RCTL_MPE | RCTL_LPE | RCTL_SECRC,
        );

        regs.write(REG_TXDCTL, 0);
        regs.write(
            REG_TCTL,
            TCTL_EN | TCTL_PSP | TCTL_RTLC | TCTL_CT | TCTL_COLD,
        );

        // Enable both queues with the watermark thresholds.
        regs.write(
            REG_RXDCTL,
            RXDCTL_PTHRESH | (RXDCTL_HTHRESH << 8) | (RXDCTL_WTHRESH << 16) | RXDCTL_QUEUE_ENABLE,
        );
        regs.write(
            REG_TXDCTL,
            TXDCTL_PTHRESH | (TXDCTL_HTHRESH << 8) | (TXDCTL_WTHRESH << 16) | TXDCTL_QUEUE_ENABLE,
        );

        // Clear the multicast table (the 128-entry MTA is inside every
        // I225 BAR0).
        for i in 0..128 {
            regs.write(REG_MTA + i * 4, 0);
        }

        // I225 errata: disable the IPv6 extension-header filter.
        regs.write(REG_RFCTL, regs.read(REG_RFCTL) | RFCTL_IPV6_EX_DIS);

        // -- INTx ----------------------------------------------------------
        // Share the existing NET_RX vector/GSI plumbing with virtio-net
        // and e1000. Only unmask when the PCI line is usable -- with no
        // routed line the tick poll is the whole data path.
        let pin_line = addr.read_config_u32(0x3C);
        let (irq_line, irq_pin) = ((pin_line & 0xFF) as u8, ((pin_line >> 8) & 0xFF) as u8);
        let irq_usable = irq_pin != 0 && irq_line != 0 && irq_line != 0xFF;
        if irq_usable {
            publish_irq_gsi(irq_line);
            // RX-only interrupt mask: TX completions are reaped on the
            // next send, so a TX interrupt would just add noise.
            regs.write(REG_IMS, ICR_LSC | ICR_RXDMT0 | ICR_RXO | ICR_RXT0);
        } else {
            regs.write(REG_IMS, 0);
        }
        kernel_hal::kprintln!("[igc] intx pin={} line={}", irq_pin, irq_line);

        kernel_hal::kprintln!(
            "[igc] init ok mac={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            mac[0],
            mac[1],
            mac[2],
            mac[3],
            mac[4],
            mac[5]
        );

        Some(Self {
            regs,
            mac,
            rx_ring,
            tx_ring,
            rx_bufs,
            tx_bufs,
            rx_next: 0,
            rx_discard: false,
            tx_head: 0,
            tx_tail: 0,
            tx_in_flight: 0,
        })
    }

    fn poll_rx(&mut self) -> Option<(usize, usize)> {
        for _ in 0..RX_DESC_COUNT {
            let i = self.rx_next;
            let (status, errors, length) = rx_desc_read(&self.rx_ring, i);
            if status & RXD_STAT_DD == 0 {
                return None;
            }
            self.rx_next = (i + 1) % RX_DESC_COUNT;
            let len = usize::from(length);
            let is_eop = status & RXD_STAT_EOP != 0;
            // A frame spans descriptors when it exceeds the buffer (only
            // possible with LPE and an oversized sender): drop every
            // fragment until the EOP descriptor, never hand a tail
            // fragment to the stack as if it were a whole frame.
            if self.rx_discard {
                if is_eop {
                    self.rx_discard = false;
                }
                self.repost_rx(i);
                continue;
            }
            if !is_eop {
                self.rx_discard = true;
                self.repost_rx(i);
                continue;
            }
            // Drop error frames and empty/oversized ones. The 4-byte
            // Ethernet FCS is stripped by the MAC (RCTL.SECRC) and the
            // I225 descriptor length counts only the bytes written to
            // the buffer -- unlike the 8254x there is nothing to
            // subtract here, and doing so would eat payload.
            if errors != 0 || len == 0 || len > RX_BUF_SIZE {
                self.repost_rx(i);
                continue;
            }
            RX_HIT.fetch_add(1, Ordering::Relaxed);
            return Some((i, len));
        }
        None
    }

    fn repost_rx(&mut self, buf_id: usize) {
        if buf_id >= RX_DESC_COUNT {
            return;
        }
        rx_desc_arm(&self.rx_ring, buf_id, self.rx_bufs[buf_id].phys());
        // Descriptor writes must be visible before the tail move that
        // hands the buffer back to the device.
        fence(Ordering::SeqCst);
        self.regs.write(REG_RDT, buf_id as u32);
    }

    fn reap_tx(&mut self) {
        // Bounded by the number of submitted descriptors.
        while self.tx_in_flight > 0 {
            let h = self.tx_head;
            if tx_desc_status(&self.tx_ring, h) & TXD_STAT_DD == 0 {
                break;
            }
            tx_desc_clear(&self.tx_ring, h);
            self.tx_head = (h + 1) % TX_DESC_COUNT;
            self.tx_in_flight -= 1;
        }
    }

    fn send_bytes(&mut self, buf: &[u8]) -> bool {
        TX_ATTEMPT.fetch_add(1, Ordering::Relaxed);
        if buf.len() > TX_BUF_SIZE {
            TX_DROP.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        self.reap_tx();
        if self.tx_in_flight >= TX_DESC_COUNT {
            let n = TX_DROP.fetch_add(1, Ordering::Relaxed);
            if n < 8 {
                kernel_hal::kprintln!("[igc] TX DROP ring full total_drop={}", n + 1);
            }
            return false;
        }
        let i = self.tx_tail;
        // SAFETY: tx_bufs[i] is a live DMA allocation of TX_BUF_SIZE
        // bytes and buf.len() <= TX_BUF_SIZE was checked above; source
        // and destination cannot overlap (heap vs DMA buffer).
        unsafe {
            core::ptr::copy_nonoverlapping(buf.as_ptr(), self.tx_bufs[i].as_mut_ptr(), buf.len());
        }
        tx_desc_fill(&self.tx_ring, i, self.tx_bufs[i].phys(), buf.len() as u16);
        // Descriptor visible before the doorbell.
        fence(Ordering::SeqCst);
        self.tx_tail = (i + 1) % TX_DESC_COUNT;
        self.tx_in_flight += 1;
        self.regs.write(REG_TDT, self.tx_tail as u32);
        TX_OK.fetch_add(1, Ordering::Relaxed);
        true
    }
}

/// Read one 16-bit NVM word through EERD. Bounded at 100 000 polls, the
/// same budget the upstream driver uses.
fn eeprom_read(regs: &Regs, word: u8) -> Option<u16> {
    regs.write(REG_EERD, EERD_START | (u32::from(word) << EERD_ADDR_SHIFT));
    for _ in 0..100_000 {
        let v = regs.read(REG_EERD);
        if v & EERD_DONE != 0 {
            return Some((v >> EERD_DATA_SHIFT) as u16);
        }
        core::hint::spin_loop();
    }
    None
}

fn read_mac(regs: &Regs, nvm_accessible: bool) -> [u8; 6] {
    let ral = regs.read(REG_RAL0);
    let rah = regs.read(REG_RAH0);
    if rah & RAH0_AV != 0 && ral != 0 && ral != u32::MAX && (rah & 0xFFFF) != 0xFFFF {
        return [
            ral as u8,
            (ral >> 8) as u8,
            (ral >> 16) as u8,
            (ral >> 24) as u8,
            rah as u8,
            (rah >> 8) as u8,
        ];
    }
    if !nvm_accessible {
        return [0u8; 6];
    }
    let mut mac = [0u8; 6];
    for i in 0..3u8 {
        let Some(word) = eeprom_read(regs, i) else {
            return [0u8; 6];
        };
        mac[usize::from(i) * 2] = word as u8;
        mac[usize::from(i) * 2 + 1] = (word >> 8) as u8;
    }
    mac
}

// -- Global instance --------------------------------------------------------

static NET_DEVICE: SpinLock<Option<IgcDevice>> = SpinLock::new(None);
/// Probed flag so dispatch never has to lock the device just to ask.
static PRESENT: AtomicBool = AtomicBool::new(false);
/// BAR0 virtual base, published once at probe for the lock-free IRQ ack.
static MMIO_BASE: AtomicU64 = AtomicU64::new(0);

pub static TX_ATTEMPT: AtomicU64 = AtomicU64::new(0);
pub static TX_OK: AtomicU64 = AtomicU64::new(0);
pub static TX_DROP: AtomicU64 = AtomicU64::new(0);
pub static RX_HIT: AtomicU64 = AtomicU64::new(0);

/// True once an I225 was probed and the driver owns it. Lock-free, so
/// callers inside the smoltcp poll path can dispatch on it.
pub fn present() -> bool {
    PRESENT.load(Ordering::Relaxed)
}

/// Acknowledge the shared NET_RX INTx from IRQ context: reading ICR
/// clears the pending bits and deasserts the level-triggered line.
/// Lock-free (published BAR base + volatile MMIO read only).
pub fn ack_irq() {
    let base = MMIO_BASE.load(Ordering::Acquire);
    if base != 0 {
        // SAFETY: `base` was published after map_bar mapped BAR0 for the
        // kernel's lifetime; ICR is read-to-clear, so the volatile 32-bit
        // read is the acknowledgement itself.
        unsafe {
            core::ptr::read_volatile((base + u64::from(REG_ICR)) as *const u32);
        }
    }
}

pub fn init(bus: u8, device: u8, function: u8) -> bool {
    let addr = PciAddr::new(bus, device, function);
    if present() {
        return true;
    }
    let Some(dev) = IgcDevice::init(addr) else {
        kernel_hal::kprintln!("[igc] init FAILED or not present");
        return false;
    };
    MMIO_BASE.store(dev.regs.base, Ordering::Release);
    *NET_DEVICE.lock() = Some(dev);
    PRESENT.store(true, Ordering::Release);
    true
}

pub fn poll_rx() -> Option<(usize, usize)> {
    let mut g = NET_DEVICE.try_lock()?;
    g.as_mut()?.poll_rx()
}

pub fn repost_rx(buf_id: usize) {
    // Blocking lock: called after with_rx_buf released the device lock,
    // from process/timer context only. A lost repost would leak a
    // descriptor forever, so try_lock's silent drop is not acceptable.
    NET_DEVICE.lock().as_mut().map(|dev| dev.repost_rx(buf_id));
}

pub fn with_rx_buf<R, F: FnOnce(&mut [u8]) -> R>(buf_id: usize, f: F) -> Option<R> {
    let mut g = NET_DEVICE.try_lock()?;
    let dev = g.as_mut()?;
    let buf = dev.rx_bufs.get_mut(buf_id)?;
    // SAFETY: `buf` is a live DMA allocation exclusively borrowed for
    // the duration of `f`; the device cannot write it while no descriptor
    // points at it (it was consumed and not yet re-armed).
    Some(f(unsafe {
        core::slice::from_raw_parts_mut(buf.as_mut_ptr(), buf.len())
    }))
}

pub fn send(buf: &[u8]) -> bool {
    let mut g = match NET_DEVICE.try_lock() {
        Some(g) => g,
        None => {
            TX_DROP.fetch_add(1, Ordering::Relaxed);
            return false;
        }
    };
    let Some(dev) = g.as_mut() else {
        return false;
    };
    dev.send_bytes(buf)
}

pub fn mac() -> Option<[u8; 6]> {
    NET_DEVICE.lock().as_ref().map(|d| d.mac)
}
