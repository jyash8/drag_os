//! Kernel-side definitions for the two parent-required virtio PCI
//! transport externs declared in `crates/linuxkpi/include/linux/virtio.h`
//! (see `crates/linuxkpi/oracle/TRANSPORT.md` §4 for the contract).
//!
//! `kpi_virtio_capability_base` walks the device's vendor-capability
//! list (id 0x09) exactly like `drivers/virtio/mod.rs::find_cap` does
//! for the in-tree Rust drivers, maps the capability's BAR window via
//! `PciAddress::map_bar`, and returns base+offset. The walk is
//! duplicated deliberately: `find_cap` is private to drivers/virtio
//! and returns its own `Cap` struct; generalising it is future
//! cleanup, correctness first.
//!
//! # IRQ delivery (`kpi_virtio_irq_vector`)
//!
//! The vector comes from the KPI device-vector pool reserved by the PCI
//! probe core (`linuxkpi/irq.rs::alloc_irq_vector`, mirrored in
//! `pdev->irq`), so the IDT trampolines that dispatch `request_irq`
//! handlers already exist (`linuxkpi/irq.rs`, installed into the global
//! IDT from `interrupts.rs`). MSI-X is programmed in two stages:
//!
//! 1. Here: locate the standard PCI MSI-X capability (id 0x11), map the
//!    table BAR named by its Table BIR, and record table entry 0 plus
//!    the virtio common-config window in a per-vector transport slot.
//! 2. [`on_irq_registered`], called by `request_irq` once the driver's
//!    handler is registered: write the LAPIC MSI address and vector into
//!    table entry 0, point every virtqueue's `queue_msix_vector` (and
//!    `msix_config`) at that vector, enable MSI-X and unmask the entry.
//!    [`on_irq_freed`] masks the entry again.
//!
//! Stage 2 is deliberately at handler registration, not at probe: a
//! virtio device reset (driver writes `device_status = 0`) resets every
//! `queue_msix_vector` to `VIRTIO_MSI_NO_VECTOR`, and drivers reset
//! during probe/open *before* registering their handler. Programming
//! earlier would be silently wiped, leaving MSI-X enabled with no queue
//! vectors - no interrupts at all, which is worse than INTx.
//!
//! When MSI-X is absent (or its table cannot be mapped), the legacy INTx
//! line/GSI from config 0x3C is recorded and the same pool vector is
//! returned; [`route_pending_virtio_intx`] routes it once the I/O APIC is
//! live. That mirrors the KPI e1000 INTx model
//! (`linuxkpi/e1000/mod.rs::route_irq`). Until the parent calls that hook
//! the line stays masked and the device is effectively poll-only, which
//! is the pre-existing behaviour - never a half-routed line.

use core::sync::atomic::{fence, Ordering};

use crate::sync::spinlock::SpinLock;
use crate::arch::x86_64::apic;
use crate::arch::x86_64::pci::PciAddress;

use super::irq::{KPI_IRQ_VECTOR_COUNT, KPI_IRQ_VECTOR_FIRST};
use super::pci::PciDev;

const CAP_ID_VNDR: u8 = 0x09;
const CAP_NOTIFY_CFG: u32 = 2; // VIRTIO_PCI_CAP_NOTIFY_CFG (virtio.h)
const CAP_COMMON_CFG: u32 = 1; // VIRTIO_PCI_CAP_COMMON_CFG (virtio.h)

/// Walk the vendor-capability list of `pdev` for `cap_type`, map its
/// BAR, and return the CPU base of the window (or NULL when absent /
/// unmappable). Stores the notify multiplier for NOTIFY_CFG when
/// `mult_out` is non-null (4 when the capability is too short to
/// carry the field, mirroring the in-tree walk).
///
/// Safety contract for callers: `pdev` must be a live `pci_dev` whose
/// `bdf` was filled by the PCI registration core for a real device.
/// Config-space reads themselves are the arch layer's unsafe contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kpi_virtio_capability_base(
    pdev: *mut PciDev,
    cap_type: u32,
    mult_out: *mut u32,
) -> *mut u8 {
    if pdev.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: caller guarantees pdev points at a valid pci_dev (see doc).
    let bdf = unsafe { (*pdev).bdf };
    let addr = PciAddress::new(
        (bdf >> 16) as u8,
        (bdf >> 8) as u8,
        bdf as u8,
    );
    // Capabilities present?
    // SAFETY: config-space reads via the arch layer's primitives; the
    // address came from the registration core's enumeration.
    if unsafe { addr.read_config_u16(0x06) } & (1 << 4) == 0 {
        return core::ptr::null_mut();
    }
    let mut off = u32::from(unsafe { addr.read_config_u8(0x34) });
    // Bound the walk: a corrupt list must not spin forever.
    for _ in 0..48 {
        if off == 0 {
            break;
        }
        if unsafe { addr.read_config_u8(off) } == CAP_ID_VNDR {
            let len = u32::from(unsafe { addr.read_config_u8(off + 2) });
            if u32::from(unsafe { addr.read_config_u8(off + 3) }) == cap_type {
                let bar = unsafe { addr.read_config_u8(off + 4) };
                let offset = unsafe { addr.read_config_u32(off + 8) };
                let mult = if cap_type == CAP_NOTIFY_CFG && len >= 20 {
                    unsafe { addr.read_config_u32(off + 16) }
                } else {
                    4
                };
                if !mult_out.is_null() {
                    // SAFETY: caller guarantees mult_out is a valid
                    // writable u32 when non-null (header contract).
                    unsafe { *mult_out = mult };
                }
                return match addr.map_bar(u32::from(bar)) {
                    Ok((virt, _)) => (virt.0 + u64::from(offset)) as *mut u8,
                    Err(_) => core::ptr::null_mut(),
                };
            }
        }
        off = u32::from(unsafe { addr.read_config_u8(off + 1) });
    }
    core::ptr::null_mut()
}

// ---------------------------------------------------------------------------
// IRQ transport slots (one per KPI pool vector).
// ---------------------------------------------------------------------------

/// Standard PCI MSI-X capability id.
const CAP_MSIX: u8 = 0x11;
/// Common-config field offsets (`struct virtio_pci_common_cfg`, virtio.h).
const COMMON_MSIX_CONFIG: u32 = 16;
const COMMON_NUM_QUEUES: u32 = 18;
const COMMON_QUEUE_SELECT: u32 = 22;
const COMMON_QUEUE_MSIX_VECTOR: u32 = 26;
/// Upper bound on queues programmed per device (the field walk must stay
/// bounded even against a corrupt device).
const MAX_MSIX_QUEUES: u16 = 64;
/// LAPIC MSI address base (xAPIC, physical destination mode); the APIC id
/// goes in bits 19:12, exactly as the xHCI MSI-X setup does.
const LAPIC_MSI_ADDR_BASE: u64 = 0xFEE0_0000;
/// `VIRTIO_MSI_NO_VECTOR` (virtio spec): the reset value of the vector
/// fields; a queue with this value delivers no interrupt. Only the device
/// resets it (we write a real table index), so this is used by the
/// debug assertion in [`arm_msix`] rather than written here.
const VIRTIO_MSI_NO_VECTOR: u16 = 0xFFFF;
/// No INTx GSI recorded.
const NO_GSI: u8 = 0xFF;

/// Number of transport slots = number of pool vectors.
const VIRTIO_IRQ_SLOT_COUNT: usize = KPI_IRQ_VECTOR_COUNT as usize;

#[derive(Clone, Copy, PartialEq, Eq)]
enum VirtioIrqKind {
    /// No device owns this slot.
    Free,
    /// MSI-X capability found and table mapped; delivery is armed at
    /// `request_irq` time (see module docs).
    Msix,
    /// Legacy INTx line recorded; routed by [`route_pending_virtio_intx`].
    Intx,
}

#[derive(Clone, Copy)]
struct VirtioIrqSlot {
    /// Pool vector owning this slot (0 = free).
    vector: u32,
    /// PCI function this vector was reserved for.
    bdf: u32,
    kind: VirtioIrqKind,
    /// MSI-X capability config-space offset (MSI-X slots only).
    msix_cap: u8,
    /// CPU address of MSI-X table entry 0 (`msg_addr_lo` word).
    msix_entry: u64,
    /// CPU address of the virtio common-config window.
    common: u64,
    /// Legacy INTx GSI (INTx slots only; `NO_GSI` when unusable).
    gsi: u8,
    /// `request_irq` has a handler registered for `vector`.
    handler: bool,
    /// `route_pending_virtio_intx` programmed the I/O APIC entry for `gsi`
    /// (the only state that lets `on_irq_freed` mask it again safely).
    routed: bool,
}

const EMPTY_SLOT: VirtioIrqSlot = VirtioIrqSlot {
    vector: 0,
    bdf: 0,
    kind: VirtioIrqKind::Free,
    msix_cap: 0,
    msix_entry: 0,
    common: 0,
    gsi: NO_GSI,
    handler: false,
    routed: false,
};

/// Per-vector transport state. A leaf lock (AGENTS.md §1): every user
/// copies what it needs out under the guard and drops it before MMIO or
/// any other lock; it is never taken from interrupt context.
static VIRTIO_IRQ_SLOTS: SpinLock<[VirtioIrqSlot; VIRTIO_IRQ_SLOT_COUNT]> =
    SpinLock::named("KPI_VIRTIO_IRQ", [EMPTY_SLOT; VIRTIO_IRQ_SLOT_COUNT]);

/// Slot index for a pool vector, or `None` for a vector outside the pool.
fn slot_index(vector: u32) -> Option<usize> {
    let n = vector.checked_sub(KPI_IRQ_VECTOR_FIRST)?;
    if n < KPI_IRQ_VECTOR_COUNT {
        Some(n as usize)
    } else {
        None
    }
}

fn slot_snapshot(vector: u32) -> Option<VirtioIrqSlot> {
    let index = slot_index(vector)?;
    let slots = VIRTIO_IRQ_SLOTS.lock();
    Some(slots[index])
}

fn slot_update(vector: u32, update: impl FnOnce(&mut VirtioIrqSlot)) {
    let Some(index) = slot_index(vector) else {
        return;
    };
    let mut slots = VIRTIO_IRQ_SLOTS.lock();
    update(&mut slots[index]);
}

/// Vector already recorded for `bdf`, if any (idempotence: a second query
/// for the same function returns the same vector without re-mapping BARs).
fn recorded_vector(bdf: u32) -> Option<u32> {
    let slots = VIRTIO_IRQ_SLOTS.lock();
    slots
        .iter()
        .find(|slot| slot.kind != VirtioIrqKind::Free && slot.bdf == bdf)
        .map(|slot| slot.vector)
}

fn address_of(bdf: u32) -> PciAddress {
    PciAddress::new(
        (bdf >> 16) as u8,
        ((bdf >> 8) & 0xFF) as u8,
        (bdf & 0xFF) as u8,
    )
}

/// Locate the MSI-X capability of `pdev` and record its table entry 0 and
/// the virtio common-config window in the transport slot for `vector`.
/// Returns false (with a diagnostic) when MSI-X is absent or unusable, so
/// the caller falls back to INTx.
///
/// # Safety
/// As [`kpi_virtio_irq_vector`]: `pdev` is a live `pci_dev` and `addr` is
/// its decoded config-space address.
unsafe fn try_setup_msix(pdev: *mut PciDev, bdf: u32, addr: PciAddress, vector: u32) -> bool {
    let Some(msix_cap) = addr.find_capability(CAP_MSIX) else {
        return false;
    };
    let cap = u32::from(msix_cap);
    // SAFETY: standard config-space reads on a present PCI function
    // (caller contract); the MSI-X capability layout is PCI spec.
    let (ctrl, table) = unsafe {
        (
            addr.read_config_u16(cap + 2),
            addr.read_config_u32(cap + 4),
        )
    };
    let table_bir = table & 0x7;
    let table_offset = u64::from(table & !0x7u32);
    // Message Control bits 10:0 are N-1; a device must have >= 1 entry.
    let entries = u32::from(ctrl & 0x07FF) + 1;
    // A PCI function has BARs 0..=5; anything else is a broken capability.
    if entries == 0 || table_bir > 5 {
        crate::dprintln!(
            "[kpi-virtio] msi-x malformed bdf={:08x} ctrl={:#x} table={:#x}",
            bdf,
            ctrl,
            table
        );
        return false;
    }
    let Ok((bar, bar_size)) = addr.map_bar(table_bir) else {
        crate::dprintln!(
            "[kpi-virtio] msi-x table BAR {} unmappable bdf={:08x}",
            table_bir,
            bdf
        );
        return false;
    };
    // The 16-byte entry 0 must lie inside the mapped BAR: a
    // device-supplied offset is not trusted past its own window.
    let table_end = table_offset.saturating_add(16);
    if table_end > bar_size as u64 {
        crate::dprintln!(
            "[kpi-virtio] msi-x table out of BAR bdf={:08x} off={:#x} size={:#x}",
            bdf,
            table_offset,
            bar_size
        );
        return false;
    }
    // SAFETY: pdev is live (caller contract); the common capability walk
    // only reads config space and maps a BAR.
    let common = unsafe { kpi_virtio_capability_base(pdev, CAP_COMMON_CFG, core::ptr::null_mut()) };
    if common.is_null() {
        crate::dprintln!(
            "[kpi-virtio] msi-x no common config bdf={:08x}; trying INTx",
            bdf
        );
        return false;
    }
    slot_update(vector, |slot| {
        slot.vector = vector;
        slot.bdf = bdf;
        slot.kind = VirtioIrqKind::Msix;
        slot.msix_cap = msix_cap;
        slot.msix_entry = bar.0 + table_offset;
        slot.common = common as u64;
        slot.gsi = NO_GSI;
        slot.handler = false;
        slot.routed = false;
    });
    crate::dprintln!(
        "[kpi-virtio] msi-x table bdf={:08x} vec={:#x} entries={} entry={:#x}",
        bdf,
        vector,
        entries,
        bar.0 + table_offset
    );
    true
}

/// Return the IDT vector routed to `pdev`, or 0 when neither MSI-X nor a
/// legacy INTx line can be identified.
///
/// MSI-X path: the vector reserved for the device (by the PCI probe core)
/// is recorded with MSI-X table entry 0 and the common-config window; the
/// entry is armed by [`on_irq_registered`] when the driver registers its
/// handler. INTx path: the legacy line is recorded and the same vector is
/// returned so the driver can register its handler before
/// [`route_pending_virtio_intx`] routes the line.
///
/// Safety contract for callers: `pdev` validity as above; the value is
/// only compared against 0 and passed to `request_irq` unchanged.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kpi_virtio_irq_vector(pdev: *mut PciDev) -> u32 {
    if pdev.is_null() {
        return 0;
    }
    // SAFETY: caller contract: pdev is a live pci_dev; field access via
    // addr_of! does not create a reference to the whole struct.
    let bdf = unsafe { core::ptr::addr_of!((*pdev).bdf).read() };
    if let Some(vector) = recorded_vector(bdf) {
        return vector;
    }
    // The probe core reserved one pool vector per function
    // (linuxkpi/pci.rs probe_registered_drivers). If the pool was
    // exhausted then, retry once now: a vector freed by another function
    // since is usable here.
    // SAFETY: as above: pdev is live and `irq` is a plain u32 field read
    // through addr_of! (no reference to the whole struct).
    let mut vector = unsafe { core::ptr::addr_of!((*pdev).irq).read() };
    if slot_index(vector).is_none() {
        match super::irq::alloc_irq_vector() {
            Some(fresh) => {
                vector = fresh;
                // SAFETY: as above; `irq` is a plain u32 field.
                unsafe { core::ptr::addr_of_mut!((*pdev).irq).write(fresh) };
            }
            None => return 0,
        }
    }
    let addr = address_of(bdf);

    // Preferred: MSI-X (recorded now, armed at request_irq).
    // SAFETY: pdev is live (caller contract) and `addr` decodes its bdf.
    if unsafe { try_setup_msix(pdev, bdf, addr, vector) } {
        return vector;
    }

    // Fallback: legacy INTx. The line is only routed by the parent hook
    // after the I/O APIC is up, but the driver needs the vector now to
    // register its handler, so record and return it.
    // SAFETY: config-space read on a present function (caller contract).
    let pin_line = unsafe { addr.read_config_u32(0x3C) };
    let line = (pin_line & 0xFF) as u8;
    let pin = ((pin_line >> 8) & 0xFF) as u8;
    if pin != 0 && line != 0 && line != 0xFF {
        slot_update(vector, |slot| {
            slot.vector = vector;
            slot.bdf = bdf;
            slot.kind = VirtioIrqKind::Intx;
            slot.msix_cap = 0;
            slot.msix_entry = 0;
            slot.common = 0;
            slot.gsi = line;
            slot.handler = false;
            slot.routed = false;
        });
        crate::dprintln!(
            "[kpi-virtio] intx pending bdf={:08x} vec={:#x} gsi={}",
            bdf,
            vector,
            line
        );
        return vector;
    }
    0
}

/// `request_irq` registered a handler for `vector` (called from
/// `linuxkpi/irq.rs` after the registry insert). For a virtio MSI-X vector
/// this is the point where delivery is armed: the driver has finished its
/// device reset and queue setup, so the per-queue vector assignments we
/// write now survive until the device is torn down.
///
/// Runs in process context (the driver's open/probe path), never from the
/// IRQ handler; takes only the leaf transport lock and does MMIO.
pub(crate) fn on_irq_registered(vector: u32) {
    let Some(slot) = slot_snapshot(vector) else {
        return;
    };
    if slot.kind == VirtioIrqKind::Free {
        return;
    }
    slot_update(vector, |slot| slot.handler = true);
    match slot.kind {
        VirtioIrqKind::Msix => arm_msix(&slot),
        // INTx is routed by route_pending_virtio_intx once the I/O APIC
        // is live; nothing to program here.
        VirtioIrqKind::Intx | VirtioIrqKind::Free => {}
    }
}

/// `free_irq` removed the handler for `vector`: when no registrant remains
/// on the line, mask the MSI-X entry so the device cannot deliver to a
/// vector with no registered handler. A later `request_irq` re-arms it.
pub(crate) fn on_irq_freed(vector: u32, remaining_handlers: bool) {
    let Some(slot) = slot_snapshot(vector) else {
        return;
    };
    slot_update(vector, |slot| slot.handler = remaining_handlers);
    if remaining_handlers {
        return;
    }
    match slot.kind {
        VirtioIrqKind::Msix if slot.msix_entry != 0 => {
            // SAFETY: msix_entry points at table entry 0 in a live MMIO BAR
            // mapping recorded at kpi_virtio_irq_vector; word 3 is the
            // vector control register (bit 0 = mask).
            unsafe { core::ptr::write_volatile((slot.msix_entry as *mut u32).add(3), 1) };
            crate::dprintln!("[kpi-virtio] msi-x masked vec={:#x}", vector);
        }
        // Mask only a route this module established (routed); a foreign
        // IOAPIC entry is never touched. The I/O APIC is initialized by the
        // time a routed device is stopped.
        VirtioIrqKind::Intx if slot.routed && slot.gsi != NO_GSI => {
            <crate::arch::Current as crate::arch::Arch>::irq_mask(u32::from(slot.gsi));
            slot_update(vector, |slot| slot.routed = false);
            crate::dprintln!(
                "[kpi-virtio] intx masked gsi={} vec={:#x}",
                slot.gsi,
                vector
            );
        }
        _ => {}
    }
}

/// The vector was returned to the pool (`free_irq_vector`): forget its
/// transport slot so a future owner starts clean.
pub(crate) fn on_vector_freed(vector: u32) {
    slot_update(vector, |slot| *slot = EMPTY_SLOT);
}

/// Program MSI-X table entry 0, the per-queue vectors and enable MSI-X.
///
/// Called from [`on_irq_registered`] only, after the handler exists. The
/// entry is masked while its address/data are rewritten (PCI MSI-X
/// requires the entry be masked during programming), and unmasked last,
/// after MSI-X is enabled and every queue points at the vector.
fn arm_msix(slot: &VirtioIrqSlot) {
    if slot.msix_entry == 0 {
        return;
    }
    let vector = slot.vector;
    let msg_addr = LAPIC_MSI_ADDR_BASE | ((u64::from(apic::lapic_id())) << 12);
    let entry = slot.msix_entry as *mut u32;

    // SAFETY: entry points at MSI-X table entry 0 inside a live MMIO BAR
    // mapping recorded at kpi_virtio_irq_vector; the table is 4-byte
    // aligned and entry 0 spans 16 bytes.
    unsafe { core::ptr::write_volatile(entry.add(3), 1) };
    fence(Ordering::SeqCst);
    // SAFETY: as above; message address low/high and message data are the
    // first three dwords of the entry (PCI MSI-X table layout).
    unsafe {
        core::ptr::write_volatile(entry, msg_addr as u32);
        core::ptr::write_volatile(entry.add(1), (msg_addr >> 32) as u32);
        core::ptr::write_volatile(entry.add(2), vector);
    }
    fence(Ordering::SeqCst);

    // The device delivers MSI-X for a queue only when that queue's
    // `queue_msix_vector` is a real *table index* (VIRTIO_MSI_NO_VECTOR
    // delivers nothing). The IDT vector lives inside table entry 0's
    // message data, so every queue points at table index 0.
    const MSIX_TABLE_INDEX: u16 = 0;
    debug_assert!(MSIX_TABLE_INDEX != VIRTIO_MSI_NO_VECTOR);
    if slot.common != 0 {
        // SAFETY: common is the mapped common-config window for this
        // device (capability walk above); offsets are the pinned virtio
        // common-config layout (virtio.h). Plain MMIO accesses, bounded
        // queue count.
        unsafe {
            let common = slot.common as *mut u8;
            let num_queues =
                core::ptr::read_volatile(common.add(COMMON_NUM_QUEUES as usize) as *const u16);
            // No queue would ever deliver: keep MSI-X disabled (entry stays
            // masked) rather than enabling a transport that cannot fire.
            if num_queues == 0 {
                crate::dprintln!(
                    "[kpi-virtio] msi-x not enabled: device reports 0 queues vec={:#x}",
                    vector
                );
                return;
            }
            let saved_select =
                core::ptr::read_volatile(common.add(COMMON_QUEUE_SELECT as usize) as *const u16);
            for queue in 0..num_queues.min(MAX_MSIX_QUEUES) {
                core::ptr::write_volatile(
                    common.add(COMMON_QUEUE_SELECT as usize) as *mut u16,
                    queue,
                );
                core::ptr::write_volatile(
                    common.add(COMMON_QUEUE_MSIX_VECTOR as usize) as *mut u16,
                    MSIX_TABLE_INDEX,
                );
            }
            core::ptr::write_volatile(
                common.add(COMMON_QUEUE_SELECT as usize) as *mut u16,
                saved_select,
            );
            core::ptr::write_volatile(
                common.add(COMMON_MSIX_CONFIG as usize) as *mut u16,
                MSIX_TABLE_INDEX,
            );
        }
    }

    // Enable MSI-X (bit 15) and clear the function mask (bit 14).
    let addr = address_of(slot.bdf);
    let cap = u32::from(slot.msix_cap);
    // SAFETY: config-space RMW on a present PCI function (caller contract
    // of kpi_virtio_irq_vector; PciDev stays live for the device's life).
    unsafe {
        let ctrl = addr.read_config_u16(cap + 2);
        addr.write_config_u16(cap + 2, (ctrl | (1 << 15)) & !(1 << 14));
    }
    fence(Ordering::SeqCst);

    // Unmask entry 0: vectors are programmed and the handler is registered.
    // SAFETY: as above.
    unsafe { core::ptr::write_volatile(entry.add(3), 0) };
    crate::dprintln!(
        "[kpi-virtio] msi-x armed vec={:#x} addr={:#x}",
        vector,
        msg_addr
    );
}

/// Route every recorded INTx device whose handler is registered to its
/// reserved KPI vector through the I/O APIC.
///
/// Parent hook: call from `main.rs` after
/// `ioapic::init_and_route_legacy()` (main.rs:193), beside the existing
/// `e1000::route_irq()` / `blk::route_blk_interrupt()` calls. The line is
/// level-triggered active-low (PCI INTx), exactly as those routes.
/// A GSI already owned by another unmasked route (e.g. a legacy ISA line
/// routed by init_and_route_legacy, or a device sharing the GSI under a
/// different vector) is skipped with a log, never stolen.
pub fn route_pending_virtio_intx() {
    if !crate::arch::x86_64::ioapic::init_ioapic() {
        crate::dprintln!("[kpi-virtio] intx pending: no usable I/O APIC");
        return;
    }
    let max_entries = crate::arch::x86_64::ioapic::ioapic_max_redirection_entries();
    let destination = apic::lapic_id() as u8;
    let mut pending = [EMPTY_SLOT; VIRTIO_IRQ_SLOT_COUNT];
    let mut count = 0usize;
    {
        let slots = VIRTIO_IRQ_SLOTS.lock();
        for slot in slots.iter() {
            if slot.kind == VirtioIrqKind::Intx && slot.handler && slot.gsi != NO_GSI {
                pending[count] = *slot;
                count += 1;
            }
        }
    }
    for slot in &pending[..count] {
        let gsi = slot.gsi;
        if u32::from(gsi) >= max_entries {
            crate::dprintln!(
                "[kpi-virtio] intx gsi={} out of range (maxr={})",
                gsi,
                max_entries
            );
            continue;
        }
        let current = crate::arch::x86_64::ioapic::ioapic_get_redirection(gsi);
        if !current.masked && current.vector != slot.vector as u8 {
            crate::dprintln!(
                "[kpi-virtio] intx gsi={} already routed to vec={:#x}; not stealing",
                gsi,
                current.vector
            );
            continue;
        }
        let entry = crate::arch::x86_64::ioapic::RedirectionEntry {
            vector: slot.vector as u8,
            delivery_mode: crate::arch::x86_64::ioapic::DeliveryMode::Fixed,
            dest_mode: crate::arch::x86_64::ioapic::DestinationMode::Physical,
            polarity: crate::arch::x86_64::ioapic::Polarity::ActiveLow,
            trigger_mode: crate::arch::x86_64::ioapic::TriggerMode::Level,
            masked: false,
            destination,
        };
        crate::arch::x86_64::ioapic::ioapic_set_redirection(gsi, entry);
        let back = crate::arch::x86_64::ioapic::ioapic_get_redirection(gsi);
        if back.vector == slot.vector as u8 && !back.masked {
            slot_update(slot.vector, |record| record.routed = true);
            crate::dprintln!(
                "[kpi-virtio] intx routed gsi={} vec={:#x}",
                gsi,
                slot.vector
            );
        } else {
            <crate::arch::Current as crate::arch::Arch>::irq_mask(u32::from(gsi));
            crate::dprintln!(
                "[kpi-virtio] intx route verify failed gsi={} (got {:?}); masked",
                gsi,
                back
            );
        }
    }
}
