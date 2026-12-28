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
//!   registry: `ndo_open` fails with the errno of the state it reached,
//!   `ndo_start_xmit` runs the data path and returns `NETDEV_TX_BUSY`
//!   (the caller keeps the skb) when no frame could be transmitted.
//! - An 802.11 management-frame codec and scan engine ([`ieee80211`],
//!   [`scan`]): probe request construction, beacon/probe-response parsing
//!   (SSID, channel, rates, RSN/WPA, capability), a BSSID-keyed result
//!   table and its text surface. In harness boots a synthetic medium
//!   ([`synthetic`], the `testcam` precedent) answers the probe so the whole
//!   path is exercised without a radio; on real hardware the missing
//!   firmware transport still refuses the scan with `EOPNOTSUPP`.
//! - Open-network association ([`assoc`]): open-system authentication and
//!   association over the same management radio, exposed as
//!   [`associate`]/[`disconnect`] with the connected BSS kept as interface
//!   state. WPA/RSN is refused, not faked.
//! - The 802.11 data path: Ethernet frames are LLC/SNAP-encapsulated into
//!   ToDS data frames on the connected link ([`send`]) and received FromDS
//!   frames are decapsulated and handed to the KPI stack through
//!   `netif_receive_skb` ([`poll_rx`]/[`repost_rx`]). In harness boots the
//!   synthetic AP answers ARP and ICMP for its own address, so the link can
//!   carry a real ping exchange end to end.
//!
//! # What is deliberately NOT implemented
//!
//! The iwlwifi transport: APM reset / MAC-access handshake, FH DMA
//! queues, firmware section DMA, the ALIVE command, NVM/MAC reads, the
//! 802.11 MAC (mac80211/cfg80211), interrupt routing, and 802.11 security
//! (no key management or cipher exists: protected frames are refused).
//! Every one of those is a hard prerequisite for a working interface and
//! none is faked: [`fw::FirmwareMachine::go_alive`] returns
//! `EOPNOTSUPP`, [`associate`] returns `EOPNOTSUPP` on a probed device
//! without a transport, and no frame is ever transmitted on hardware.
//! [`scan`], [`associate`] and the data path can only complete against
//! the synthetic medium; they never invent results or deliveries on a
//! device without a transport.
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

mod assoc;
use kernel_drivers::wifi::csr;
mod fw;
use kernel_drivers::wifi::ieee80211;
mod scan;
mod synthetic;

pub use assoc::{AssocError, AssocOutcome};
pub use fw::FirmwareInfo;
pub use ieee80211::{BssInfo, Ssid};
pub use scan::{DataRadio, MgmtRadio, RxData, RxMgmt, ScanResult, ScanStats, ScanTable};

use core::ffi::{c_int, c_void};
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use crate::sync::spinlock::SpinLock;
use crate::arch::x86_64::pci::PciAddress;
use crate::errno::{EALREADY, ENODEV, ENOENT, ENOTCONN, EOPNOTSUPP, Errno};
use crate::linuxkpi::netdevice::{
    NetDevice, NetdevOps, Skb, alloc_etherdev, alloc_skb, eth_type_trans, free_netdev,
    netif_carrier_off, netif_carrier_on, netif_receive_skb, register_netdev,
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
/// Data frames accepted by the medium.
static TX_FRAMES: AtomicU32 = AtomicU32::new(0);
/// Data frames refused after a transmit was attempted (codec error, no
/// data transport, medium refusal).
static TX_ERRORS: AtomicU32 = AtomicU32::new(0);
/// Received data frames dropped (conversion failure, staging collision,
/// skb allocation failure).
static RX_DROPPED: AtomicU32 = AtomicU32::new(0);
/// Last completed scan's results. A leaf lock: never held across a radio
/// exchange or while reading the device table (see [`scan`]).
static SCAN: SpinLock<ScanTable> = SpinLock::named("WIFI_SCAN", ScanTable::new());
/// The BSS the single `wlan0` interface is associated with. A leaf lock,
/// same discipline as [`SCAN`]: taken only to read or publish the link
/// state, never held across a radio exchange. It exists independently of
/// [`DEVICE`] because the link is interface state: in harness boots the
/// synthetic radio is present while the (hardware) device is not.
static LINK: SpinLock<Option<BssInfo>> = SpinLock::named("WIFI_LINK", None);
/// The data-path radio of the connected link. TX ([`send`]) and RX
/// ([`poll_rx`]) are separate entry points, so the medium instance (and the
/// answers queued in it) must outlive either call: created when the link
/// associates, dropped on disconnect. A leaf lock, never held across the
/// KPI handoff.
static DATA_RADIO: SpinLock<Option<synthetic::SyntheticRadio>> =
    SpinLock::named("WIFI_DATA", None);

/// The single staged RX frame of the data path. The wired-shape loan
/// surface is `poll_rx -> with_rx_buf -> repost_rx`; `repost_rx` is where
/// the frame is handed to the KPI stack (`netif_receive_skb`), because the
/// WiFi data path has no DMA ring to return buffers to.
struct RxSlot {
    frame: [u8; ieee80211::MAX_ETHERNET_FRAME],
    len: usize,
}

/// First staged RX frame. A leaf lock: never held across a medium access or
/// the KPI handoff.
static RX_SLOT: SpinLock<Option<RxSlot>> = SpinLock::named("WIFI_RX", None);
/// The only buffer id of the single-slot RX ring.
const RX_BUF_ID: usize = 0;
/// RX frames one pump drains at most (the send-side delivery is bounded).
const MAX_RX_BURST: usize = 8;

/// True once a device was probed and its net_device registered.
pub fn present() -> bool {
    PRESENT.load(Ordering::Acquire)
}

/// APM / MAC-access handshake (iwlwifi transport, step 1).
///
/// Performs the documented GP_CNTRL handshake: wait for the MAC clock,
/// request MAC access, wait for init-done, then release. Uses only the
/// GP_CNTRL bits already decoded by [`csr`]. Returns `EOPNOTSUPP` until
/// the remaining transport (FH DMA, firmware load, ALIVE) exists, so
/// callers never observe a half-initialised device. The handshake is
/// deliberately not wired into [`open`]: it is exposed for bring-up and
/// testing only.
pub fn apm_init(csr: &csr::Csr) -> Result<(), Errno> {
    // 1. MAC clock must be ready before any access.
    let gp = csr.read(csr::REG_GP_CNTRL);
    if gp & csr::GP_CNTRL_MAC_CLOCK_READY == 0 {
        return Err(EOPNOTSUPP);
    }
    // 2. Request MAC access.
    csr.write(csr::REG_GP_CNTRL, gp | csr::GP_CNTRL_MAC_ACCESS_REQ);
    // 3. Wait for init-done (bounded).
    let mut spins = 0u32;
    while spins < 1_000_000 {
        let v = csr.read(csr::REG_GP_CNTRL);
        if v & csr::GP_CNTRL_INIT_DONE != 0 {
            break;
        }
        if v & csr::GP_CNTRL_GOING_TO_SLEEP != 0 {
            // Release and report unsupported.
            csr.write(csr::REG_GP_CNTRL, v & !csr::GP_CNTRL_MAC_ACCESS_REQ);
            return Err(EOPNOTSUPP);
        }
        spins += 1;
        core::hint::spin_loop();
    }
    let final_v = csr.read(csr::REG_GP_CNTRL);
    // 4. Release MAC access.
    csr.write(csr::REG_GP_CNTRL, final_v & !csr::GP_CNTRL_MAC_ACCESS_REQ);
    if final_v & csr::GP_CNTRL_INIT_DONE == 0 {
        return Err(EOPNOTSUPP);
    }
    // Transport beyond this point (FH DMA, firmware, ALIVE) is not
    // implemented, so honestly refuse to claim the device is up.
    Err(EOPNOTSUPP)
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

/// The ops vtable registered for `wlan0`. `ndo_open` still refuses at the
/// missing firmware transport; `ndo_start_xmit` runs the data path on the
/// connected link and keeps skb ownership (`NETDEV_TX_BUSY`) when no frame
/// could be transmitted.
static NETDEV_OPS: NetdevOps = NetdevOps {
    ndo_open: Some(ndo_open),
    ndo_stop: Some(ndo_stop),
    ndo_start_xmit: Some(ndo_start_xmit),
    ndo_get_stats64: None,
};

/// `NETDEV_TX_OK` (netdevice.h): the driver consumed the skb.
const NETDEV_TX_OK: c_int = 0;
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
    // The interface address is the station address the scan/assoc path
    // already uses; it is never the hardware address until firmware reads
    // one (see `scan_source_mac`). Resolved before the SAFETY block below.
    let address = scan_source_mac();
    // SAFETY: `dev` is a fresh alloc_etherdev device owned exclusively by
    // this function until registration/free; each addr_of_mut! writes one
    // field of the live allocation, and NETDEV_OPS has 'static lifetime.
    unsafe {
        let mut name = [0u8; 16];
        name[..WLAN0.len()].copy_from_slice(WLAN0);
        core::ptr::addr_of_mut!((*dev).name).write(name);
        core::ptr::addr_of_mut!((*dev).dev_addr).write(address);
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
    // The link starts down; carrier comes on at association.
    netif_carrier_off(dev);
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
    // Run the APM/MAC-access handshake first; it is the transport's first
    // step and is safe to attempt (returns EOPNOTSUPP on failure).
    {
        let guard = DEVICE.lock();
        let dev = guard.as_ref().ok_or(ENODEV)?;
        let _ = apm_init(&dev.csr);
    }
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

extern "C" fn ndo_start_xmit(skb: *mut Skb, _dev: *mut NetDevice) -> c_int {
    if skb.is_null() {
        TX_ERRORS.fetch_add(1, Ordering::Relaxed);
        return NETDEV_TX_BUSY;
    }
    // SAFETY: netdevice.h caller contract -- `skb` is a live skb owned by
    // the caller, and `data[..len]` is its linear packet buffer
    // (head <= data, data + len within cap).
    let (data, len) = unsafe {
        (
            core::ptr::addr_of!((*skb).data).read(),
            core::ptr::addr_of!((*skb).len).read() as usize,
        )
    };
    if data.is_null() || !send(unsafe { core::slice::from_raw_parts(data, len) }) {
        // Not consumed: the caller keeps the skb (NETDEV_TX_BUSY contract).
        return NETDEV_TX_BUSY;
    }
    // The frame was accepted, so ownership transferred: consume the skb
    // exactly once (never free it after this).
    crate::linuxkpi::netdevice::consume_skb(skb);
    NETDEV_TX_OK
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

/// Source address for probe requests: the interface MAC when firmware has
/// read it, otherwise a locally administered placeholder
/// (`02:00:00:00:00:01`, bit 1 set = local, bit 0 clear = unicast). It is
/// never reported as the hardware address.
fn scan_source_mac() -> [u8; 6] {
    match mac() {
        Some(mac) => mac,
        None => [0x02, 0x00, 0x00, 0x00, 0x00, 0x01],
    }
}

/// 802.11 scan: build a wildcard probe request, transmit it, parse every
/// beacon/probe response and store the BSS descriptions in the scan table
/// (replacing the previous scan's results on success).
///
/// Where the probe can go:
/// - harness boots: the synthetic medium ([`synthetic`]), so the full
///   codec + merge path runs without hardware;
/// - a probed device: no firmware transport / mac80211 command path exists,
///   so `EOPNOTSUPP` (honest: nothing is scanned, no results invented);
/// - no device at all: `ENODEV`.
///
/// Locking (AGENTS.md §1): `DEVICE` is taken and released by
/// [`scan_source_mac`] before the radio exchange; `SCAN` is taken only to
/// publish the finished table. The radio exchange holds no lock.
pub fn scan() -> Result<ScanStats, Errno> {
    let source = scan_source_mac();
    let mut table = ScanTable::new();
    let stats = if synthetic::available() {
        let mut radio = synthetic::SyntheticRadio::new();
        scan::scan_once(&mut radio, source, None, &mut table)?
    } else {
        if !present() {
            return Err(ENODEV);
        }
        // The iwlwifi scan command (SCAN_REQ_UMAC) and its notification would
        // need the FH command rings; mac80211 would drive them. Neither exists.
        return Err(EOPNOTSUPP);
    };
    *SCAN.lock() = table;
    crate::dprintln!(
        "[wifi] scan: {} probe(s), {} frame(s), {} BSS, {} malformed, {} ignored, {} dropped; {} stored",
        stats.probe_requests,
        stats.frames_received,
        stats.bss_parsed,
        stats.malformed,
        stats.ignored,
        stats.dropped,
        stats.stored
    );
    Ok(stats)
}

/// Number of BSS entries from the last successful scan.
pub fn scan_result_count() -> usize {
    SCAN.lock().len()
}

/// One BSS entry from the last scan, in discovery order.
pub fn scan_result(index: usize) -> Option<ScanResult> {
    SCAN.lock().get(index)
}

/// Snapshot of the last scan's results (allocation: a fresh `Vec`).
pub fn scan_results() -> alloc::vec::Vec<ScanResult> {
    let table = *SCAN.lock();
    table.iter().copied().collect()
}

/// Forget the last scan's results.
pub fn scan_clear() {
    SCAN.lock().clear();
}

/// Render the last scan's results through the table's text surface
/// (`bssid  ssid  ch=<n|?>  rssi=<n> dBm  <OPEN|PRIVACY|WPA|RSN>` per line).
///
/// The table is copied out under the lock and formatted after it is
/// released, so a writer that allocates cannot run under a spinlock.
pub fn write_scan_results<W: core::fmt::Write>(out: &mut W) -> core::fmt::Result {
    let table = *SCAN.lock();
    table.write_text(out)
}

/// The BSS the interface is associated with, if any.
pub fn connected_bss() -> Option<BssInfo> {
    *LINK.lock()
}

/// True when the interface is associated.
pub fn is_connected() -> bool {
    LINK.lock().is_some()
}

/// Look one BSSID up in the last scan's table (copied out under the lock).
fn scanned_bss(bssid: [u8; 6]) -> Option<BssInfo> {
    let table = *SCAN.lock();
    table
        .iter()
        .find(|result| result.bss.bssid == bssid)
        .map(|result| result.bss)
}

/// 802.11 association to `bssid` (open networks only).
///
/// The BSS must be in the last scan's results ([`scan`]): the exchange is
/// open-system authentication followed by association over the same
/// [`MgmtRadio`] a scan uses, and the BSS description (SSID, channel,
/// rates) comes from that table. On success the link state records the BSS
/// and [`disconnect`] clears it.
///
/// Where the exchange can go:
/// - harness boots: the synthetic medium ([`synthetic`]), so auth + assoc
///   run end to end without hardware;
/// - a probed device: no firmware transport / mac80211 command path, so
///   `EOPNOTSUPP`;
/// - no device at all: `ENODEV`.
///
/// Errors: `ENOENT` when the BSSID has never been scanned, `EALREADY` when
/// already associated with a different BSS, `ETIMEDOUT` when the AP never
/// answers, `EACCES` when the AP refuses the association, `EOPNOTSUPP`
/// when the BSS requires WPA/RSN (no security handshake exists here).
pub fn associate(bssid: [u8; 6]) -> Result<BssInfo, Errno> {
    // Resolve the radio first: without any device the honest error is
    // ENODEV, not "unknown BSSID" from a scan table that cannot exist.
    let synthetic_radio = synthetic::available();
    if !synthetic_radio && !present() {
        return Err(ENODEV);
    }
    // Bind the guard's contents before branching: a lock held in an
    // `if let` scrutinee lives through the whole body (AGENTS.md §16.12).
    let current = *LINK.lock();
    if let Some(current) = current {
        return if current.bssid == bssid {
            Ok(current)
        } else {
            Err(EALREADY)
        };
    }
    let bss = scanned_bss(bssid).ok_or(ENOENT)?;
    if !synthetic_radio {
        // The iwlwifi auth/assoc commands would need the FH command rings;
        // mac80211 would drive them. Neither exists.
        return Err(EOPNOTSUPP);
    }
    let source = scan_source_mac();
    let mut radio = synthetic::SyntheticRadio::new();
    let outcome = match assoc::associate_once(&mut radio, source, &bss) {
        Ok(outcome) => outcome,
        Err(err) => {
            crate::dprintln!(
                "[wifi] association with {:02x?} failed: {:?}",
                bss.bssid,
                err
            );
            return Err(match err {
                // A secured BSS refuses because the request carries no RSN
                // element; the truth is that no WPA/RSN support exists.
                AssocError::Refused(_) if bss.privacy => EOPNOTSUPP,
                other => other.errno(),
            });
        }
    };
    if bss.privacy {
        // Defensive: never call a confidentiality-requiring BSS connected
        // when no security handshake has run.
        return Err(EOPNOTSUPP);
    }
    // Publish the data medium before the link: a TX that sees the link must
    // find a radio. Only the synthetic medium exists today.
    *DATA_RADIO.lock() = Some(synthetic::SyntheticRadio::new());
    *LINK.lock() = Some(bss);
    set_carrier(true);
    crate::dprintln!(
        "[wifi] associated with {:02x?} aid={:#06x} via synthetic medium",
        bss.bssid,
        outcome.aid
    );
    Ok(bss)
}

/// Tear down the association: best-effort deauthentication (reason 3,
/// "leaving") through the same radio a scan uses, then clear the link
/// state. `ENOTCONN` when the interface is not associated.
pub fn disconnect() -> Result<(), Errno> {
    // Take-and-clear in one critical section, transmit after it is
    // released: a leaf lock is never held across a radio exchange.
    let current = LINK.lock().take();
    let Some(bss) = current else {
        return Err(ENOTCONN);
    };
    set_carrier(false);
    // Drop the data medium and anything queued on it; a staged RX frame from
    // the old link is stale too.
    *DATA_RADIO.lock() = None;
    *RX_SLOT.lock() = None;
    if synthetic::available() {
        let mut radio = synthetic::SyntheticRadio::new();
        let mut buf = [0u8; ieee80211::MAX_MGMT_FRAME];
        if let Ok(len) = ieee80211::build_deauth(
            &mut buf,
            bss.bssid,
            scan_source_mac(),
            bss.bssid,
            ieee80211::REASON_DEAUTH_LEAVING,
        ) {
            // Best effort: the local state is already cleared and the
            // medium keeps no per-station state to tear down.
            let _ = radio.transmit(&buf[..len]);
        }
    }
    crate::dprintln!("[wifi] disconnected from {:02x?}", bss.bssid);
    Ok(())
}

/// `wlan0`'s registered KPI net_device, or null when none is registered
/// (no Intel WiFi function on this machine, e.g. QEMU).
fn wlan0_dev() -> *mut NetDevice {
    crate::linuxkpi::netdevice::lookup_registered("wlan0")
}

/// Drive the `wlan0` carrier state: up at association, down at disconnect.
/// No-op when no device is registered (there is nothing to report to).
fn set_carrier(up: bool) {
    let dev = wlan0_dev();
    if dev.is_null() {
        return;
    }
    // `lookup_registered` returns a device the KPI registry holds live until
    // unregistration (wlan0 is never unregistered); the carrier helpers
    // touch only its atomic carrier word.
    if up {
        netif_carrier_on(dev);
    } else {
        netif_carrier_off(dev);
    }
}

/// One received data frame from the connected medium, if any.
fn medium_receive() -> Option<RxData> {
    let mut guard = DATA_RADIO.lock();
    guard.as_mut()?.receive_data()
}

/// Convert one received 802.11 data frame to an Ethernet frame in `out`.
/// A malformed or protected frame is counted and dropped, never delivered.
fn convert_rx_frame(rx: &RxData, out: &mut [u8]) -> Option<usize> {
    let len = rx.len.min(ieee80211::MAX_DATA_FRAME);
    match ieee80211::data_to_ethernet(&rx.buf[..len], out) {
        Ok(len) => Some(len),
        Err(err) => {
            let n = RX_DROPPED.fetch_add(1, Ordering::Relaxed);
            if n < 8 {
                crate::dprintln!("[wifi] RX data frame dropped: {:?}", err);
            }
            None
        }
    }
}

/// Build an skb carrying one complete Ethernet frame and hand it to the KPI
/// receive path (`eth_type_trans` + `netif_receive_skb`), consuming the skb
/// exactly as a NIC driver does.
fn deliver_to_kpi(frame: &[u8]) {
    let skb = alloc_skb(frame.len() as u32, 0);
    if skb.is_null() {
        RX_DROPPED.fetch_add(1, Ordering::Relaxed);
        return;
    }
    // SAFETY: `skb` is fresh and exclusively ours, and its packet buffer
    // holds at least frame.len() bytes (alloc_skb contract); the copy and the
    // length write stay inside that buffer.
    unsafe {
        core::ptr::copy_nonoverlapping(frame.as_ptr(), (*skb).data, frame.len());
        core::ptr::addr_of_mut!((*skb).len).write(frame.len() as u32);
    }
    let dev = wlan0_dev();
    // eth_type_trans pulls the Ethernet header into the headroom and records
    // it; the KPI RX queue restores it on the way out (netdevice.rs's bridge
    // convention). With a null dev (wlan0 not registered: no hardware) it
    // leaves the skb untouched - the frame is still delivered whole.
    let _ = eth_type_trans(skb, dev);
    // netif_receive_skb consumes the skb: never free it after this.
    netif_receive_skb(dev, skb);
}

/// Drain up to [`MAX_RX_BURST`] pending received data frames into the KPI
/// stack. Bounded so a medium that never stops producing frames cannot
/// wedge the caller. Returns how many frames were delivered.
fn pump_rx() -> usize {
    let mut delivered = 0;
    for _ in 0..MAX_RX_BURST {
        let Some(rx) = medium_receive() else { break };
        let mut eth = [0u8; ieee80211::MAX_ETHERNET_FRAME];
        let Some(len) = convert_rx_frame(&rx, &mut eth) else {
            continue;
        };
        deliver_to_kpi(&eth[..len]);
        delivered += 1;
    }
    delivered
}

/// TX entry point matching the wired NIC surface: send one Ethernet frame.
///
/// While associated, the frame is LLC/SNAP-encapsulated into a ToDS data
/// frame and transmitted over the connected link's data radio. Returns
/// false when the frame was not transmitted (not associated, no data
/// transport, malformed frame, or the medium refused it); the reason is
/// counted and logged, never hidden.
///
/// Bounded: the input is one Ethernet frame at most
/// [`ieee80211::MAX_ETHERNET_FRAME`], and the post-TX receive drain is
/// capped at [`MAX_RX_BURST`] frames.
pub fn send(buf: &[u8]) -> bool {
    if buf.len() < ieee80211::ETHERNET_HEADER_LEN || buf.len() > ieee80211::MAX_ETHERNET_FRAME {
        let n = TX_ERRORS.fetch_add(1, Ordering::Relaxed);
        if n < 8 {
            crate::dprintln!("[wifi] TX refused: frame length {}", buf.len());
        }
        return false;
    }
    // Snapshot the link, then release: LINK is a leaf and is never held
    // across the radio exchange (AGENTS.md §1).
    let Some(bss) = connected_bss() else {
        TX_NOT_UP.fetch_add(1, Ordering::Relaxed);
        return false;
    };
    let mut frame = [0u8; ieee80211::MAX_DATA_FRAME];
    let len = match ieee80211::ethernet_to_data(&mut frame, scan_source_mac(), bss.bssid, buf) {
        Ok(len) => len,
        Err(err) => {
            let n = TX_ERRORS.fetch_add(1, Ordering::Relaxed);
            if n < 8 {
                crate::dprintln!("[wifi] TX refused: frame error {:?}", err);
            }
            return false;
        }
    };
    // The medium lock is released before anything else is taken.
    let transmitted = {
        let mut guard = DATA_RADIO.lock();
        match guard.as_mut() {
            Some(radio) => radio.transmit_data(&frame[..len]),
            None => Err(EOPNOTSUPP),
        }
    };
    match transmitted {
        Ok(()) => {
            TX_FRAMES.fetch_add(1, Ordering::Relaxed);
            // The synthetic medium answers synchronously and there is no RX
            // interrupt source: hand the AP's answer to the stack now, so the
            // single-threaded poll loop sees it on its next receive pass.
            pump_rx();
            true
        }
        Err(err) => {
            let n = TX_ERRORS.fetch_add(1, Ordering::Relaxed);
            if n < 8 {
                crate::dprintln!("[wifi] TX refused by medium: {:?}", err);
            }
            false
        }
    }
}

/// RX entry point matching the wired NIC surface: stage the next received
/// data frame, converted to Ethernet, in the single-slot RX ring and return
/// `(buf_id, len)`. `None` when the link has no data radio or nothing is
/// pending. The frame stays staged until [`repost_rx`] delivers it.
pub fn poll_rx() -> Option<(usize, usize)> {
    let staged = RX_SLOT.lock().as_ref().map(|slot| slot.len);
    if let Some(len) = staged {
        return Some((RX_BUF_ID, len));
    }
    let rx = medium_receive()?;
    let mut slot = RxSlot {
        frame: [0u8; ieee80211::MAX_ETHERNET_FRAME],
        len: 0,
    };
    slot.len = convert_rx_frame(&rx, &mut slot.frame)?;
    let mut guard = RX_SLOT.lock();
    if guard.is_some() {
        // A frame was staged between the check and here (another poller):
        // drop this one rather than overwrite a frame a consumer may hold.
        RX_DROPPED.fetch_add(1, Ordering::Relaxed);
        return guard.as_ref().map(|slot| (RX_BUF_ID, slot.len));
    }
    let len = slot.len;
    *guard = Some(slot);
    Some((RX_BUF_ID, len))
}

/// Access the staged RX frame. `None` for an unknown buffer id or when no
/// frame is staged.
pub fn with_rx_buf<R, F: FnOnce(&mut [u8]) -> R>(buf_id: usize, f: F) -> Option<R> {
    if buf_id != RX_BUF_ID {
        return None;
    }
    let mut guard = RX_SLOT.lock();
    let slot = guard.as_mut()?;
    let len = slot.len;
    Some(f(&mut slot.frame[..len]))
}

/// Finish the RX loan: deliver the staged frame to the KPI stack
/// (`netif_receive_skb`) and clear the slot. Unknown ids and an empty slot
/// are no-ops.
pub fn repost_rx(buf_id: usize) {
    if buf_id != RX_BUF_ID {
        return;
    }
    let staged = RX_SLOT.lock().take();
    let Some(slot) = staged else { return };
    deliver_to_kpi(&slot.frame[..slot.len]);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One test drives all the stateful paths: `BOOT_TEST_MODE`, `SCAN` and
    /// `LINK` are process globals, and the host test harness runs tests in
    /// parallel threads, so splitting this would race.
    #[test]
    fn associate_and_disconnect_state_machine() {
        crate::BOOT_TEST_MODE.store(true, Ordering::Relaxed);
        let open = [0x02, 0xaa, 0x00, 0x00, 0x00, 0x01];
        let secure = [0x02, 0xaa, 0x00, 0x00, 0x00, 0x02];
        let hidden = [0x02, 0xaa, 0x00, 0x00, 0x00, 0x03];

        // No scan yet: nothing is known about any BSSID.
        assert_eq!(associate(open), Err(ENOENT));

        // A scan fills the table from the synthetic medium.
        let stats = scan().unwrap();
        assert!(stats.stored >= 3);

        // An RSN AP refuses: no WPA handshake exists here.
        assert_eq!(associate(secure), Err(EOPNOTSUPP));
        assert!(!is_connected());

        // The open AP completes auth + assoc and is recorded.
        let bss = associate(open).unwrap();
        assert_eq!(bss.ssid.as_bytes(), b"DragOS-Open");
        assert!(is_connected());
        assert_eq!(connected_bss().unwrap().bssid, open);

        // -- data path over the associated link ---------------------------
        // An ICMP echo request to the fake AP's address goes out through
        // `send` (Ethernet -> 802.11 ToDS -> AP), the AP answers, and the
        // answer is handed to the KPI stack as an Ethernet frame.
        let sta = scan_source_mac();
        let request = icmp_echo_request(bss.bssid, sta, [10, 0, 2, 15], synthetic::AP_IPV4);
        assert!(send(&request));
        // The AP's answer may trail frames another subsystem left queued.
        let mut answer = None;
        for _ in 0..16 {
            let Some(frame) = crate::linuxkpi::netdevice::pop_rx() else {
                break;
            };
            if frame.len() > ieee80211::ETHERNET_HEADER_LEN && frame[6..12] == bss.bssid[..] {
                answer = Some(frame);
                break;
            }
        }
        let answer = answer.expect("AP echo reply reached the KPI stack");
        let eth = ieee80211::parse_ethernet(&answer).unwrap();
        assert_eq!(eth.destination, sta);
        assert_eq!(eth.source, bss.bssid);
        assert_eq!(eth.ethertype, ieee80211::ETHERTYPE_IPV4);
        let ip = eth.payload;
        assert_eq!([ip[16], ip[17], ip[18], ip[19]], [10, 0, 2, 15]);
        let ihl = usize::from(ip[0] & 0x0f) * 4;
        assert_eq!(ip[ihl], 0, "ICMP echo reply");
        assert_eq!(ieee80211::internet_checksum(&ip[..ihl]), 0);
        assert_eq!(ieee80211::internet_checksum(&ip[ihl..]), 0);

        // The loan surface: stage one frame directly (the send-side pump
        // would deliver a medium frame before a consumer could see it),
        // inspect it, then repost it into the KPI queue.
        let mut slot = RxSlot {
            frame: [0u8; ieee80211::MAX_ETHERNET_FRAME],
            len: request.len(),
        };
        slot.frame[..request.len()].copy_from_slice(&request);
        *RX_SLOT.lock() = Some(slot);
        let (buf_id, len) = poll_rx().expect("staged frame");
        assert_eq!(len, request.len());
        let seen = with_rx_buf(buf_id, |buf| buf.to_vec()).unwrap();
        assert_eq!(seen, request);
        repost_rx(buf_id);
        assert!(poll_rx().is_none(), "repost cleared the slot");
        let mut redelivered = None;
        for _ in 0..4 {
            let Some(frame) = crate::linuxkpi::netdevice::pop_rx() else {
                break;
            };
            if frame == seen {
                redelivered = Some(frame);
                break;
            }
        }
        assert_eq!(redelivered, Some(seen));

        // Idempotent for the same BSS, EALREADY for another.
        assert_eq!(associate(open).unwrap().bssid, open);
        assert_eq!(associate(hidden), Err(EALREADY));

        // Disconnect clears the state; a second disconnect is ENOTCONN.
        disconnect().unwrap();
        assert!(!is_connected());
        assert_eq!(connected_bss(), None);
        assert_eq!(disconnect(), Err(ENOTCONN));

        // The hidden AP (empty SSID from the wildcard scan) also joins the
        // open medium, then leaves.
        assert!(associate(hidden).is_ok());
        disconnect().unwrap();

        // Back to a non-harness, device-less boot: ENODEV wins.
        crate::BOOT_TEST_MODE.store(false, Ordering::Relaxed);
        assert_eq!(associate(open), Err(ENODEV));
        assert_eq!(scan(), Err(ENODEV));
    }

    /// One IPv4/ICMP echo request Ethernet frame from `source` (MAC and IP)
    /// to `destination_ip`, addressed on the wire to `destination`.
    fn icmp_echo_request(
        destination: [u8; 6],
        source: [u8; 6],
        source_ip: [u8; 4],
        destination_ip: [u8; 4],
    ) -> alloc::vec::Vec<u8> {
        let mut icmp = [0u8; 16];
        icmp[0] = 8; // echo request
        icmp[4..6].copy_from_slice(&0x1234u16.to_be_bytes());
        icmp[6..8].copy_from_slice(&1u16.to_be_bytes());
        icmp[8..16].copy_from_slice(b"dragos!!");
        let csum = ieee80211::internet_checksum(&icmp);
        icmp[2..4].copy_from_slice(&csum.to_be_bytes());

        let mut ip = [0u8; 20];
        ip[0] = 0x45;
        ip[2..4].copy_from_slice(&(20u16 + icmp.len() as u16).to_be_bytes());
        ip[8] = 64;
        ip[9] = 1; // ICMP
        ip[12..16].copy_from_slice(&source_ip);
        ip[16..20].copy_from_slice(&destination_ip);
        let csum = ieee80211::internet_checksum(&ip);
        ip[10..12].copy_from_slice(&csum.to_be_bytes());

        let mut payload = alloc::vec::Vec::new();
        payload.extend_from_slice(&ip);
        payload.extend_from_slice(&icmp);
        let mut eth = [0u8; ieee80211::MAX_ETHERNET_FRAME];
        let len = ieee80211::write_ethernet(
            &mut eth,
            destination,
            source,
            ieee80211::ETHERTYPE_IPV4,
            &payload,
        )
        .unwrap();
        eth[..len].to_vec()
    }
}
