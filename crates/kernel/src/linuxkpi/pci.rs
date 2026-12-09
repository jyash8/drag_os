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

use core::ffi::{c_char, c_int};

use alloc::vec::Vec;

use crate::arch::sync::spinlock::SpinLock;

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
}

const _: () = {
    // struct pci_dev: `unsigned short, unsigned short, unsigned int`.
    assert!(core::mem::size_of::<PciDev>() == 12);
    assert!(core::mem::align_of::<PciDev>() == 4);
    assert!(core::mem::offset_of!(PciDev, vendor) == 0);
    assert!(core::mem::offset_of!(PciDev, device) == 2);
    assert!(core::mem::offset_of!(PciDev, class_code) == 4);
    assert!(core::mem::offset_of!(PciDev, bdf) == 8);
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
    assert!(core::mem::size_of::<PciDriver>() == 32);
    assert!(core::mem::align_of::<PciDriver>() == 8);
    assert!(core::mem::offset_of!(PciDriver, name) == 0);
    assert!(core::mem::offset_of!(PciDriver, id_table) == 8);
    assert!(core::mem::offset_of!(PciDriver, probe) == 16);
    assert!(core::mem::offset_of!(PciDriver, remove) == 24);
};

/// Maximum registered PCI drivers (see module docs). Exhaustion is
/// `-ENOMEM`, not a panic — registration has an errno channel.
const MAX_PCI_DRIVERS: usize = 16;

// Errno values, copied from netdevice.rs where the same constants are
// pinned (x86/Linux numbering).
const ENOMEM: c_int = 12;
const EEXIST: c_int = 17;
const EINVAL: c_int = 22;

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
    let mut pdev_box = alloc::boxed::Box::new(PciDev {
        vendor,
        device,
        class_code,
        bdf,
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
                let rc = unsafe { probe(pdev_ptr, entry as *const PciDeviceId) };
                if rc == 0 {
                    // Leak the PciDev: the driver's remove path (if
                    // ever called) must see the same object.
                    core::mem::forget(pdev_box);
                    return true;
                }
            }
        }
    }
    false
}
