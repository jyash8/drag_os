//! Intel CNVi / discrete WiFi (iwlwifi-class) driver skeleton.
//!
//! # What this is
//!
//! A minimal, honest probe path for Intel WiFi PCI functions:
//!
//! - PCI id + class (0x02/0x80) match, BAR0 mapping and read-only CSR
//!   identification ([`csr`]).
//! - Firmware acquisition through the kernel firmware service
//!   (`crate::fs::firmware::request_firmware`, i.e.
//!   `/lib/firmware/<name>`) plus iwlwifi header/TLV-table validation, as
//!   the pre-transport half of the firmware state machine ([`fw`]).
//! - A `wlan0` net_device registered through the LinuxKPI netdevice
//!   registry with honest refusing ops: `ndo_open` fails with the errno
//!   of the state it reached, `ndo_start_xmit` returns `NETDEV_TX_BUSY`
//!   (the caller keeps the skb), and scan/association return
//!   `EOPNOTSUPP`.
//!
//! # What is deliberately NOT implemented
//!
//! The iwlwifi transport: APM reset / MAC-access handshake, FH DMA
//! queues, firmware section DMA, the ALIVE command, NVM/MAC reads, the
//! 802.11 MAC (mac80211/cfg80211), and interrupt routing. Every one of
//! those is a hard prerequisite for a working interface and none is
//! faked: [`fw::FirmwareMachine::go_alive`] returns `EOPNOTSUPP`, as do
//! [`scan`] and [`associate`], and no frame is ever transmitted.
//!
//! QEMU has no Intel WiFi model, so this driver is compile-only in the
//! test environment; the reference hardware is the development host's
//! Alder Lake-P PCH CNVi (`8086:51f0`, class 0280).
//!
//! # Locking (AGENTS.md §1)
//!
//! `DEVICE` is a leaf spinlock. It is never held across the firmware
//! loader (disk I/O, which may take filesystem locks): the firmware name
//! is copied out first and the machine is stored back afterwards. The
//! KPI netdevice registry lock is never taken while `DEVICE` is held
//! (registration happens before the device is published).

mod csr;
mod fw;

pub use fw::FirmwareInfo;

use core::ffi::{c_int, c_void};
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use crate::arch::sync::spinlock::SpinLock;
use crate::arch::x86_64::pci::PciAddress;
use crate::errno::{ENODEV, EOPNOTSUPP, Errno};
use crate::linuxkpi::netdevice::{
    NetDevice, NetdevOps, Skb, alloc_etherdev, free_netdev, register_netdev,
};

/// Intel PCI vendor id.
pub const INTEL_VENDOR_ID: u16 = 0x8086;

/// One PCI id this driver binds, plus the firmware family used for it.
struct WifiId {
    vendor: u16,
    device: u16,
    name: &'static str,
    /// File under `/lib/firmware/`, or `None` when the CNVi RF-module
    /// identity (and therefore the firmware family) is unresolved. The
    /// iwlwifi family name is selected from the RF id read at runtime, not
    /// from the PCI id alone.
    fw: Option<&'static str>,
}

/// PCI ids this skeleton binds.
///
/// `51f0` is the Alder Lake-P PCH CNVi WiFi function present on the
/// development host (`lspci -nn`: `8086:51f0`, class `0280`), where the
/// running Linux driver reported RF `HR B5` and loaded
/// `iwlwifi-so-a0-hr-b0-89.ucode`. Extending this table is a data change:
/// add the id, its name and (only when the RF/firmware family is known)
/// the firmware file.
const DEVICES: &[WifiId] = &[WifiId {
    vendor: INTEL_VENDOR_ID,
    device: 0x51F0,
    name: "Alder Lake-P PCH CNVi WiFi",
    // Observed on the development host (`journalctl -k`). Other CNVi RF
    // modules need their own family name; requesting the wrong file fails
    // honestly with NotFound.
    fw: Some("iwlwifi-so-a0-hr-b0-89.ucode"),
}];

fn find_id(vendor: u16, device: u16) -> Option<&'static WifiId> {
    DEVICES
        .iter()
        .find(|id| id.vendor == vendor && id.device == device)
}

/// True when `vendor:device` is an Intel WiFi function this driver binds.
/// Callers should additionally gate on PCI class 0x02 (network), which
/// [`init`] re-checks.
pub fn is_wifi(vendor: u16, device: u16) -> bool {
    find_id(vendor, device).is_some()
}

/// One probed device. The KPI `net_device` is owned by the `linuxkpi`
/// registry, so no raw pointer is stored here.
struct WifiDevice {
    csr: csr::Csr,
    hw_rev: u32,
    hw_if_config: u32,
    /// `None` when the CNVi RF module's firmware family is unresolved.
    fw_name: Option<&'static str>,
    fw: fw::FirmwareMachine,
    /// Zero until firmware/NVM reports the real address.
    mac: [u8; 6],
}

static DEVICE: SpinLock<Option<WifiDevice>> = SpinLock::named("WIFI", None);
static PRESENT: AtomicBool = AtomicBool::new(false);
/// Transmit attempts refused because the interface cannot be up yet.
static TX_NOT_UP: AtomicU32 = AtomicU32::new(0);

/// True once a device was probed and its net_device registered.
pub fn present() -> bool {
    PRESENT.load(Ordering::Acquire)
}

/// The interface MAC, once known. `None` until firmware/NVM reads it.
pub fn mac() -> Option<[u8; 6]> {
    let guard = DEVICE.lock();
    let dev = guard.as_ref()?;
    if dev.mac == [0u8; 6] {
        None
    } else {
        Some(dev.mac)
    }
}

/// Probe facts for diagnostics/tests: `(hw_rev, hw_if_config, bar0_virt)`.
pub fn hw_info() -> Option<(u32, u32, u64)> {
    let guard = DEVICE.lock();
    let dev = guard.as_ref()?;
    Some((dev.hw_rev, dev.hw_if_config, dev.csr.base()))
}

/// Probe one Intel WiFi PCI function. Returns true when the device was
/// identified and its net_device registered.
///
/// Runs during the PCI scan (`arch/x86_64/pci.rs`), which is before the
/// root filesystem is mounted, so no firmware is requested here (see
/// [`load_firmware`]). Register reads only: this skeleton never resets or
/// reprograms the device.
pub fn init(bus: u8, device: u8, function: u8) -> bool {
    if present() {
        return true;
    }
    let addr = PciAddress::new(bus, device, function);
    let Some(id) = find_id(addr.vendor_id(), addr.device_id()) else {
        return false;
    };
    let (base, sub, _prog) = addr.class_code();
    if base != 0x02 || sub != 0x80 {
        crate::dprintln!(
            "[wifi] {} at {:02x}:{:02x}.{} is class {:02x}{:02x}, not 0280; refusing",
            id.name,
            bus,
            device,
            function,
            base,
            sub
        );
        return false;
    }
    let (bar0, bar_len) = match addr.map_bar(0) {
        Ok(mapped) => mapped,
        Err(e) => {
            crate::dprintln!("[wifi] BAR0 map failed: {e}");
            return false;
        }
    };
    if bar_len < csr::WINDOW_LEN {
        crate::dprintln!(
            "[wifi] BAR0 is {} bytes; need at least {}",
            bar_len,
            csr::WINDOW_LEN
        );
        return false;
    }

    let csr = csr::Csr::new(bar0);
    let hw_rev = csr.read(csr::REG_HW_REV);
    let hw_if_config = csr.read(csr::REG_HW_IF_CONFIG);
    let gp_cntrl = csr.read(csr::REG_GP_CNTRL);
    // Read-only decode. The MAC-access handshake that must precede any real
    // bring-up is documented in artifacts/wifi-basic/REPORT.md, not issued.
    crate::dprintln!(
        "[wifi] {} hw_rev={:#010x} hw_if_config={:#010x} gp_cntrl={:#010x} \
         (mac_ready={} init_done={} access_req={} going_to_sleep={})",
        id.name,
        hw_rev,
        hw_if_config,
        gp_cntrl,
        gp_cntrl & csr::GP_CNTRL_MAC_CLOCK_READY != 0,
        gp_cntrl & csr::GP_CNTRL_INIT_DONE != 0,
        gp_cntrl & csr::GP_CNTRL_MAC_ACCESS_REQ != 0,
        gp_cntrl & csr::GP_CNTRL_GOING_TO_SLEEP != 0,
    );

    // Interrupt capability discovery (read-only). Routing is parent-owned:
    // there is no KPI vector/IOAPIC GSI wiring for a second NIC yet.
    // SAFETY: config-space read of the live PCI function during the
    // single-threaded boot scan; the arch accessor is the pre-existing
    // 0xCF8/0xCFC primitive.
    let pin_line = unsafe { addr.read_config_u32(0x3C) };
    let irq_line = (pin_line & 0xFF) as u8;
    let irq_pin = ((pin_line >> 8) & 0xFF) as u8;
    let msi = addr.find_capability(0x05).is_some();
    let msix = addr.find_capability(0x11).is_some();
    crate::dprintln!(
        "[wifi] intx pin={} line={} msi={} msix={}",
        irq_pin,
        irq_line,
        msi,
        msix
    );
    let irq = if irq_pin != 0 && irq_line != 0 && irq_line != 0xFF {
        u32::from(irq_line)
    } else {
        0
    };

    if !register_wlan0(irq) {
        return false;
    }

    *DEVICE.lock() = Some(WifiDevice {
        csr,
        hw_rev,
        hw_if_config,
        fw_name: id.fw,
        fw: fw::FirmwareMachine::new(),
        mac: [0u8; 6],
    });
    PRESENT.store(true, Ordering::Release);
    crate::dprintln!(
        "[wifi] {} probed; wlan0 registered (closed until firmware transport exists)",
        id.name
    );
    true
}

/// The ops vtable registered for `wlan0`. Every data-path op refuses
/// honestly until the firmware transport exists: open cannot bring the
/// link up, so xmit keeps skb ownership (`NETDEV_TX_BUSY`) instead of
/// pretending a frame was sent.
static NETDEV_OPS: NetdevOps = NetdevOps {
    ndo_open: Some(ndo_open),
    ndo_stop: Some(ndo_stop),
    ndo_start_xmit: Some(ndo_start_xmit),
    ndo_get_stats64: None,
};

/// `NETDEV_TX_BUSY` (netdevice.h): the driver did not consume the skb.
const NETDEV_TX_BUSY: c_int = 1;
const WLAN0: &[u8] = b"wlan0";
const WLAN0_MTU: u32 = 1500;

/// Allocate and register the `wlan0` KPI net_device. Identity only (the
/// KPI has no userspace/ops surface beyond the registry); the ops vtable is
/// reachable through `ndo_open`/`ndo_start_xmit` glue.
fn register_wlan0(irq: u32) -> bool {
    let dev = alloc_etherdev(0);
    if dev.is_null() {
        crate::dprintln!("[wifi] alloc_etherdev failed");
        return false;
    }
    // SAFETY: `dev` is a fresh alloc_etherdev device owned exclusively by
    // this function until registration/free; each addr_of_mut! writes one
    // field of the live allocation, and NETDEV_OPS has 'static lifetime.
    unsafe {
        let mut name = [0u8; 16];
        name[..WLAN0.len()].copy_from_slice(WLAN0);
        core::ptr::addr_of_mut!((*dev).name).write(name);
        core::ptr::addr_of_mut!((*dev).netdev_ops)
            .write(&NETDEV_OPS as *const NetdevOps as *const c_void);
        core::ptr::addr_of_mut!((*dev).mtu).write(WLAN0_MTU);
        core::ptr::addr_of_mut!((*dev).irq).write(irq);
    }
    let rc = register_netdev(dev);
    if rc != 0 {
        crate::dprintln!("[wifi] register_netdev(wlan0) rc={rc}");
        free_netdev(dev);
        return false;
    }
    true
}

extern "C" fn ndo_open(_dev: *mut NetDevice) -> c_int {
    match open() {
        Ok(()) => 0,
        Err(e) => -e.0,
    }
}

/// `ndo_open`: run the firmware state machine. Reaches `Validated` at
/// best, then the missing transport refuses with `EOPNOTSUPP`.
fn open() -> Result<(), Errno> {
    load_firmware()?;
    let mut guard = DEVICE.lock();
    let dev = guard.as_mut().ok_or(ENODEV)?;
    dev.fw.go_alive()
}

extern "C" fn ndo_stop(_dev: *mut NetDevice) -> c_int {
    // Nothing can be open today (ndo_open always fails at the transport
    // step), so there is no hardware state to tear down. Returning 0 would
    // claim a stop that never happened; report the same unsupported state.
    -EOPNOTSUPP.0
}

extern "C" fn ndo_start_xmit(_skb: *mut Skb, _dev: *mut NetDevice) -> c_int {
    // The queue is only ever started after a successful open, which cannot
    // happen yet. NETDEV_TX_BUSY keeps skb ownership with the caller --
    // never claim a transmit that did not happen.
    TX_NOT_UP.fetch_add(1, Ordering::Relaxed);
    NETDEV_TX_BUSY
}

fn firmware_name() -> Result<&'static str, Errno> {
    let guard = DEVICE.lock();
    let dev = guard.as_ref().ok_or(ENODEV)?;
    dev.fw_name.ok_or(EOPNOTSUPP)
}

/// Load and validate the firmware image for the probed device through the
/// kernel firmware service. Safe to call once the root filesystem (or the
/// initrd carrying `/lib/firmware`) is available; idempotent per device in
/// the sense that re-loading simply re-requests the cached blob.
///
/// The PCI probe runs before `mount_root`, so this is the later half of
/// the state machine: call it from `ndo_open` or from a post-mount boot
/// hook (the exact parent hunk is listed in
/// `artifacts/wifi-basic/REPORT.md`).
pub fn load_firmware() -> Result<FirmwareInfo, Errno> {
    let fw_name = firmware_name()?;
    let mut machine = fw::FirmwareMachine::new();
    let info = machine.load(fw_name).map_err(|e| e.errno())?;
    {
        let mut guard = DEVICE.lock();
        if let Some(dev) = guard.as_mut() {
            dev.fw = machine;
        }
    }
    crate::dprintln!(
        "[wifi] firmware {} validated: {} bytes, version {}.{:08x}, {} TLVs, state {:?}",
        fw_name,
        info.len,
        info.version,
        info.build,
        info.sections,
        machine.state()
    );
    Ok(info)
}

/// 802.11 scan. cfg80211/mac80211 do not exist in the KPI, and the firmware
/// command path that would carry a scan request does not exist either:
/// honest `EOPNOTSUPP`.
pub fn scan() -> Result<(), Errno> {
    Err(EOPNOTSUPP)
}

/// 802.11 association. As [`scan`]: no mac80211, no firmware command path.
pub fn associate(_ssid: &[u8]) -> Result<(), Errno> {
    Err(EOPNOTSUPP)
}

/// TX entry point matching the wired NIC surface. Always false: no frame
/// can be sent without a firmware/transport path.
pub fn send(_buf: &[u8]) -> bool {
    false
}

/// RX entry point matching the wired NIC surface. Always `None`.
pub fn poll_rx() -> Option<(usize, usize)> {
    None
}
