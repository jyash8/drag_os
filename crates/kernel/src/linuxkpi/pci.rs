//! Kernel-side definitions for `include/linux/pci.h`:
//! `pci_register_driver` / `pci_unregister_driver` over a bounded
//! in-kernel driver registry.
//!
//! # What is real here, and what is deliberately not (yet)
//!
//! Real: registration identity. A successful `pci_register_driver`
//! records the `struct pci_driver *` (and a snapshot of its `name`
//! pointer) in a fixed-capacity registry; `pci_unregister_driver`
//! removes it. That is the whole of the current contract.
//!
//! Deliberately absent: **probe dispatch**. No PCI bus enumeration
//! exists in the kernel yet (there is no device list to match
//! `id_table` entries against), so no driver's `probe`/`remove`
//! callback is ever invoked by this module — not at registration, not
//! ever, until the parent lands enumeration (future work, presumably a
//! PCI core under `drivers/pci` or kernel `fs`/probe code) plus a
//! match/probe loop that snapshots registry entries, drops the
//! registry lock (see lock-order note below), and only then calls
//! driver callbacks. A registered driver here is therefore *known to
//! the KPI*, not yet reachable by any bus — the same identity-only
//! stance `netdevice.rs` takes for `register_netdev`.
//!
//! Also absent, because the header deliberately does not declare them
//! ("BAR accessors, drvdata helpers and enable/disable entry points
//! are deliberately not declared yet", pci.h): there is **no**
//! `pci_set_drvdata`/`pci_get_drvdata` (nor any other drvdata helper)
//! here. `struct pci_dev` in the header has no drvdata field to store
//! into, and inventing side storage without a declared signature to
//! match would only have to be undone. `PRINTK_PCI.md` records this as
//! a parent future-work item against a grown header.
//!
//! # Registry semantics (choices pinned here where the header is silent)
//!
//! Signatures match pci.h byte-for-byte (`int` = `c_int`,
//! `struct pci_driver *` = `*mut PciDriver`):
//!
//! - `pci_register_driver(NULL)` returns `-EINVAL`.
//! - Registering the same `struct pci_driver *` twice returns
//!   `-EEXIST` and leaves the existing entry untouched. (The header
//!   says only "0 or a negative errno"; same-pointer double
//!   registration is the case Linux treats as an error, and `-EEXIST`
//!   is the errno `netdevice.rs` pins for its duplicate-registration
//!   cases.) Two *distinct* driver structs that happen to share a
//!   `name` are **not** rejected here — the name is recorded for
//!   diagnostics/future matching only, and name uniqueness is not
//!   enforced at this stage.
//! - Registry full (`MAX_PCI_DRIVERS`, 16) returns `-ENOMEM` rather
//!   than panicking: registration has an errno channel (the header
//!   promises one), so exhaustion is a reportable error to the caller,
//!   in line with `netdevice.rs`'s `register_netdev` errno style
//!   (errno numbers below are copied from there). Note the registry is
//!   a `Vec` that grows by allocation (capacity 16 crosses three
//!   growth steps); a heap allocation failure inside `push` would
//!   still abort via `alloc`'s failure handling — `-ENOMEM` covers the
//!   logical bound, which is the exhaustion a driver can provoke.
//! - `pci_unregister_driver(NULL)` and unregistering a driver that is
//!   not registered **panic**: the return type is `void` (no error
//!   channel — the same reasoning as `dma.rs`'s void streaming calls
//!   and `netdevice.rs`'s `unregister_netdev`, both of which panic on
//!   misuse rather than silently succeeding).
//! - The stored `name` is the pointer value read from the driver
//!   struct **at registration time** (a snapshot, not a copy of the
//!   string and not a live view): mutating `driver->name` afterwards
//!   does not update the registry entry.
//!
//! # Locking (AGENTS.md §1/§2)
//!
//! `PCI_DRIVERS` is a leaf `SpinLock`: taken standalone for the
//! duration of one registry scan/insert/remove, never held while
//! acquiring any other lock, and never held across a driver callback
//! (none are called at all yet — the future probe loop must snapshot
//! entries and drop this lock before invoking `probe`, or a driver
//! that registers/unregisters from its own probe would self-deadlock
//! on this non-reentrant spinlock). Callers must not invoke these
//! entry points while holding `SCHEDULER`, `CPUS[k]`, a wait-queue
//! lock, `process.lock()`, `FRAME_ALLOCATOR`, or `mm_lock` — the
//! registry lock ranks below all of them and is only ever taken alone.
//! The hold is a short bounded scan (<= 16 entries), so the irqsave
//! masking `SpinLock::lock` applies is within the §2 budget.
//!
//! # Caller contract
//!
//! `driver` must address a live, fully-initialised `struct pci_driver`
//! for the duration of the call (the `name` field is read during
//! registration) and must remain live, with a stable `name` pointer,
//! until `pci_unregister_driver` removes it — the registry stores the
//! raw pointer, exactly as a C registry would. Registration must not
//! race mutation of the struct's fields.

use core::ffi::{c_char, c_int, c_void};
use core::sync::atomic::{AtomicUsize, Ordering};

use alloc::vec::Vec;

use crate::sync::spinlock::SpinLock;

/// Mirror of `struct dev_pm_info` (device.h subset): the wakeup state the
/// device model keeps per device. Linux stores both as bitfields; the KPI
/// uses `bool`s (device.h documents the divergence).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct DevPmInfo {
    pub can_wakeup: bool,
    pub wakeup_enabled: bool,
}

/// Mirror of `struct device` (device.h subset), embedded in `PciDev` at
/// offset 16. `init_name`/`parent`/`driver_data` are NULL until the device
/// model fills them; `power` starts with wakeup disabled.
#[repr(C)]
#[derive(Debug)]
pub struct Device {
    pub init_name: *const c_char,
    pub parent: *mut Device,
    pub driver_data: *mut c_void,
    pub power: DevPmInfo,
}

/// Mirror of `struct device_driver` (device.h subset), embedded in
/// `PciDriver`. `pm` is `const struct dev_pm_ops *`, kept opaque: Rust
/// never calls through it.
#[repr(C)]
#[derive(Debug)]
pub struct DeviceDriver {
    pub name: *const c_char,
    pub pm: *const c_void,
}

/// Mirror of `struct pci_dev` (pci.h), field-for-field. The header
/// warns this skeleton is NOT layout-compatible with upstream Linux's
/// `struct pci_dev` and is unpinned there; the asserts below pin it
/// to *this* header only, and must be revisited if the header grows.
#[repr(C)]
#[derive(Debug)]
pub struct PciDev {
    pub vendor: u16,
    pub device: u16,
    pub class_code: u32,
    /// (bus << 16) | (device << 8) | function — see pci.h.
    pub bdf: u32,
    /// Embedded device-model object (`&pdev->dev` is a `struct device *`).
    pub dev: Device,
    /// KPI IDT vector request_irq() receives (see linuxkpi/irq.rs);
    /// 0 when the pool is exhausted.
    pub irq: u32,
    /// PCI revision (low byte of the class word, config 0x08).
    pub revision: u8,
    /// Subsystem ids (config 0x2C).
    pub subsystem_vendor: u16,
    pub subsystem_device: u16,
    /// PCI devfn packed as `(device << 3) | function` (Linux `pdev->devfn`).
    pub devfn: u32,
    /// Config space size in bytes (256 legacy PCI / 4096 PCIe).
    pub cfg_size: i32,
    pub bus: *mut c_void,
    pub multifunction: u8,
}

/// Mirror of `struct pci_device_id` (pci.h), field-for-field.
/// `unsigned long driver_data` is LP64 `usize` on this target.
#[repr(C)]
#[derive(Debug)]
pub struct PciDeviceId {
    pub vendor: u32,
    pub device: u32,
    pub subvendor: u32,
    pub subclass: u32,
    pub class: u32,
    pub driver_data: usize,
}

/// `int (*probe)(struct pci_dev *, const struct pci_device_id *)`
/// (pci.h). Stored in `PciDriver` as an `Option` so a NULL C callback
/// has a faithful Rust representation at the same size.
pub type PciProbeFn = extern "C" fn(*mut PciDev, *const PciDeviceId) -> c_int;

/// `void (*remove)(struct pci_dev *)` (pci.h); see `PciProbeFn`.
pub type PciRemoveFn = extern "C" fn(*mut PciDev);

/// Mirror of `struct pci_driver` (pci.h), field-for-field. The two
/// callback fields are `Option<extern "C" fn(...)>`: same size and
/// alignment as the C function pointers (asserted below), with `None`
/// representing NULL.
#[repr(C)]
pub struct PciDriver {
    pub name: *const c_char,
    pub id_table: *const PciDeviceId,
    pub probe: Option<PciProbeFn>,
    pub remove: Option<PciRemoveFn>,
    /// Embedded driver-model record (`driver.pm` holds the PM table).
    pub driver: DeviceDriver,
    /// Shutdown callback (`void (*)(struct pci_dev *)`).
    pub shutdown: Option<extern "C" fn(*mut PciDev)>,
    /// `const struct pci_error_handlers *`, opaque: no Rust caller.
    pub err_handler: *const c_void,
}

const _: () = {
    // struct pci_dev: `unsigned short, unsigned short, unsigned int`,
    // then the appended device/irq/identity fields. `struct device` is
    // 32 bytes (three pointers + 2 bools padded), so `dev` lands on the
    // first 8-aligned offset after `bdf` (16).
    assert!(core::mem::size_of::<PciDev>() == 88);
    assert!(core::mem::align_of::<PciDev>() == 8);
    assert!(core::mem::offset_of!(PciDev, vendor) == 0);
    assert!(core::mem::offset_of!(PciDev, device) == 2);
    assert!(core::mem::offset_of!(PciDev, class_code) == 4);
    assert!(core::mem::offset_of!(PciDev, bdf) == 8);
    assert!(core::mem::offset_of!(PciDev, dev) == 16);
    assert!(core::mem::offset_of!(PciDev, irq) == 48);
    assert!(core::mem::offset_of!(PciDev, revision) == 52);
    assert!(core::mem::offset_of!(PciDev, subsystem_vendor) == 54);
    assert!(core::mem::offset_of!(PciDev, subsystem_device) == 56);
    assert!(core::mem::offset_of!(PciDev, devfn) == 60);
    assert!(core::mem::offset_of!(PciDev, cfg_size) == 64);
    assert!(core::mem::offset_of!(PciDev, bus) == 72);
    assert!(core::mem::offset_of!(PciDev, multifunction) == 80);
    // struct device / dev_pm_info (device.h).
    assert!(core::mem::size_of::<Device>() == 32);
    assert!(core::mem::align_of::<Device>() == 8);
    assert!(core::mem::offset_of!(Device, init_name) == 0);
    assert!(core::mem::offset_of!(Device, parent) == 8);
    assert!(core::mem::offset_of!(Device, driver_data) == 16);
    assert!(core::mem::offset_of!(Device, power) == 24);
    assert!(core::mem::size_of::<DevPmInfo>() == 2);
    // struct pci_device_id: five `unsigned int`, then the LP64
    // `unsigned long driver_data` at offset 24 (4 bytes padding).
    assert!(core::mem::size_of::<PciDeviceId>() == 32);
    assert!(core::mem::align_of::<PciDeviceId>() == 8);
    assert!(core::mem::offset_of!(PciDeviceId, vendor) == 0);
    assert!(core::mem::offset_of!(PciDeviceId, device) == 4);
    assert!(core::mem::offset_of!(PciDeviceId, subvendor) == 8);
    assert!(core::mem::offset_of!(PciDeviceId, subclass) == 12);
    assert!(core::mem::offset_of!(PciDeviceId, class) == 16);
    assert!(core::mem::offset_of!(PciDeviceId, driver_data) == 24);
    // struct pci_driver: two pointers, then two function pointers;
    // Option<extern fn> must stay pointer-sized for C interop.
    assert!(core::mem::size_of::<Option<PciProbeFn>>() == 8);
    assert!(core::mem::size_of::<Option<PciRemoveFn>>() == 8);
    assert!(core::mem::size_of::<DeviceDriver>() == 16);
    assert!(core::mem::offset_of!(DeviceDriver, name) == 0);
    assert!(core::mem::offset_of!(DeviceDriver, pm) == 8);
    assert!(core::mem::size_of::<PciDriver>() == 64);
    assert!(core::mem::align_of::<PciDriver>() == 8);
    assert!(core::mem::offset_of!(PciDriver, name) == 0);
    assert!(core::mem::offset_of!(PciDriver, id_table) == 8);
    assert!(core::mem::offset_of!(PciDriver, probe) == 16);
    assert!(core::mem::offset_of!(PciDriver, remove) == 24);
    assert!(core::mem::offset_of!(PciDriver, driver) == 32);
    assert!(core::mem::offset_of!(PciDriver, shutdown) == 48);
    assert!(core::mem::offset_of!(PciDriver, err_handler) == 56);
};

// ---------------------------------------------------------------------------
// Device-model helpers (device.h / pci.h)
// ---------------------------------------------------------------------------

/// Linux PCI device name for `bdf` ("0000:bb:dd.f"), leaked once per
/// probe. The PciDev it names is leaked on claim (see
/// `probe_registered_drivers`), so a `'static` string is the correct
/// lifetime; drivers copy it into fixed buffers (strscpy).
fn device_name_static(bdf: u32) -> *const c_char {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    // "0000:00:00.0" is 12 bytes; the zeroed tail is the NUL.
    let mut name = [0u8; 16];
    name[0..4].copy_from_slice(b"0000");
    name[4] = b':';
    let bus = ((bdf >> 16) & 0xFF) as usize;
    name[5] = HEX[bus >> 4];
    name[6] = HEX[bus & 0xF];
    name[7] = b':';
    let device = ((bdf >> 8) & 0xFF) as usize;
    name[8] = HEX[device >> 4];
    name[9] = HEX[device & 0xF];
    name[10] = b'.';
    name[11] = HEX[(bdf & 0x7) as usize];
    let leaked: &'static mut [u8; 16] = alloc::boxed::Box::leak(alloc::boxed::Box::new(name));
    leaked.as_ptr() as *const c_char
}

/// Empty-string fallback for `pci_name()`; never NULL (drivers copy
/// the result with strscpy).
static PCI_NAME_EMPTY: [u8; 1] = [0];

/// `const char *pci_name(const struct pci_dev *pdev)` (pci.h): the
/// device-model name ("0000:bb:dd.f"), what Linux returns from
/// `dev_name(&pdev->dev)`. A NULL device or an unset name yields "".
#[unsafe(no_mangle)]
pub extern "C" fn pci_name(pdev: *const PciDev) -> *const c_char {
    if pdev.is_null() {
        return PCI_NAME_EMPTY.as_ptr() as *const c_char;
    }
    // SAFETY: `pdev` is a live PciDev per the caller contract; the
    // embedded device's init_name is either NULL or the leaked 'static
    // string from device_name_static.
    let name = unsafe { core::ptr::addr_of!((*pdev).dev.init_name).read() };
    if name.is_null() {
        PCI_NAME_EMPTY.as_ptr() as *const c_char
    } else {
        name
    }
}

/// Mirror of `to_pci_dev()` (pci.h): recover the pci_dev from its
/// embedded device-model object.
///
/// # Safety
/// `dev` is NULL or the address of the `dev` member of a live PciDev
/// (the Linux container_of contract).
pub unsafe fn pci_dev_from_device(dev: *mut Device) -> *mut PciDev {
    if dev.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: caller contract: `dev` addresses the `dev` field of a
    // live PciDev, so subtracting the field offset recovers the base.
    unsafe { (dev as *mut u8).sub(core::mem::offset_of!(PciDev, dev)) as *mut PciDev }
}

/// Maximum registered PCI drivers (see module docs). Exhaustion is
/// `-ENOMEM`, not a panic — registration has an errno channel.
const MAX_PCI_DRIVERS: usize = 16;

// Errno values, copied from netdevice.rs where the same constants are
// pinned (x86/Linux numbering).
const ENOMEM: c_int = 12;
const EEXIST: c_int = 17;
const EINVAL: c_int = 22;
const ENODEV: c_int = 19;
const EBUSY: c_int = 16;

/// One registry slot: the driver pointer plus the `name` pointer
/// snapshot taken at registration (see module docs).
struct PciDriverEntry {
    driver: *mut PciDriver,
    // Stored (not yet read) for the future probe/matching code and for
    // diagnostics; nothing reads it until PCI enumeration lands.
    #[allow(dead_code)]
    name: *const c_char,
}

// SAFETY: every access to the raw pointers inside an entry is
// serialized by the `SpinLock<Vec<PciDriverEntry>>` static that owns
// the registry; entries are only compared, stored, and removed under
// that lock, never dereferenced by this module.
unsafe impl Send for PciDriverEntry {}

static PCI_DRIVERS: SpinLock<Vec<PciDriverEntry>> = SpinLock::named("KPI_PCI", Vec::new());

/// `int pci_register_driver(struct pci_driver *driver)` (pci.h) —
/// record `driver` in the registry. Returns 0 on success, `-EINVAL`
/// for NULL, `-EEXIST` if the same pointer is already registered, and
/// `-ENOMEM` when the registry already holds `MAX_PCI_DRIVERS`
/// entries. Invokes no driver callback (module docs: probe dispatch
/// awaits PCI enumeration).
///
/// # Safety (caller contract, per the header/module docs)
/// `driver` must be non-null-or-handled-as-`-EINVAL`, and when
/// non-null must address a live, initialised `struct pci_driver`
/// whose `name` field may be read for the duration of the call.
#[unsafe(no_mangle)]
pub extern "C" fn pci_register_driver(driver: *mut PciDriver) -> c_int {
    if driver.is_null() {
        return -EINVAL;
    }
    // SAFETY: per the caller contract above, `driver` addresses a
    // live struct for this call; `addr_of!` reads only the `name`
    // field pointer without creating a reference to the struct.
    let name = unsafe { core::ptr::addr_of!((*driver).name).read() };
    let mut drivers = PCI_DRIVERS.lock();
    if drivers.iter().any(|entry| entry.driver == driver) {
        return -EEXIST;
    }
    if drivers.len() >= MAX_PCI_DRIVERS {
        return -ENOMEM;
    }
    drivers.push(PciDriverEntry { driver, name });
    0
}

/// `void pci_unregister_driver(struct pci_driver *driver)` (pci.h) —
/// remove `driver` from the registry. Panics on NULL or on a driver
/// that is not registered (void return: no error channel, so misuse
/// is loud — see module docs). Invokes no driver callback, in
/// particular not `remove`: no device was ever probed, so no device
/// exists for a `remove` call to tear down.
///
/// # Safety (caller contract, per the header/module docs)
/// `driver` must be a pointer currently registered by
/// `pci_register_driver` and still live at the call.
#[unsafe(no_mangle)]
pub extern "C" fn pci_unregister_driver(driver: *mut PciDriver) {
    if driver.is_null() {
        panic!("linuxkpi: pci_unregister_driver(NULL)");
    }
    let mut drivers = PCI_DRIVERS.lock();
    let Some(position) = drivers.iter().position(|entry| entry.driver == driver) else {
        panic!("linuxkpi: pci_unregister_driver on unregistered driver at {driver:p}");
    };
    drivers.remove(position);
}

/// PCI command register offset / bus-master bit (mirrors
/// `REG_COMMAND`/`CMD_BUS_MASTER` in arch/x86_64/pci.rs — private
/// there, so mirrored here; keep in sync).
const PCI_COMMAND_REGISTER: u32 = 0x04;
const CMD_BUS_MASTER: u16 = 1 << 2;

/// Decode the `bdf` packed into a probe `PciDev` back to a config
/// address. SAFETY (caller contract, shared by the four entry points
/// below): `pdev` addresses a live `PciDev` from probe dispatch (or
/// a driver-owned copy of one) for the call; only the `bdf` field is
/// read, via `addr_of!` without forming a reference.
fn pdev_bdf(pdev: *mut PciDev) -> u32 {
    // SAFETY: per the helper contract above.
    unsafe { core::ptr::addr_of!((*pdev).bdf).read() }
}

fn pdev_address(pdev: *mut PciDev) -> crate::arch::x86_64::pci::PciAddress {
    let bdf = pdev_bdf(pdev);
    crate::arch::x86_64::pci::PciAddress::new(
        (bdf >> 16) as u8,
        ((bdf >> 8) & 0xFF) as u8,
        (bdf & 0xFF) as u8,
    )
}

/// `int pci_enable_device(struct pci_dev *pdev)` (pci.h) — enable
/// I/O + memory decode and bus mastering. Returns 0 on success,
/// `-EINVAL` for NULL, `-ENODEV` when the BDF is absent. Idempotent
/// (arch RMW ORs the bits). Documented divergences: no enable
/// refcounting (Linux counts nested enables; there is no
/// `pci_disable_device` in the header to pair with yet), and the
/// arch helper also sets I/O decode (a superset of Linux's
/// memory+master intent here — harmless on this machine model).
/// Takes no lock: config-space access is the pre-existing arch
/// primitive's own discipline (single-threaded boot enumeration).
///
/// # Safety (caller contract)
/// `pdev` from probe dispatch (see `pdev_bdf`); NULL returns
/// `-EINVAL` rather than dereferencing.
#[unsafe(no_mangle)]
pub extern "C" fn pci_enable_device(pdev: *mut PciDev) -> c_int {
    if pdev.is_null() {
        return -EINVAL;
    }
    let addr = pdev_address(pdev);
    if !addr.present() {
        return -ENODEV;
    }
    addr.enable_memory_and_master();
    0
}

/// `void pci_set_master(struct pci_dev *pdev)` (pci.h) — set only
/// the bus-master bit (unlike `pci_enable_device`, no decode bits).
/// Panics on NULL/absent device (void: no error channel; same
/// convention as `pci_unregister_driver` in this file).
///
/// # Safety (caller contract)
/// As `pci_enable_device`.
#[unsafe(no_mangle)]
pub extern "C" fn pci_set_master(pdev: *mut PciDev) {
    if pdev.is_null() {
        panic!("linuxkpi: pci_set_master(NULL)");
    }
    let addr = pdev_address(pdev);
    if !addr.present() {
        panic!(
            "linuxkpi: pci_set_master on absent device bdf={:#x}",
            pdev_bdf(pdev)
        );
    }
    // SAFETY: `read/write_config_u16` are the arch config-port
    // accessors (0xCF8/0xCFC); `addr` was decoded from the caller's
    // live `PciDev` and presence-checked above, per the contract.
    unsafe {
        let cmd = addr.read_config_u16(PCI_COMMAND_REGISTER);
        addr.write_config_u16(PCI_COMMAND_REGISTER, cmd | CMD_BUS_MASTER);
    }
}

/// `void *pci_iomap(struct pci_dev *pdev, int bar, unsigned long
/// maxlen)` (pci.h) - map a BAR for CPU access. The BAR's memory range is
/// mapped uncached into the kernel device window through
/// [`crate::linuxkpi::io::ioremap`] and the mapped CPU address is
/// returned (never `HHDM_BASE + phys`: a BAR is device memory, absent
/// from the RAM map HHDM covers, so an HHDM alias faults on first
/// `readl`). Returns NULL for: NULL/absent device, `bar` outside 0..=5,
/// an I/O-space BAR (`read_bar` None), a zero-length BAR, nonzero
/// `maxlen` exceeding the BAR size (loud failure beats silent
/// truncation; `maxlen==0` = whole BAR, the form igc-class drivers
/// pass), or an unmappable range (page-table allocation failure /
/// mapping table full). Does NOT enable decode - call
/// `pci_enable_device` first, as Linux requires.
///
/// # Safety (caller contract)
/// `pdev` from probe dispatch; the returned range is the BAR's
/// device registers - caller must observe MMIO ordering rules and
/// stay within `maxlen`/BAR size. Release with `iounmap`.
#[unsafe(no_mangle)]
pub extern "C" fn pci_iomap(pdev: *mut PciDev, bar: c_int, maxlen: usize) -> *mut c_void {
    if pdev.is_null() || !(0..=5).contains(&bar) {
        return core::ptr::null_mut();
    }
    let addr = pdev_address(pdev);
    if !addr.present() {
        return core::ptr::null_mut();
    }
    let Some((phys, bar_size)) = addr.read_bar(bar as u32) else {
        return core::ptr::null_mut();
    };
    if maxlen != 0 && maxlen > bar_size {
        return core::ptr::null_mut();
    }
    let len = if maxlen == 0 { bar_size } else { maxlen };
    crate::linuxkpi::io::ioremap(phys.as_u64(), len)
}

/// `void iounmap(void *addr)` (pci.h) — release a `pci_iomap` /
/// `pci_ioremap_bar` / `pcim_iomap*` / `ioremap` mapping. The C
/// signature carries no length, so the KPI's `ioremap` side table
/// recovers it and the mapping is torn down in the kernel device window
/// ([`crate::linuxkpi::io::release_mapping`]). NULL and pointers not
/// inside a live mapping are ignored (Linux makes the latter UB; doing
/// nothing is the safe direction and preserves the old "any value
/// accepted" contract).
///
/// # Safety (caller contract)
/// `addr` must be a pointer returned by one of the mapping entry points
/// above and not used after this call.
#[unsafe(no_mangle)]
pub extern "C" fn iounmap(addr: *mut c_void) {
    crate::linuxkpi::io::release_mapping(addr);
}

// ---------------------------------------------------------------------------
// Driver data (pci_set_drvdata / pci_get_drvdata) and BAR resource
// queries.
//
// `struct pci_dev` has no drvdata field (the header layout is pinned and
// deliberately minimal), so, exactly like the spinlock side tables in
// hooks.rs, driver data lives beside the C object in a fixed lock-free
// table keyed by the pci_dev address. Slots are never recycled: a
// pci_dev that is freed and whose address is reused for another device
// would inherit the old data. Nothing frees PciDev today (probe leaks it
// on success so a future remove sees the same object), so the contract
// is currently trivially satisfied; a future device teardown must
// release the slot in the same change.
// ---------------------------------------------------------------------------

/// Maximum devices with attached driver data (see note above).
const MAX_DRVDATA_SLOTS: usize = 16;

struct DrvDataSlot {
    key: AtomicUsize,
    value: AtomicUsize,
}

impl DrvDataSlot {
    const fn new() -> Self {
        Self {
            key: AtomicUsize::new(0),
            value: AtomicUsize::new(0),
        }
    }
}

static DRVDATA: [DrvDataSlot; MAX_DRVDATA_SLOTS] =
    [const { DrvDataSlot::new() }; MAX_DRVDATA_SLOTS];

/// Read-only lookup: never claims a slot (`pci_get_drvdata` on a device
/// that was never attached returns NULL, like the C macro reading a NULL
/// driver_data field).
fn drvdata_lookup(pdev: *mut PciDev) -> Option<&'static DrvDataSlot> {
    let addr = pdev as usize;
    DRVDATA
        .iter()
        .find(|slot| slot.key.load(Ordering::Acquire) == addr)
}

/// Claim-or-find a slot for `pdev` (same sequential load→CAS claim as the
/// lock side tables in hooks.rs: at most one slot per address under
/// races). Returns None only when the table is full.
fn drvdata_claim(pdev: *mut PciDev) -> Option<&'static DrvDataSlot> {
    let addr = pdev as usize;
    for slot in &DRVDATA {
        match slot.key.load(Ordering::Acquire) {
            key if key == addr => return Some(slot),
            0 => match slot
                .key
                .compare_exchange(0, addr, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return Some(slot),
                Err(actual) if actual == addr => return Some(slot),
                Err(_) => continue,
            },
            _ => continue,
        }
    }
    None
}

/// `void pci_set_drvdata(struct pci_dev *pdev, void *data)` (pci.h) —
/// attach driver-private data to `pdev`. Panics on NULL `pdev` or table
/// exhaustion (void: no error channel; never silently drops the data).
///
/// # Safety (caller contract, per the header)
/// `pdev` must be a live device; `data` is stored verbatim and its
/// lifetime must cover every `pci_get_drvdata` caller (driver-managed).
#[unsafe(no_mangle)]
pub extern "C" fn pci_set_drvdata(pdev: *mut PciDev, data: *mut c_void) {
    if pdev.is_null() {
        panic!("linuxkpi: pci_set_drvdata(NULL)");
    }
    let Some(slot) = drvdata_claim(pdev) else {
        panic!(
            "linuxkpi: pci drvdata side table exhausted ({} slots) for {pdev:p}; \
             raise MAX_DRVDATA_SLOTS in linuxkpi/pci.rs",
            MAX_DRVDATA_SLOTS
        );
    };
    slot.value.store(data as usize, Ordering::Release);
}

/// `void *pci_get_drvdata(struct pci_dev *pdev)` (pci.h) — read the data
/// attached by `pci_set_drvdata` (NULL when none). Panics on NULL.
///
/// # Safety (caller contract)
/// `pdev` must be a live device.
#[unsafe(no_mangle)]
pub extern "C" fn pci_get_drvdata(pdev: *mut PciDev) -> *mut c_void {
    if pdev.is_null() {
        panic!("linuxkpi: pci_get_drvdata(NULL)");
    }
    match drvdata_lookup(pdev) {
        Some(slot) => slot.value.load(Ordering::Acquire) as *mut c_void,
        None => core::ptr::null_mut(),
    }
}

/// `(phys_base, size)` of a memory BAR, or None for a NULL/absent
/// device, out-of-range bar, or I/O-space/unimplemented BAR. Same decode
/// path as `pci_iomap` (packed bdf -> arch `PciAddress`).
fn bar_info(pdev: *mut PciDev, bar: c_int) -> Option<(u64, usize)> {
    if pdev.is_null() || !(0..=5).contains(&bar) {
        return None;
    }
    let addr = pdev_address(pdev);
    if !addr.present() {
        return None;
    }
    addr.read_bar(bar as u32)
        .map(|(phys, size)| (phys.as_u64(), size))
}

/// PCI config-space BAR0 register (arch/x86_64/pci.rs mirrors it
/// privately; keep in sync).
const PCI_BAR0_REGISTER: u32 = 0x10;

/// `(port_base, size)` of an I/O-space BAR, or None for a NULL/absent
/// device, out-of-range bar, or memory/unimplemented BAR.
///
/// The arch `read_io_bar` returns only the port base, so the size is
/// probed here with the same dance `PciAddress::read_bar` performs for
/// memory BARs (write all-ones, read back, restore, decode disabled
/// meanwhile) through the public config-space accessors. Linux's
/// `pci_resource_len` is nonzero for I/O BARs and the e1000 probe relies
/// on it: `e1000_is_need_ioport` is true for 82540EM, the probe loop
/// skips BARs with len 0, and `hw->io_base` feeds the port-I/O reset
/// workaround in `e1000_reset_hw` (`E1000_WRITE_REG_IO`). Reporting 0
/// made `io_base` 0 and the reset wrote to port 0.
fn io_bar_info(pdev: *mut PciDev, bar: c_int) -> Option<(u16, usize)> {
    if pdev.is_null() || !(0..=5).contains(&bar) {
        return None;
    }
    let addr = pdev_address(pdev);
    if !addr.present() {
        return None;
    }
    let register = PCI_BAR0_REGISTER + bar as u32 * 4;
    // SAFETY: `addr` names a present PCI function and config-space access
    // is the arch layer's 0xCF8/0xCFC primitive (same contract as every
    // other `pdev_address` user in this file).
    unsafe {
        let low = addr.read_config_u32(register);
        // All-ones is the "no BAR implemented" readback: never claim it as
        // a 4-byte I/O window at port 0xFFFC.
        if low & 1 == 0 || low == u32::MAX {
            return None;
        }
        let command = addr.read_config_u16(PCI_COMMAND_REGISTER);
        let decode = command & (PCI_COMMAND_IO | PCI_COMMAND_MEMORY);
        if decode != 0 {
            addr.write_config_u16(
                PCI_COMMAND_REGISTER,
                command & !(PCI_COMMAND_IO | PCI_COMMAND_MEMORY),
            );
        }
        addr.write_config_u32(register, 0xFFFF_FFFF);
        let probed = addr.read_config_u32(register);
        addr.write_config_u32(register, low);
        if decode != 0 {
            addr.write_config_u16(PCI_COMMAND_REGISTER, command);
        }
        let base = (low & 0xFFFC) as u16;
        let mask = (probed & 0xFFFC) as u16;
        Some((base, usize::from((!mask).wrapping_add(1))))
    }
}

/// `unsigned long pci_resource_start(struct pci_dev *pdev, int bar)`
/// (pci.h) — physical base of memory BAR `bar`, I/O port base of an I/O
/// BAR, or 0 when absent (module docs).
///
/// # Safety (caller contract)
/// `pdev` must be NULL or a live device.
#[unsafe(no_mangle)]
pub extern "C" fn pci_resource_start(pdev: *mut PciDev, bar: c_int) -> usize {
    if let Some((base, _)) = bar_info(pdev, bar) {
        return base as usize;
    }
    io_bar_info(pdev, bar).map_or(0, |(base, _)| usize::from(base))
}

/// `unsigned long pci_resource_len(struct pci_dev *pdev, int bar)`
/// (pci.h) — size of BAR `bar` (memory or I/O), or 0 when absent
/// (module docs).
///
/// # Safety (caller contract)
/// `pdev` must be NULL or a live device.
#[unsafe(no_mangle)]
pub extern "C" fn pci_resource_len(pdev: *mut PciDev, bar: c_int) -> usize {
    if let Some((_, size)) = bar_info(pdev, bar) {
        return size;
    }
    io_bar_info(pdev, bar).map_or(0, |(_, size)| size)
}

/// `unsigned long pci_resource_flags(struct pci_dev *pdev, int bar)`
/// (pci.h) — `IORESOURCE_MEM` for a memory BAR, `IORESOURCE_IO` for an
/// I/O BAR, 0 when absent (module docs).
///
/// # Safety (caller contract)
/// `pdev` must be NULL or a live device.
#[unsafe(no_mangle)]
pub extern "C" fn pci_resource_flags(pdev: *mut PciDev, bar: c_int) -> usize {
    if pdev.is_null() || !(0..=5).contains(&bar) {
        return 0;
    }
    let addr = pdev_address(pdev);
    if !addr.present() {
        return 0;
    }
    if addr.read_bar(bar as u32).is_some() {
        IORESOURCE_MEM
    } else if addr.read_io_bar(bar as u32).is_some() {
        IORESOURCE_IO
    } else {
        0
    }
}

/// `IORESOURCE_MEM` / `IORESOURCE_IO` (pci.h) mirrors of the header
/// constants for the flags query above.
const IORESOURCE_MEM: usize = 0x0000_0200;
const IORESOURCE_IO: usize = 0x0000_0100;

// ---------------------------------------------------------------------------
// BAR region claims and the pcim_* managed wrappers.
//
// There is no resource tree and no devres in the KPI yet, so a claim is a
// fixed table entry keyed by (bdf, bar): it prevents two drivers from
// claiming the same BAR and is released only explicitly (pci_release_region).
// The pcim_* wrappers therefore do what their names promise for the
// *operation* (enable/map/claim) but not for the *lifetime* (no automatic
// release at device detach): that half needs the device model + devres and
// is documented as remaining work, never silently emulated.
// ---------------------------------------------------------------------------

/// Maximum simultaneously claimed BAR regions.
const MAX_PCI_REGIONS: usize = 32;

/// Claimed regions as `(key, name pointer snapshot)`. Key is
/// `(bdf << 3) | bar`, so no raw-pointer type is stored (the table holds
/// only integers and stays `Send`).
static PCI_REGIONS: SpinLock<Vec<(usize, usize)>> = SpinLock::named("KPI_PCI_REG", Vec::new());

fn region_key(pdev: *mut PciDev, bar: c_int) -> usize {
    (pdev_bdf(pdev) as usize) << 3 | (bar as usize & 0x7)
}

/// Shared body of `pci_request_region`/`pcim_request_region`.
fn request_region_impl(pdev: *mut PciDev, bar: c_int, name: *const c_char) -> c_int {
    if pdev.is_null() || !(0..=5).contains(&bar) {
        return -EINVAL;
    }
    let addr = pdev_address(pdev);
    if !addr.present() {
        return -ENODEV;
    }
    if addr.read_bar(bar as u32).is_none() && addr.read_io_bar(bar as u32).is_none() {
        return -ENODEV;
    }
    let key = region_key(pdev, bar);
    let mut regions = PCI_REGIONS.lock();
    if regions.iter().any(|(claimed, _)| *claimed == key) {
        return -EBUSY;
    }
    if regions.len() >= MAX_PCI_REGIONS {
        return -ENOMEM;
    }
    regions.push((key, name as usize));
    0
}

/// `int pci_request_region(struct pci_dev *pdev, int bar, const char
/// *name)` (pci.h) — claim BAR `bar` for this driver. Returns 0,
/// `-EINVAL` (NULL/bad bar), `-ENODEV` (absent device/BAR), `-EBUSY`
/// (already claimed) or `-ENOMEM` (table full). The claim table is
/// kernel-side bookkeeping only: no resource tree exists to publish it.
///
/// # Safety (caller contract, per the header)
/// `pdev` must be NULL or a live device; `name` is stored as a snapshot
/// pointer and must stay valid while claimed (string literal in
/// practice).
#[unsafe(no_mangle)]
pub extern "C" fn pci_request_region(pdev: *mut PciDev, bar: c_int, name: *const c_char) -> c_int {
    request_region_impl(pdev, bar, name)
}

/// `void pci_release_region(struct pci_dev *pdev, int bar)` (pci.h)
/// — release a claim from `pci_request_region`. Panics on NULL pdev or
/// an unclaimed region (void: no error channel).
///
/// # Safety (caller contract, per the header)
/// `(pdev, bar)` must be currently claimed by this driver.
#[unsafe(no_mangle)]
pub extern "C" fn pci_release_region(pdev: *mut PciDev, bar: c_int) {
    if pdev.is_null() {
        panic!("linuxkpi: pci_release_region(NULL)");
    }
    let key = region_key(pdev, bar);
    let mut regions = PCI_REGIONS.lock();
    match regions.iter().position(|(claimed, _)| *claimed == key) {
        Some(index) => {
            regions.remove(index);
        }
        None => panic!(
            "linuxkpi: pci_release_region on unclaimed region bdf={:#x} bar={bar}",
            pdev_bdf(pdev)
        ),
    }
}

/// `int pcim_request_region(struct pci_dev *pdev, int bar, const char
/// *name)` (pci.h) — `pci_request_region` with devres-managed release in
/// Linux. Here the claim is identical and is NOT released automatically
/// (no devres/device model yet; module docs). Same return values.
#[unsafe(no_mangle)]
pub extern "C" fn pcim_request_region(pdev: *mut PciDev, bar: c_int, name: *const c_char) -> c_int {
    request_region_impl(pdev, bar, name)
}

/// `int pcim_enable_device(struct pci_dev *pdev)` (pci.h) — devres
/// variant of `pci_enable_device`. Here: identical call; the devres
/// disable half does not exist, so a successful enable is permanent for
/// the device's lifetime (documented).
#[unsafe(no_mangle)]
pub extern "C" fn pcim_enable_device(pdev: *mut PciDev) -> c_int {
    pci_enable_device(pdev)
}

/// Encode a negative errno as the C `ERR_PTR` convention (err.h).
fn err_ptr(error: c_int) -> *mut c_void {
    (error as isize) as *mut c_void
}

/// `void *pcim_iomap_range(struct pci_dev *pdev, int bar, unsigned long
/// offset, unsigned long length)` (pci.h) - map `length` bytes of BAR
/// `bar` starting at `offset` (length 0 = rest of the BAR). The range is
/// mapped uncached through [`crate::linuxkpi::io::ioremap`] (never an
/// HHDM alias) and the CPU address of `offset` is returned, or an
/// `ERR_PTR(-errno)` value (`-EINVAL` for NULL/bad bar/out-of-range,
/// `-ENODEV` for an absent device or I/O BAR, `-ENOMEM` when the range
/// cannot be mapped). Release with `pcim_iounmap`/`iounmap`.
///
/// # Safety (caller contract, per the header)
/// `pdev` from probe dispatch; the returned range is device MMIO.
#[unsafe(no_mangle)]
pub extern "C" fn pcim_iomap_range(
    pdev: *mut PciDev,
    bar: c_int,
    offset: usize,
    length: usize,
) -> *mut c_void {
    if pdev.is_null() || !(0..=5).contains(&bar) {
        return err_ptr(-EINVAL);
    }
    let addr = pdev_address(pdev);
    if !addr.present() {
        return err_ptr(-ENODEV);
    }
    let Some((phys, bar_size)) = addr.read_bar(bar as u32) else {
        return err_ptr(-EINVAL);
    };
    let map_len = if length == 0 {
        bar_size.saturating_sub(offset)
    } else {
        length
    };
    let Some(end) = offset.checked_add(map_len) else {
        return err_ptr(-EINVAL);
    };
    if end > bar_size {
        return err_ptr(-EINVAL);
    }
    let Some(start) = phys.as_u64().checked_add(offset as u64) else {
        return err_ptr(-EINVAL);
    };
    let mapped = crate::linuxkpi::io::ioremap(start, map_len);
    if mapped.is_null() {
        err_ptr(-ENOMEM)
    } else {
        mapped
    }
}

/// `void *pcim_iomap(struct pci_dev *pdev, int bar, unsigned long
/// maxlen)` (pci.h) — `pcim_iomap_range(pdev, bar, 0, maxlen)`.
#[unsafe(no_mangle)]
pub extern "C" fn pcim_iomap(pdev: *mut PciDev, bar: c_int, maxlen: usize) -> *mut c_void {
    pcim_iomap_range(pdev, bar, 0, maxlen)
}

/// `void pcim_iounmap(struct pci_dev *pdev, void *addr)` (pci.h) —
/// release a `pcim_iomap` mapping: `iounmap(addr)` (the device argument
/// is unused, as the KPI's devres half does not exist yet).
#[unsafe(no_mangle)]
pub extern "C" fn pcim_iounmap(_pdev: *mut PciDev, addr: *mut c_void) {
    iounmap(addr)
}

/// Per-device BAR mapping tables returned by `pcim_iomap_table`.
/// Key is the live PciDev address; value is a leaked `[*mut c_void; 6]`.
static PCIM_IOMAP_TABLES: SpinLock<Vec<(usize, usize)>> =
    SpinLock::named("KPI_PCIM_MAP", Vec::new());

/// `int pcim_iomap_regions(struct pci_dev *pdev, int mask, const char *name)`
/// (pci.h) — claim and map every memory BAR selected by `mask`. Returns 0
/// on success or a negative errno; all claims/mappings are rolled back on
/// failure. The mapping table is exposed through `pcim_iomap_table`.
#[unsafe(no_mangle)]
pub extern "C" fn pcim_iomap_regions(
    pdev: *mut PciDev,
    mask: c_int,
    name: *const c_char,
) -> c_int {
    if pdev.is_null() || mask == 0 {
        return -EINVAL;
    }
    let mut table: [*mut c_void; 6] = [core::ptr::null_mut(); 6];
    let mut claimed: c_int = 0;
    for bar in 0..6 {
        if mask & (1 << bar) == 0 {
            continue;
        }
        let rc = request_region_impl(pdev, bar, name);
        if rc != 0 {
            pci_release_selected_regions(pdev, claimed);
            return rc;
        }
        claimed |= 1 << bar;
        let mapped = pcim_iomap(pdev, bar, 0);
        if mapped.is_null() || (mapped as isize) < 0 {
            let rc = if mapped.is_null() {
                -ENOMEM
            } else {
                mapped as isize as c_int
            };
            pci_release_selected_regions(pdev, claimed);
            return rc;
        }
        table[bar as usize] = mapped;
    }
    let boxed = alloc::boxed::Box::new(table);
    let raw = alloc::boxed::Box::into_raw(boxed) as *mut c_void;
    let key = pdev as usize;
    let old = {
        let mut tables = PCIM_IOMAP_TABLES.lock();
        if let Some(slot) = tables.iter_mut().find(|(k, _)| *k == key) {
            let old = slot.1;
            slot.1 = raw as usize;
            old
        } else {
            tables.push((key, raw as usize));
            0
        }
    };
    if old != 0 {
        // SAFETY: old was a leaked `[*mut c_void; 6]` from this module.
        unsafe { drop(alloc::boxed::Box::from_raw(old as *mut [*mut c_void; 6])) };
    }
    0
}

/// `void **pcim_iomap_table(struct pci_dev *pdev)` (pci.h) — mapping table
/// filled by `pcim_iomap_regions`, or NULL when no call succeeded.
#[unsafe(no_mangle)]
pub extern "C" fn pcim_iomap_table(pdev: *mut PciDev) -> *mut *mut c_void {
    if pdev.is_null() {
        return core::ptr::null_mut();
    }
    let key = pdev as usize;
    let tables = PCIM_IOMAP_TABLES.lock();
    tables
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, ptr)| *ptr as *mut *mut c_void)
        .unwrap_or(core::ptr::null_mut())
}

/// `int pcim_set_mwi(struct pci_dev *pdev)` (pci.h) — devres shape of
/// `pci_set_mwi`; the command-register bit is enabled by the same helper.
#[unsafe(no_mangle)]
pub extern "C" fn pcim_set_mwi(pdev: *mut PciDev) -> c_int {
    pci_set_mwi(pdev)
}

/// Kernel-side probe dispatch (not a C ABI entry): offer one enumerated
/// PCI device to every registered driver whose id table matches, in
/// registration order. The registry lock is dropped before any probe
/// runs (module docs). Returns true when a probe returned 0 (device
/// claimed). On success the `PciDev` allocation is intentionally leaked
/// so a later `remove` observes the same object `probe` saw.
///
/// Matching follows Linux's rule with `PCI_ANY_ID` (0xFFFF_FFFF) as
/// wildcard; the id table ends at a `vendor == 0` sentinel.
pub fn probe_registered_drivers(vendor: u16, device: u16, class_code: u32, bdf: u32) -> bool {
    // Snapshot driver pointers, then drop the lock before calling out.
    let drivers: Vec<*mut PciDriver> = {
        let registry = PCI_DRIVERS.lock();
        registry.iter().map(|entry| entry.driver).collect()
    };
    if drivers.is_empty() {
        return false;
    }
    const PCI_ANY_ID: u32 = 0xFFFF_FFFF;
    // Identity fields beyond the caller's (vendor, device, class) come
    // from config space: revision is the class word's low byte (0x08),
    // subsystem vendor/device are the low/high half of 0x2C.
    // SAFETY: `bdf` names a present PCI function (the PCI scan
    // enumerated it before dispatching) and config-space reads are the
    // arch layer's 0xCF8/0xCFC primitive.
    let (revision, subsystem_vendor, subsystem_device) = unsafe {
        let addr = crate::arch::x86_64::pci::PciAddress::new(
            (bdf >> 16) as u8,
            ((bdf >> 8) & 0xFF) as u8,
            (bdf & 0xFF) as u8,
        );
        let class_rev = addr.read_config_u32(0x08);
        let subsys = addr.read_config_u32(0x2C);
        (
            (class_rev & 0xFF) as u8,
            (subsys & 0xFFFF) as u16,
            ((subsys >> 16) & 0xFFFF) as u16,
        )
    };
    // One reserved KPI IDT vector for this function: the driver passes
    // pdev->irq straight to request_irq(). Returned below if no driver
    // claims the device; 0 when the pool is exhausted (request_irq then
    // fails cleanly instead of the driver sharing a foreign vector).
    let irq = crate::linuxkpi::irq::alloc_irq_vector().unwrap_or(0);
    let mut pdev_box = alloc::boxed::Box::new(PciDev {
        vendor,
        device,
        class_code,
        bdf,
        // No device model yet beyond the PCI identity: the bus name is
        // derived from `bdf`; parent and wakeup state stay unset (the
        // PCI core fills them when the device model lands, pci.h).
        dev: Device {
            init_name: device_name_static(bdf),
            parent: core::ptr::null_mut(),
            driver_data: core::ptr::null_mut(),
            power: DevPmInfo {
                can_wakeup: false,
                wakeup_enabled: false,
            },
        },
        irq,
        revision,
        subsystem_vendor,
        subsystem_device,
        devfn: ((bdf >> 8) & 0x1f) << 3 | (bdf & 0x07),
        cfg_size: 256,
        bus: core::ptr::null_mut(),
        multifunction: 0,
    });
    let pdev_ptr = &mut *pdev_box as *mut PciDev;
    for driver in drivers {
        // SAFETY: every pointer in the snapshot was registered under
        // the caller contract (live, fully-initialised struct until
        // unregistered); `addr_of!` field reads do not create a
        // reference to the whole struct.
        let (id_table, probe) = unsafe {
            (
                core::ptr::addr_of!((*driver).id_table).read(),
                core::ptr::addr_of!((*driver).probe).read(),
            )
        };
        let Some(probe) = probe else { continue };
        if id_table.is_null() {
            continue;
        }
        for i in 0..64 {
            // SAFETY: id tables are sentinel-terminated arrays owned
            // by the driver (header contract); entries before the
            // sentinel are valid `PciDeviceId`s.
            let entry = unsafe { &*id_table.add(i) };
            if entry.vendor == 0 {
                break;
            }
            let vendor_ok = entry.vendor == PCI_ANY_ID || entry.vendor == u32::from(vendor);
            let device_ok = entry.device == PCI_ANY_ID || entry.device == u32::from(device);
            let subvendor_ok =
                entry.subvendor == PCI_ANY_ID || entry.subvendor == 0;
            let subclass_ok = entry.subclass == PCI_ANY_ID || entry.subclass == 0;
            let class_ok = entry.class == 0 || (class_code & entry.class) == entry.class;
            if vendor_ok && device_ok && subvendor_ok && subclass_ok && class_ok {
                // SAFETY: `pdev_ptr` addresses the leaked-on-success
                // PciDev above and `entry` lives in the driver's
                // static id table for the probe call (header contract).
                let rc = probe(pdev_ptr, entry as *const PciDeviceId);
                if rc == 0 {
                    // Leak the PciDev: the driver's remove path (if
                    // ever called) must see the same object.
                    core::mem::forget(pdev_box);
                    return true;
                }
                // Failed probe: release devres resources bound to pdev->dev.
                crate::linuxkpi::devres::devm_release_all(unsafe {
                    core::ptr::addr_of_mut!((*pdev_ptr).dev) as *mut c_void
                });
            }
        }
    }
    // No driver claimed the device: return the reserved KPI vector.
    crate::linuxkpi::irq::free_irq_vector(irq);
    false
}

// ---------------------------------------------------------------------------
// PCI core helpers the C drivers link (pci.h surface beyond the registry).
//
// The arch layer owns config space; these wrappers decode the probe
// `PciDev.bdf` back to a `PciAddress` (see `pdev_address`) and reuse the
// same primitives as `pci_enable_device`/`pci_iomap` above. There is no
// driver-model power management, no PCI-X bus and no resource tree in the
// KPI: the PM-shaped entry points below say exactly what they do (and do
// not) instead of pretending to suspend the device.
// ---------------------------------------------------------------------------

/// `PCI_COMMAND` decode bits (pci.h; the arch layer mirrors the same
/// register privately).
const PCI_COMMAND_IO: u16 = 1 << 0;
const PCI_COMMAND_MEMORY: u16 = 1 << 1;
/// Memory-write-invalidate enable bit in the command register.
const PCI_COMMAND_INVALIDATE: u16 = 1 << 4;

/// `int pci_enable_device_mem(struct pci_dev *pdev)` (pci.h) - enable
/// memory decode + bus mastering. Identical to [`pci_enable_device`] here
/// (which also sets I/O decode - documented superset).
///
/// # Safety (caller contract)
/// As `pci_enable_device`.
#[unsafe(no_mangle)]
pub extern "C" fn pci_enable_device_mem(pdev: *mut PciDev) -> c_int {
    pci_enable_device(pdev)
}

/// `void pci_disable_device(struct pci_dev *pdev)` (pci.h) - clear
/// bus-master and memory/I/O decode. Panics on NULL (void: no error
/// channel, same convention as `pci_set_master`).
///
/// # Safety (caller contract)
/// `pdev` must be a live device previously enabled by
/// `pci_enable_device(_mem)`.
#[unsafe(no_mangle)]
pub extern "C" fn pci_disable_device(pdev: *mut PciDev) {
    if pdev.is_null() {
        panic!("linuxkpi: pci_disable_device(NULL)");
    }
    let addr = pdev_address(pdev);
    if !addr.present() {
        return;
    }
    // SAFETY: config-space access through the arch 0xCF8/0xCFC primitive;
    // `addr` names a present function.
    unsafe {
        let cmd = addr.read_config_u16(PCI_COMMAND_REGISTER);
        addr.write_config_u16(
            PCI_COMMAND_REGISTER,
            cmd & !(CMD_BUS_MASTER | PCI_COMMAND_MEMORY | PCI_COMMAND_IO),
        );
    }
}

/// `int pci_select_bars(struct pci_dev *pdev, unsigned long flags)`
/// (pci.h) - bitmask of BARs whose resource flags contain all of
/// `flags` (`IORESOURCE_MEM` / `IORESOURCE_IO`), as the driver's
/// enable/request pair expects.
///
/// # Safety (caller contract)
/// `pdev` must be NULL or a live device.
// The C symbol `pci_select_bars` is exported by `pcie_pm.rs` (real PCI
// config-space implementation); keep this one as an internal Rust symbol.
pub extern "C" fn pci_select_bars(pdev: *mut PciDev, flags: usize) -> c_int {
    if pdev.is_null() {
        return 0;
    }
    let mut bars: c_int = 0;
    for bar in 0..6 {
        let resource = pci_resource_flags(pdev, bar);
        if resource & flags == flags && resource != 0 {
            bars |= 1 << bar;
        }
    }
    bars
}

/// `int pci_request_selected_regions(struct pci_dev *pdev, int bars,
/// const char *name)` (pci.h) - claim every BAR set in `bars`, releasing
/// the ones already claimed if a later one fails (the all-or-nothing
/// contract the driver's error path relies on).
///
/// # Safety (caller contract)
/// As `pci_request_region`; `bars` from `pci_select_bars`.
#[unsafe(no_mangle)]
pub extern "C" fn pci_request_selected_regions(
    pdev: *mut PciDev,
    bars: c_int,
    name: *const c_char,
) -> c_int {
    for bar in 0..6 {
        if bars & (1 << bar) == 0 {
            continue;
        }
        let rc = request_region_impl(pdev, bar, name);
        if rc != 0 {
            pci_release_selected_regions(pdev, bars & ((1 << bar) - 1));
            return rc;
        }
    }
    0
}

/// `void pci_release_selected_regions(struct pci_dev *pdev, int bars)`
/// (pci.h) - release the claims made by
/// [`pci_request_selected_regions`] (panics on an unclaimed one, like
/// `pci_release_region`).
///
/// # Safety (caller contract)
/// `bars` must be a subset of the previously requested set.
#[unsafe(no_mangle)]
pub extern "C" fn pci_release_selected_regions(pdev: *mut PciDev, bars: c_int) {
    for bar in 0..6 {
        if bars & (1 << bar) != 0 {
            pci_release_region(pdev, bar);
        }
    }
}

/// `int pci_set_mwi(struct pci_dev *pdev)` (pci.h) - enable
/// memory-write-invalidate in the command register. Returns 0, `-EINVAL`
/// (NULL) or `-ENODEV` (absent function). No capability check: the KPI
/// has no PCI capability model beyond the raw linked list.
///
/// # Safety (caller contract)
/// `pdev` must be NULL or a live device.
#[unsafe(no_mangle)]
pub extern "C" fn pci_set_mwi(pdev: *mut PciDev) -> c_int {
    if pdev.is_null() {
        return -EINVAL;
    }
    let addr = pdev_address(pdev);
    if !addr.present() {
        return -ENODEV;
    }
    // SAFETY: config-space access via the arch primitive on a present
    // function.
    unsafe {
        let cmd = addr.read_config_u16(PCI_COMMAND_REGISTER);
        addr.write_config_u16(PCI_COMMAND_REGISTER, cmd | PCI_COMMAND_INVALIDATE);
    }
    0
}

/// `void pci_clear_mwi(struct pci_dev *pdev)` (pci.h) - disable
/// memory-write-invalidate. NULL/absent device is a no-op (void, and
/// clearing a bit on a missing device has no useful panic).
///
/// # Safety (caller contract)
/// `pdev` must be NULL or a live device.
#[unsafe(no_mangle)]
pub extern "C" fn pci_clear_mwi(pdev: *mut PciDev) {
    if pdev.is_null() {
        return;
    }
    let addr = pdev_address(pdev);
    if !addr.present() {
        return;
    }
    // SAFETY: as `pci_set_mwi`.
    unsafe {
        let cmd = addr.read_config_u16(PCI_COMMAND_REGISTER);
        addr.write_config_u16(PCI_COMMAND_REGISTER, cmd & !PCI_COMMAND_INVALIDATE);
    }
}

/// `int pci_save_state(struct pci_dev *pdev)` (pci.h) - snapshot config
/// space for a later restore. The KPI has no PCI power management and no
/// saved-state storage (`struct pci_dev` has no `saved_config_space`
/// field), and its only caller never follows this with a real restore, so
/// this returns 0 without saving anything - documented no-op, not a hidden
/// success: `pci_restore_state` is declared but not implemented, so a
/// caller that actually needed the restore would fail to link.
///
/// # Safety (caller contract)
/// `pdev` must be a live device.
#[unsafe(no_mangle)]
pub extern "C" fn pci_save_state(pdev: *mut PciDev) -> c_int {
    if pdev.is_null() {
        return -EINVAL;
    }
    0
}

/// `int pci_set_power_state(struct pci_dev *pdev, int state)` (pci.h) -
/// only `PCI_D0` is supported (the device is always powered on): returns 0
/// for D0 and `-EOPNOTSUPP` for any real power transition, which the KPI
/// cannot perform. Callers in the shutdown path ignore the result; a
/// caller that needed D3 would get an explicit failure, never a silent
/// "powered down".
///
/// # Safety (caller contract)
/// `pdev` must be a live device.
// The C symbol is exported by `pcie_pm.rs` (real PCI PM capability).
pub extern "C" fn pci_set_power_state(pdev: *mut PciDev, state: c_int) -> c_int {
    const EOPNOTSUPP: c_int = 95;
    if pdev.is_null() {
        return -EINVAL;
    }
    if state == 0 {
        0
    } else {
        -EOPNOTSUPP
    }
}

/// `int pci_enable_wake(struct pci_dev *pdev, pci_power_t state, bool
/// enable)` (pci.h) - arm wake-from-D3. The KPI device model reports
/// `can_wakeup == false` (no PM capability is parsed), and Linux's
/// behaviour for a non-wake-capable device is to clear the bits and
/// return 0 - which is exactly what this does (nothing to clear).
///
/// # Safety (caller contract)
/// `pdev` must be a live device.
#[unsafe(no_mangle)]
pub extern "C" fn pci_enable_wake(pdev: *mut PciDev, _state: c_int, _enable: bool) -> c_int {
    if pdev.is_null() {
        return -EINVAL;
    }
    0
}

/// `int pci_wake_from_d3(struct pci_dev *pdev, bool enable)` (pci.h) -
/// `pci_enable_wake(pdev, PCI_D3hot, enable)`.
///
/// # Safety (caller contract)
/// `pdev` must be a live device.
#[unsafe(no_mangle)]
pub extern "C" fn pci_wake_from_d3(pdev: *mut PciDev, enable: bool) -> c_int {
    pci_enable_wake(pdev, 3, enable)
}

/// `int pcix_get_mmrbc(struct pci_dev *pdev)` (pci.h) - PCI-X Maximum
/// Memory Read Byte Count. The KPI has no PCI-X capability model, so this
/// reports 0 (the driver's "not PCI-X" branch) instead of reading a
/// capability that may not exist.
///
/// # Safety (caller contract)
/// `pdev` must be a live device.
#[unsafe(no_mangle)]
pub extern "C" fn pcix_get_mmrbc(pdev: *mut PciDev) -> c_int {
    if pdev.is_null() {
        return -EINVAL;
    }
    0
}

/// `int pcix_set_mmrbc(struct pci_dev *pdev, int mmrbc)` (pci.h) -
/// PCI-X read byte count. No PCI-X capability is modeled: returns
/// `-EINVAL` (Linux's error when there is no PCI-X capability), never a
/// fake success.
///
/// # Safety (caller contract)
/// `pdev` must be a live device.
#[unsafe(no_mangle)]
pub extern "C" fn pcix_set_mmrbc(pdev: *mut PciDev, _mmrbc: c_int) -> c_int {
    if pdev.is_null() {
        return -EINVAL;
    }
    -EINVAL
}

/// `int pci_channel_offline(struct pci_dev *pdev)` (pci.h) -
/// `pdev->error_state != pci_channel_io_normal`. No error-recovery state
/// is modeled (the field does not exist), so a device is always online:
/// 0.
///
/// # Safety (caller contract)
/// `pdev` must be a live device.
#[unsafe(no_mangle)]
pub extern "C" fn pci_channel_offline(pdev: *mut PciDev) -> c_int {
    let _ = pdev;
    0
}

/// `int pci_read_config_word(struct pci_dev *pdev, int where, u16 *val)`
/// (pci.h) - read a 16-bit config word. Returns 0, `-EINVAL` (NULL
/// `pdev`/`val`) or `-ENODEV` (absent function).
///
/// # Safety (caller contract)
/// `pdev` must be NULL or a live device; `val` must address writable
/// `u16` storage.
#[unsafe(no_mangle)]
pub extern "C" fn pci_read_config_word(
    pdev: *mut PciDev,
    where_: c_int,
    val: *mut u16,
) -> c_int {
    if pdev.is_null() || val.is_null() {
        return -EINVAL;
    }
    let addr = pdev_address(pdev);
    if !addr.present() {
        return -ENODEV;
    }
    // SAFETY: config-space read via the arch primitive; `val` writable per
    // the contract.
    unsafe {
        val.write(addr.read_config_u16(where_ as u32));
    }
    0
}

/// `void *pci_ioremap_bar(struct pci_dev *pdev, int bar)` (pci.h) -
/// map a memory BAR for CPU access: the whole BAR is mapped uncached via
/// [`crate::linuxkpi::io::ioremap`] and the mapped CPU address returned
/// (never `HHDM_BASE + phys` - see `pci_iomap`). Returns NULL for a
/// NULL/absent device, an I/O-space or unimplemented BAR (Linux also
/// refuses I/O BARs here and callers fall back to `pci_iomap`), a
/// zero-length BAR, or an unmappable range. This is the entry point the
/// vendored e1000 driver uses for BAR0 (`hw->hw_addr = pci_ioremap_bar(...)`)
/// and every `readl`/`writel`/`readb`/`writeb` in it goes through that
/// pointer.
///
/// # Safety (caller contract)
/// As `pci_iomap`; the returned range is device MMIO. Release with
/// `iounmap`.
#[unsafe(no_mangle)]
pub extern "C" fn pci_ioremap_bar(pdev: *mut PciDev, bar: c_int) -> *mut c_void {
    if pdev.is_null() || !(0..=5).contains(&bar) {
        return core::ptr::null_mut();
    }
    let addr = pdev_address(pdev);
    if !addr.present() {
        return core::ptr::null_mut();
    }
    let Some((phys, size)) = addr.read_bar(bar as u32) else {
        return core::ptr::null_mut();
    };
    let mapped = crate::linuxkpi::io::ioremap(phys.as_u64(), size);
    if mapped.is_null() {
        crate::dprintln!(
            "[linuxkpi] pci_ioremap_bar failed bdf={:#x} bar={bar} phys={:#x} size={:#x}",
            pdev_bdf(pdev),
            phys.as_u64(),
            size
        );
    }
    mapped
}
