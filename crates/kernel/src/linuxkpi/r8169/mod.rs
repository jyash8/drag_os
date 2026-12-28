//! Rust-side glue for the vendored Linux r8169 driver (`linux-src/`):
//! registration, PCI claim, IRQ routing, runtime PM, MDIO/PHY and ethtool
//! shims. The driver source under `linux-src/` is never edited.

#![cfg(feature = "oracle-r8169")]

use core::ffi::{c_char, c_int, c_uint, c_void};
use core::sync::atomic::{AtomicBool, Ordering};

use alloc::boxed::Box;
use alloc::vec::Vec;

use crate::linuxkpi::netdevice::NetDevice;
use crate::sync::spinlock::SpinLock;

/// Realtek PCI vendor id (`10ec`), the vendor of every device the
/// vendored driver's PCI table binds.
pub const REALTEK_VENDOR_ID: u16 = 0x10ec;

/// Realtek device ids in r8169's PCI table (Realtek-vendor entries).
const R8169_DEVICE_IDS: &[u16] = &[
    0x2502, 0x2600, 0x8129, 0x8136, 0x8161, 0x8162, 0x8167, 0x8168, 0x8169, 0x8125,
    0x8126, 0x3000,
];

const KPI_IRQ_VECTOR_FIRST: u32 = 0x50;
const KPI_IRQ_VECTOR_COUNT: u32 = 8;
const NO_GSI: u32 = 0xFF;
const EINVAL: c_int = 22;
const ENODEV: c_int = 19;

static REGISTERED: AtomicBool = AtomicBool::new(false);

// SAFETY: these are the entry points emitted by the build adapter macro
// in `include/linux/r8169_kpi_ext.h`; they call pci_register_driver /
// pci_unregister_driver on the driver's static struct.
unsafe extern "C" {
    fn __kpi_module_init_rtl8169_pci_driver() -> c_int;
    fn __kpi_module_exit_rtl8169_pci_driver();
}

/// True when `(vendor, device)` is one of the Realtek NICs r8169 binds.
pub fn matches(vendor: u16, device: u16) -> bool {
    vendor == REALTEK_VENDOR_ID && R8169_DEVICE_IDS.contains(&device)
}

/// Register the Linux r8169 PCI driver. Idempotent.
pub fn register() -> c_int {
    if REGISTERED.swap(true, Ordering::AcqRel) {
        return 0;
    }
    // SAFETY: no arguments; runs once on the boot thread before PCI scan.
    let rc = unsafe { __kpi_module_init_rtl8169_pci_driver() };
    if rc != 0 {
        REGISTERED.store(false, Ordering::Release);
    }
    rc
}

/// Unregister the driver (no caller in tree yet).
pub fn unregister() -> c_int {
    if !REGISTERED.swap(false, Ordering::AcqRel) {
        return 0;
    }
    // SAFETY: registered above; single-threaded module unload shape.
    unsafe { __kpi_module_exit_rtl8169_pci_driver() };
    0
}

fn r8169_address() -> Option<crate::arch::x86_64::pci::PciAddress> {
    for id in R8169_DEVICE_IDS {
        if let Some(addr) = crate::arch::x86_64::pci::find_device(REALTEK_VENDOR_ID, *id) {
            return Some(addr);
        }
    }
    None
}

fn bdf_of(addr: crate::arch::x86_64::pci::PciAddress) -> u32 {
    ((addr.bus as u32) << 16) | ((addr.device as u32) << 8) | addr.function as u32
}

fn r8169_netdev() -> *mut NetDevice {
    match r8169_address() {
        Some(addr) => crate::linuxkpi::netdevice::lookup_registered_pci(bdf_of(addr)),
        None => core::ptr::null_mut(),
    }
}

pub fn present() -> bool {
    r8169_address().is_some()
}

pub fn open() -> c_int {
    let dev = r8169_netdev();
    if dev.is_null() {
        return -ENODEV;
    }
    if crate::linuxkpi::netdevice::netif_running(dev) != 0 {
        return 0;
    }
    let rc = crate::linuxkpi::netdevice::ndo_open(dev);
    crate::println!("[kpi-r8169] ndo_open rc={rc}");
    rc
}

fn intx_gsi(addr: crate::arch::x86_64::pci::PciAddress) -> u32 {
    // SAFETY: config-space read on a present function.
    let pin_line = unsafe { addr.read_config_u32(0x3C) };
    let line = (pin_line & 0xFF) as u8;
    let pin = ((pin_line >> 8) & 0xFF) as u8;
    if pin != 0 && line != 0 && line != 0xFF {
        u32::from(line)
    } else {
        NO_GSI
    }
}

/// Route the r8169 INTx line to its KPI vector, opening the netdev first
/// while the IOAPIC line is masked (same order as e1000::route_irq).
pub fn route_irq() {
    let Some(addr) = r8169_address() else {
        return;
    };
    let gsi = intx_gsi(addr);
    if gsi == NO_GSI {
        return;
    }
    let dev = r8169_netdev();
    if dev.is_null() {
        return;
    }
    // SAFETY: live registered device; scalar field read.
    let vector = unsafe { core::ptr::addr_of!((*dev).irq).read() };
    if vector < KPI_IRQ_VECTOR_FIRST || vector >= KPI_IRQ_VECTOR_FIRST + KPI_IRQ_VECTOR_COUNT {
        crate::dprintln!(
            "[kpi-r8169] netdev irq={vector} not a KPI pool vector; not routing gsi={gsi}"
        );
        return;
    }
    let max_entries = crate::arch::x86_64::ioapic::ioapic_max_redirection_entries();
    if gsi >= max_entries {
        crate::dprintln!("[kpi-r8169] intx gsi={gsi} out of range (maxr={max_entries})");
        return;
    }
    <crate::arch::Current as crate::arch::Arch>::irq_mask(gsi);
    let open_rc = open();
    if open_rc != 0 {
        crate::dprintln!("[kpi-r8169] not routing gsi={gsi}: ndo_open rc={open_rc}");
        return;
    }
    let destination = crate::arch::x86_64::apic::lapic_id() as u8;
    let entry = crate::arch::x86_64::ioapic::RedirectionEntry {
        vector: vector as u8,
        delivery_mode: crate::arch::x86_64::ioapic::DeliveryMode::Fixed,
        dest_mode: crate::arch::x86_64::ioapic::DestinationMode::Physical,
        polarity: crate::arch::x86_64::ioapic::Polarity::ActiveLow,
        trigger_mode: crate::arch::x86_64::ioapic::TriggerMode::Level,
        masked: false,
        destination,
    };
    crate::arch::x86_64::ioapic::ioapic_set_redirection(gsi as u8, entry);
    let back = crate::arch::x86_64::ioapic::ioapic_get_redirection(gsi as u8);
    if back.vector == vector as u8 && !back.masked {
        crate::println!("[kpi-r8169] intx routed gsi={gsi} vec={vector:#x}");
    } else {
        <crate::arch::Current as crate::arch::Arch>::irq_mask(gsi);
        crate::dprintln!("[kpi-r8169] intx route verify failed gsi={gsi} (got {back:?}); poll only");
    }
}

// ---------------------------------------------------------------------------
// Runtime PM (include/linux/pm_runtime.h)
// ---------------------------------------------------------------------------

static PM_STATES: SpinLock<Vec<PmState>> = SpinLock::named("R8169_PM", Vec::new());
const MAX_PM_DEVICES: usize = 16;

struct PmState {
    dev: usize,
    enabled: bool,
    usage: u32,
    forbid: bool,
    use_autosuspend: bool,
    autosuspend_delay_ms: i32,
    last_busy: u64,
}

impl PmState {
    fn new(dev: usize) -> Self {
        Self {
            dev,
            enabled: false,
            usage: 1,
            forbid: false,
            use_autosuspend: false,
            autosuspend_delay_ms: 0,
            last_busy: 0,
        }
    }
}

fn pm_with(dev: *mut c_void, f: impl FnOnce(&mut PmState)) {
    if dev.is_null() {
        return;
    }
    let key = dev as usize;
    let mut states = PM_STATES.lock();
    if let Some(state) = states.iter_mut().find(|s| s.dev == key) {
        f(state);
        return;
    }
    let mut state = PmState::new(key);
    f(&mut state);
    if states.len() < MAX_PM_DEVICES {
        states.push(state);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn pm_runtime_enable(dev: *mut c_void) {
    pm_with(dev, |s| s.enabled = true);
}

#[unsafe(no_mangle)]
pub extern "C" fn pm_runtime_disable(dev: *mut c_void) {
    pm_with(dev, |s| {
        s.enabled = false;
        s.usage = 0;
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn pm_runtime_get_noresume(dev: *mut c_void) {
    pm_with(dev, |s| s.usage = s.usage.saturating_add(1));
}

#[unsafe(no_mangle)]
pub extern "C" fn pm_runtime_put_noidle(dev: *mut c_void) {
    pm_with(dev, |s| s.usage = s.usage.saturating_sub(1));
}

#[unsafe(no_mangle)]
pub extern "C" fn pm_runtime_get_sync(dev: *mut c_void) -> c_int {
    pm_with(dev, |s| s.usage = s.usage.saturating_add(1));
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn pm_runtime_resume_and_get(dev: *mut c_void) -> c_int {
    pm_with(dev, |s| s.usage = s.usage.saturating_add(1));
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn pm_runtime_put_sync(dev: *mut c_void) -> c_int {
    pm_with(dev, |s| s.usage = s.usage.saturating_sub(1));
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn pm_runtime_mark_last_busy(dev: *mut c_void) {
    pm_with(dev, |s| s.last_busy = s.last_busy.wrapping_add(1));
}

#[unsafe(no_mangle)]
pub extern "C" fn pm_runtime_put_autosuspend(dev: *mut c_void) {
    pm_with(dev, |s| s.usage = s.usage.saturating_sub(1));
}

#[unsafe(no_mangle)]
pub extern "C" fn pm_runtime_set_autosuspend_delay(dev: *mut c_void, ms: c_int) {
    pm_with(dev, |s| s.autosuspend_delay_ms = ms);
}

#[unsafe(no_mangle)]
pub extern "C" fn pm_runtime_use_autosuspend(dev: *mut c_void) {
    pm_with(dev, |s| s.use_autosuspend = true);
}

#[unsafe(no_mangle)]
pub extern "C" fn pm_runtime_dont_use_autosuspend(dev: *mut c_void) {
    pm_with(dev, |s| s.use_autosuspend = false);
}

#[unsafe(no_mangle)]
pub extern "C" fn pm_runtime_put_sync_suspend(dev: *mut c_void) {
    pm_with(dev, |s| s.usage = s.usage.saturating_sub(1));
}

#[unsafe(no_mangle)]
pub extern "C" fn pm_runtime_forbid(dev: *mut c_void) {
    pm_with(dev, |s| s.forbid = true);
}

#[unsafe(no_mangle)]
pub extern "C" fn pm_runtime_allow(dev: *mut c_void) {
    pm_with(dev, |s| s.forbid = false);
}

#[unsafe(no_mangle)]
pub extern "C" fn pm_request_resume(_dev: *mut c_void) -> c_int {
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn pm_runtime_idle(_dev: *mut c_void) -> c_int {
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn pm_runtime_active(dev: *mut c_void) -> bool {
    if dev.is_null() {
        return false;
    }
    // No runtime suspend transition is implemented yet: the device stays
    // active once enabled and powered.
    true
}

#[unsafe(no_mangle)]
pub extern "C" fn pm_schedule_suspend(_dev: *mut c_void, _delay: c_uint) -> c_int {
    0
}

// ---------------------------------------------------------------------------
// MDIO bus / PHY / ethtool shims (include/linux/phy.h, ethtool.h)
// ---------------------------------------------------------------------------

#[repr(C)]
pub struct MiiBus {
    name: *const c_char,
    id: [u8; 64],
    priv_: *mut c_void,
    parent: *mut c_void,
    phy_mask: u32,
    irq: [c_int; 32],
    read: Option<unsafe extern "C" fn(*mut MiiBus, c_int, c_int) -> c_int>,
    write: Option<unsafe extern "C" fn(*mut MiiBus, c_int, c_int, u16) -> c_int>,
}

const _: () = {
    assert!(core::mem::size_of::<MiiBus>() == 240);
    assert!(core::mem::offset_of!(MiiBus, id) == 8);
    assert!(core::mem::offset_of!(MiiBus, priv_) == 72);
    assert!(core::mem::offset_of!(MiiBus, parent) == 80);
    assert!(core::mem::offset_of!(MiiBus, phy_mask) == 88);
    assert!(core::mem::offset_of!(MiiBus, irq) == 92);
    assert!(core::mem::offset_of!(MiiBus, read) == 224);
    assert!(core::mem::offset_of!(MiiBus, write) == 232);
};

#[repr(C)]
pub struct PhyMdio {
    addr: c_int,
}

#[repr(C)]
pub struct PhyDevice {
    speed: c_int,
    duplex: c_int,
    link: c_int,
    autoneg: c_int,
    phy_id: u32,
    mdio_addr: c_int,
    bus: *mut MiiBus,
    drv: *const c_void,
    mac_managed_pm: bool,
    priv_: *mut c_void,
    advertising: [u64; 2],
    supported: [u64; 2],
    lp_advertising: [u64; 2],
    mdio: PhyMdio,
}

const _: () = {
    assert!(core::mem::size_of::<PhyDevice>() == 112);
    assert!(core::mem::offset_of!(PhyDevice, phy_id) == 16);
    assert!(core::mem::offset_of!(PhyDevice, bus) == 24);
    assert!(core::mem::offset_of!(PhyDevice, drv) == 32);
    assert!(core::mem::offset_of!(PhyDevice, mac_managed_pm) == 40);
    assert!(core::mem::offset_of!(PhyDevice, advertising) == 56);
    assert!(core::mem::offset_of!(PhyDevice, mdio) == 104);
};

#[repr(C)]
pub struct EthtoolKeee {
    supported: [u32; 2],
    advertised: [u32; 2],
    lp_advertised: [u32; 2],
    tx_lpi_timer: u32,
    tx_lpi_enabled: bool,
    eee_active: bool,
    eee_enabled: bool,
}

#[repr(C)]
pub struct EthtoolLinkSettings {
    cmd: u32,
    speed: u32,
    duplex: u8,
    port: u8,
    phy_address: u8,
    transceiver: u8,
    autoneg: u8,
    mdio_support: u8,
    eth_tp_mdix: u8,
    eth_tp_mdix_ctrl: u8,
    link_mode_masks_nwords: i8,
    master_slave_cfg: u8,
    master_slave_state: u8,
    rate_matching: u8,
    reserved: [u32; 7],
}

#[repr(C)]
pub struct EthtoolLinkModeMasks {
    supported: [u64; 2],
    advertising: [u64; 2],
    lp_advertising: [u64; 2],
}

#[repr(C)]
pub struct EthtoolLinkKs {
    base: EthtoolLinkSettings,
    link_modes: EthtoolLinkModeMasks,
}

const _: () = {
    assert!(core::mem::size_of::<EthtoolKeee>() == 32);
    assert!(core::mem::size_of::<EthtoolLinkSettings>() == 48);
    assert!(core::mem::size_of::<EthtoolLinkKs>() == 96);
};

/// (bus address, phy_device pointer).
static PHY_BY_BUS: SpinLock<Vec<(usize, usize)>> = SpinLock::named("R8169_PHY", Vec::new());
/// (net_device address, phy_device pointer, link handler pointer).
static PHY_LINKS: SpinLock<Vec<(usize, usize, usize)>> = SpinLock::named("R8169_PHYLINK", Vec::new());

/// `struct mii_bus *devm_mdiobus_alloc(struct device *d)`
#[unsafe(no_mangle)]
pub extern "C" fn devm_mdiobus_alloc(dev: *mut c_void) -> *mut MiiBus {
    if dev.is_null() {
        return core::ptr::null_mut();
    }
    let ptr = crate::linuxkpi::devres::devm_kcalloc(
        dev,
        1,
        core::mem::size_of::<MiiBus>(),
        ::linuxkpi::GFP_KERNEL,
    );
    ptr as *mut MiiBus
}

/// `int devm_mdiobus_register(struct device *d, struct mii_bus *b)`
#[unsafe(no_mangle)]
pub extern "C" fn devm_mdiobus_register(_dev: *mut c_void, bus: *mut MiiBus) -> c_int {
    if bus.is_null() {
        return -EINVAL;
    }
    0
}

/// `struct phy_device *mdiobus_get_phy(struct mii_bus *b, int addr)`
#[unsafe(no_mangle)]
pub extern "C" fn mdiobus_get_phy(bus: *mut MiiBus, addr: c_int) -> *mut PhyDevice {
    if bus.is_null() || addr < 0 {
        return core::ptr::null_mut();
    }
    let key = bus as usize;
    {
        let table = PHY_BY_BUS.lock();
        if let Some((_, phy)) = table.iter().find(|(b, _)| *b == key) {
            return *phy as *mut PhyDevice;
        }
    }
    let mut phy = Box::new(PhyDevice {
        speed: -1,
        duplex: 0xff,
        link: 0,
        autoneg: 1,
        phy_id: 0,
        mdio_addr: addr,
        bus,
        // Non-NULL dedicated-PHY sentinel: the KPI has no phy_driver model.
        drv: 1 as *const c_void,
        mac_managed_pm: false,
        priv_: core::ptr::null_mut(),
        advertising: [0; 2],
        supported: [0; 2],
        lp_advertising: [0; 2],
        mdio: PhyMdio { addr },
    });
    // Read the real PHY id through the driver's MDIO callbacks when the
    // bus is live.
    // SAFETY: `bus` is a live mii_bus; `read` was set by r8169_mdio_register.
    unsafe {
        if let Some(read) = (*bus).read {
            let hi = read(bus, addr, 2);
            let lo = read(bus, addr, 3);
            if hi >= 0 && lo >= 0 {
                phy.phy_id = (((hi as u32) & 0xffff) << 16) | ((lo as u32) & 0xffff);
            }
        }
    }
    let ptr = Box::into_raw(phy);
    let mut table = PHY_BY_BUS.lock();
    if table.len() < 16 {
        table.push((key, ptr as usize));
    }
    ptr
}

fn phy_of(dev: *mut NetDevice) -> *mut PhyDevice {
    if dev.is_null() {
        return core::ptr::null_mut();
    }
    let links = PHY_LINKS.lock();
    links
        .iter()
        .find(|(d, _, _)| *d == dev as usize)
        .map(|(_, p, _)| *p as *mut PhyDevice)
        .unwrap_or(core::ptr::null_mut())
}

/// `int phy_connect_direct(struct net_device *, struct phy_device *,
/// void (*handler)(struct net_device *), phy_interface_t)`
#[unsafe(no_mangle)]
pub extern "C" fn phy_connect_direct(
    dev: *mut NetDevice,
    phy: *mut PhyDevice,
    handler: Option<unsafe extern "C" fn(*mut NetDevice)>,
    _iface: c_int,
) -> c_int {
    if dev.is_null() || phy.is_null() {
        return -EINVAL;
    }
    let key = dev as usize;
    let mut links = PHY_LINKS.lock();
    let entry = (key, phy as usize, handler.map_or(0, |h| h as usize));
    if let Some(slot) = links.iter_mut().find(|(d, _, _)| *d == key) {
        *slot = entry;
    } else if links.len() < 16 {
        links.push(entry);
    } else {
        return -ENODEV;
    }
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn phy_ethtool_get_eee(phy: *mut PhyDevice, eee: *mut EthtoolKeee) -> c_int {
    if phy.is_null() || eee.is_null() {
        return -EINVAL;
    }
    // SAFETY: valid C pointers; clear capabilities the KPI has no PHY
    // register model for.
    unsafe {
        (*eee).supported = [0; 2];
        (*eee).advertised = [0; 2];
        (*eee).lp_advertised = [0; 2];
        (*eee).eee_active = false;
        (*eee).eee_enabled = false;
        (*eee).tx_lpi_enabled = false;
    }
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn phy_ethtool_set_eee(phy: *mut PhyDevice, eee: *mut EthtoolKeee) -> c_int {
    if phy.is_null() || eee.is_null() {
        return -EINVAL;
    }
    // SAFETY: valid C pointer; record the requested LPI flag.
    unsafe {
        (*eee).eee_enabled = (*eee).tx_lpi_enabled;
        (*eee).eee_active = (*eee).tx_lpi_enabled;
    }
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn phy_get_pause(phy: *mut PhyDevice, tx: *mut bool, rx: *mut bool) {
    if phy.is_null() {
        return;
    }
    let mut tx_pause = false;
    let mut rx_pause = false;
    // SAFETY: `phy` is live; read MII_ADVERTISE through the bus callback.
    unsafe {
        if let Some(read) = (*((*phy).bus)).read {
            let adv = read((*phy).bus, (*phy).mdio.addr, 4);
            if adv >= 0 {
                let bits = adv as u16;
                tx_pause = bits & (1 << 10) != 0;
                rx_pause = bits & (1 << 10) != 0 || bits & (1 << 11) != 0;
            }
        }
        if !tx.is_null() {
            *tx = tx_pause;
        }
        if !rx.is_null() {
            *rx = rx_pause;
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn phy_set_asym_pause(phy: *mut PhyDevice, rx: bool, tx: bool) {
    if phy.is_null() {
        return;
    }
    // SAFETY: live phy/bus; update MII_ADVERTISE pause bits.
    unsafe {
        let bus = (*phy).bus;
        if bus.is_null() {
            return;
        }
        let addr = (*phy).mdio.addr;
        let (Some(read), Some(write)) = ((*bus).read, (*bus).write) else {
            return;
        };
        let adv = read(bus, addr, 4);
        if adv < 0 {
            return;
        }
        let mut bits = adv as u16 & !((1 << 10) | (1 << 11));
        if rx && tx {
            bits |= 1 << 10;
        } else if rx || tx {
            bits |= 1 << 11;
        }
        let _ = write(bus, addr, 4, bits);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn phy_ethtool_nway_reset(dev: *mut NetDevice) -> c_int {
    let phy = phy_of(dev);
    if phy.is_null() {
        return -ENODEV;
    }
    // SAFETY: live phy/bus; restart autonegotiation in BMCR.
    unsafe {
        let bus = (*phy).bus;
        if bus.is_null() {
            return 0;
        }
        if let (Some(read), Some(write)) = ((*bus).read, (*bus).write) {
            let addr = (*phy).mdio.addr;
            let bmcr = read(bus, addr, 0);
            if bmcr >= 0 {
                let _ = write(bus, addr, 0, (bmcr as u16) | 0x1000 | 0x0200);
            }
        }
    }
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn phy_ethtool_get_link_ksettings(
    dev: *mut NetDevice,
    cmd: *mut EthtoolLinkKs,
) -> c_int {
    if cmd.is_null() {
        return -EINVAL;
    }
    let phy = phy_of(dev);
    if phy.is_null() {
        return -ENODEV;
    }
    // SAFETY: live phy; copy the fields the r8169 ethtool path reads.
    unsafe {
        (*cmd).base.speed = (*phy).speed as u32;
        (*cmd).base.duplex = (*phy).duplex as u8;
        (*cmd).base.autoneg = (*phy).autoneg as u8;
        (*cmd).base.link_mode_masks_nwords = 2;
        (*cmd).link_modes.supported = (*phy).supported;
        (*cmd).link_modes.advertising = (*phy).advertising;
        (*cmd).link_modes.lp_advertising = (*phy).lp_advertising;
    }
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn phy_ethtool_set_link_ksettings(
    dev: *mut NetDevice,
    cmd: *const EthtoolLinkKs,
) -> c_int {
    if cmd.is_null() {
        return -EINVAL;
    }
    let phy = phy_of(dev);
    if phy.is_null() {
        return -ENODEV;
    }
    // SAFETY: live phy and valid const C pointer.
    unsafe {
        (*phy).speed = (*cmd).base.speed as c_int;
        (*phy).duplex = (*cmd).base.duplex as c_int;
        (*phy).autoneg = (*cmd).base.autoneg as c_int;
        (*phy).advertising = (*cmd).link_modes.advertising;
    }
    0
}
