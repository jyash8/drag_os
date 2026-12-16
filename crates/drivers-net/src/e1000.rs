//! Intel PRO/1000 (82540EM / 82545EM / 82574L) NIC driver.
//!
//! Clean-room minimal driver for the 8254x/8257x legacy-descriptor
//! interface: one RX ring, one TX ring, 16-byte descriptors, MAC from
//! RAL0/RAH0 (EEPROM fallback), INTx routed through the shared
//! `NET_RX_INTERRUPT_ID` vector (the tick still polls the rings, exactly
//! like virtio-net's data path). This is the NIC VirtualBox presents by
//! default (PRO/1000 MT Desktop, 8086:100E) and what QEMU's
//! `-device e1000` / `-device e1000e` emulate.
//!
//! Interface shape follows the working virtio-net driver
//! (`crates/kernel/src/drivers/virtio/net.rs`): `init`, `poll_rx`,
//! `with_rx_buf`, `repost_rx`, `send`, `mac`; the kernel's net stack
//! dispatches on [`present`] through its `crate::drivers::e1000`
//! re-export of this module. See `artifacts/vbox-e1000/DESIGN.md` for the
//! LinuxKPI-hosting alternative and why it is deferred.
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

pub const INTEL_VENDOR_ID: u16 = 0x8086;
/// 82540EM -- QEMU `-device e1000`, VirtualBox PRO/1000 MT Desktop.
pub const E1000_DEV_82540EM: u16 = 0x100E;
/// 82545EM -- QEMU `-device e1000` alternate / older VMware.
pub const E1000_DEV_82545EM: u16 = 0x100F;
/// 82574L -- QEMU `-device e1000e`.
pub const E1000E_DEV_82574L: u16 = 0x10D3;

/// PCI ids this driver binds. The caller also gates on PCI class
/// 0x02 (network) so a same-id non-NIC function can never match.
pub fn is_nic(vendor: u16, device: u16) -> bool {
    vendor == INTEL_VENDOR_ID
        && matches!(
            device,
            E1000_DEV_82540EM | E1000_DEV_82545EM | E1000E_DEV_82574L
        )
}

// -- Register offsets (8254x SDM section 13; BAR0 MMIO) ---------------------

const REG_CTRL: u32 = 0x0000;
const REG_STATUS: u32 = 0x0008;
const REG_EERD: u32 = 0x0014;
const REG_ICR: u32 = 0x00C0;
const REG_IMS: u32 = 0x00D0;
const REG_IMC: u32 = 0x00D8;
const REG_RCTL: u32 = 0x0100;
const REG_TCTL: u32 = 0x0400;
const REG_TIPG: u32 = 0x0410;
const REG_RDBAL: u32 = 0x2800;
const REG_RDBAH: u32 = 0x2804;
const REG_RDLEN: u32 = 0x2808;
const REG_RDH: u32 = 0x2810;
const REG_RDT: u32 = 0x2818;
const REG_TDBAL: u32 = 0x3800;
const REG_TDBAH: u32 = 0x3804;
const REG_TDLEN: u32 = 0x3808;
const REG_TDH: u32 = 0x3810;
const REG_TDT: u32 = 0x3818;
const REG_MTA: u32 = 0x5200;
const REG_RAL0: u32 = 0x5400;
const REG_RAH0: u32 = 0x5404;

// CTRL bits.
const CTRL_SLU: u32 = 1 << 6;
const CTRL_RST: u32 = 1 << 26;
const CTRL_VME: u32 = 1 << 30;
// STATUS bits.
const STATUS_LU: u32 = 1 << 1;
// RCTL bits.
const RCTL_EN: u32 = 1 << 1;
const RCTL_MPE: u32 = 1 << 4;
const RCTL_BAM: u32 = 1 << 15;
const RCTL_SECRC: u32 = 1 << 26;
const RCTL_LPE: u32 = 1 << 5;
// TCTL bits: enable, pad short packets, collision threshold/distances.
const TCTL_EN: u32 = 1 << 1;
const TCTL_PSP: u32 = 1 << 3;
const TCTL_CT: u32 = 0x10 << 4;
const TCTL_COLD: u32 = 0x40 << 12;
// 10 / 8 / 6 IPG times (96-bit-times at 1 GbE), the 8254x default.
const TIPG_DEFAULT: u32 = 0x0060_200A;
// IMS/ICR bits.
const ICR_LSC: u32 = 1 << 2;
const ICR_RXDMT0: u32 = 1 << 4;
const ICR_RXO: u32 = 1 << 6;
const ICR_RXT0: u32 = 1 << 7;
// EERD bits.
const EERD_START: u32 = 1 << 0;
const EERD_DONE: u32 = 1 << 4;
const EERD_ADDR_SHIFT: u32 = 8;
const EERD_DATA_SHIFT: u32 = 16;
// RAH0 bit 31: address valid.
const RAH0_AV: u32 = 1 << 31;

// Descriptor status/command bits.
const RXD_STAT_DD: u8 = 1 << 0;
const RXD_STAT_EOP: u8 = 1 << 1;
const TXD_CMD_EOP: u8 = 1 << 0;
const TXD_CMD_IFCS: u8 = 1 << 1;
const TXD_CMD_RS: u8 = 1 << 3;
const TXD_STAT_DD: u8 = 1 << 0;

/// Hardware writes the FCS (4 bytes) into `length` even when RCTL.SECRC
/// strips it from the data; every driver subtracts it (Linux e1000
/// `length -= 4` in `e1000_clean_rx_irq`).
const ETHERNET_FCS_LEN: usize = 4;

const RX_DESC_COUNT: usize = 32;
const TX_DESC_COUNT: usize = 8;
const RX_BUF_SIZE: usize = 2048;
const TX_BUF_SIZE: usize = 2048;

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
        // `reg` is a 4-byte-aligned constant inside the 128 KiB BAR, and
        // the e1000 MMIO region only accepts 4-byte accesses.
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

// -- Legacy descriptor layout (8254x SDM 13.4/13.5, 16 bytes each) ------------

#[allow(dead_code)] // fields are hardware-written; kept for exact layout
#[repr(C)]
#[derive(Clone, Copy)]
struct RxDesc {
    buffer_addr: u64,
    length: u16,
    checksum: u16,
    status: u8,
    errors: u8,
    special: u16,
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
const _: () = assert!(RX_DESC_COUNT * 16 % 128 == 0); // RDLEN multiple of 128
const _: () = assert!(TX_DESC_COUNT * 16 % 128 == 0); // TDLEN multiple of 128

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

struct E1000Device {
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

impl E1000Device {
    fn init(addr: PciAddr) -> Option<Self> {
        let (mmio, bar_len) = addr.map_bar(0)?;
        if bar_len < 0x2_0000 {
            kernel_hal::kprintln!("[e1000] BAR0 is {} bytes; expected 128 KiB", bar_len);
        }
        let regs = Regs { base: mmio };

        // Quiesce: mask interrupts, clear pending, reset the MAC.
        regs.write(REG_IMC, 0xFFFF_FFFF);
        let _ = regs.read(REG_ICR);
        regs.write(REG_CTRL, regs.read(REG_CTRL) | CTRL_RST);
        let mut reset_done = false;
        for _ in 0..1_000_000 {
            if regs.read(REG_CTRL) & CTRL_RST == 0 {
                reset_done = true;
                break;
            }
            core::hint::spin_loop();
        }
        if !reset_done {
            kernel_hal::kprintln!("[e1000] reset timed out");
            return None;
        }
        busy_wait_ms(10);
        regs.write(REG_IMC, 0xFFFF_FFFF);
        let _ = regs.read(REG_ICR);

        // MAC: RAL0/RAH0 are auto-loaded from the EEPROM at reset;
        // fall back to reading the EEPROM words directly.
        let mac = read_mac(&regs);
        if mac == [0u8; 6] || mac == [0xFF; 6] {
            kernel_hal::kprintln!("[e1000] no MAC address (RAL0/RAH0 and EEPROM empty)");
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

        // Rings + packet buffers.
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

        // 82540EM is a 32-bit DMA master: refuse a ring above 4 GiB
        // rather than truncate an address. The DMA allocator prefers
        // below-4GiB blocks, so this is a rare fallback path.
        let dma32_ok = |b: &DmaBuf| b.phys() + b.len() as u64 <= u64::from(u32::MAX);
        if !dma32_ok(&rx_ring)
            || !dma32_ok(&tx_ring)
            || rx_bufs.iter().any(|b| !dma32_ok(b))
            || tx_bufs.iter().any(|b| !dma32_ok(b))
        {
            kernel_hal::kprintln!("[e1000] DMA buffer above 4 GiB; 82540EM cannot address it");
            return None;
        }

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
        // Tail = last descriptor handed to hardware. QEMU (and the
        // 8254x) treat RDT as exclusive: the descriptor at RDT is not
        // usable until the tail moves past it, leaving one slot spare.
        regs.write(REG_RDT, (RX_DESC_COUNT - 1) as u32);
        regs.write(REG_RCTL, RCTL_EN | RCTL_BAM | RCTL_MPE | RCTL_SECRC | RCTL_LPE);

        // TX ring.
        regs.write(REG_TDBAL, tx_ring.phys() as u32);
        regs.write(REG_TDBAH, (tx_ring.phys() >> 32) as u32);
        regs.write(
            REG_TDLEN,
            (TX_DESC_COUNT * core::mem::size_of::<TxDesc>()) as u32,
        );
        regs.write(REG_TDH, 0);
        regs.write(REG_TDT, 0);
        regs.write(REG_TIPG, TIPG_DEFAULT);
        regs.write(REG_TCTL, TCTL_EN | TCTL_PSP | TCTL_CT | TCTL_COLD);

        // Clear the multicast table and force link up (VLAN off).
        for i in 0..128 {
            regs.write(REG_MTA + i * 4, 0);
        }
        regs.write(REG_CTRL, (regs.read(REG_CTRL) & !CTRL_VME) | CTRL_SLU);
        if regs.read(REG_STATUS) & STATUS_LU == 0 {
            kernel_hal::kprintln!("[e1000] link down at init (polling will still run)");
        }

        // INTx: share the existing NET_RX vector/GSI plumbing with
        // virtio-net. Only unmask when the PCI line is usable -- with no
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
        kernel_hal::kprintln!("[e1000] intx pin={} line={}", irq_pin, irq_line);

        kernel_hal::kprintln!(
            "[e1000] init ok mac={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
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
            // A frame spans descriptors when it exceeds the 2 KiB buffer
            // (only possible with LPE and an oversized sender): drop every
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
            // Drop error frames and anything that cannot carry a full
            // Ethernet header after FCS removal.
            if errors != 0 || len <= ETHERNET_FCS_LEN || len > RX_BUF_SIZE {
                self.repost_rx(i);
                continue;
            }
            RX_HIT.fetch_add(1, Ordering::Relaxed);
            return Some((i, len - ETHERNET_FCS_LEN));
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
                kernel_hal::kprintln!("[e1000] TX DROP ring full total_drop={}", n + 1);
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

fn eeprom_read(regs: &Regs, word: u8) -> Option<u16> {
    regs.write(
        REG_EERD,
        EERD_START | (u32::from(word) << EERD_ADDR_SHIFT),
    );
    for _ in 0..100_000 {
        let v = regs.read(REG_EERD);
        if v & EERD_DONE != 0 {
            return Some((v >> EERD_DATA_SHIFT) as u16);
        }
        core::hint::spin_loop();
    }
    None
}

fn read_mac(regs: &Regs) -> [u8; 6] {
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

static NET_DEVICE: SpinLock<Option<E1000Device>> = SpinLock::new(None);
/// Probed flag so dispatch never has to lock the device just to ask.
static PRESENT: AtomicBool = AtomicBool::new(false);
/// BAR0 virtual base, published once at probe for the lock-free IRQ ack.
static MMIO_BASE: AtomicU64 = AtomicU64::new(0);

pub static TX_ATTEMPT: AtomicU64 = AtomicU64::new(0);
pub static TX_OK: AtomicU64 = AtomicU64::new(0);
pub static TX_DROP: AtomicU64 = AtomicU64::new(0);
pub static RX_HIT: AtomicU64 = AtomicU64::new(0);

/// True once a PRO/1000 was probed and the driver owns it. Lock-free,
/// so callers inside the smoltcp poll path can dispatch on it.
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
    let Some(dev) = E1000Device::init(addr) else {
        kernel_hal::kprintln!("[e1000] init FAILED or not present");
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
