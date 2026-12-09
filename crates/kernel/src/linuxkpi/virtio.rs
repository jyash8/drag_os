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

use crate::arch::x86_64::pci::PciAddress;

use super::pci::PciDev;

const CAP_ID_VNDR: u8 = 0x09;
const CAP_NOTIFY_CFG: u32 = 2; // VIRTIO_PCI_CAP_NOTIFY_CFG (virtio.h)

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

/// Return the IDT vector routed to `pdev`, or 0 when none is routable
/// yet (the oracle driver then runs poll-only). Vector *allocation*
/// from the irq.rs pool(0x50..=0x57) and MSI-X/IOAPIC programming are
/// the remaining transport step — returning a reserved-but-unprogrammed
/// vector would be worse than 0 (handler registered, never fires, poll
/// never scheduled), so this honestly reports 0 until delivery exists.
///
/// Safety contract for callers: `pdev` validity as above; the value is
/// only compared against 0 and passed to `request_irq` unchanged.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kpi_virtio_irq_vector(_pdev: *mut PciDev) -> u32 {
    // TODO(transport): allocate from irq.rs pool + programme MSI-X
    // (model: xHCI MSI-X setup) or IOAPIC legacy line, then return it.
    0
}
