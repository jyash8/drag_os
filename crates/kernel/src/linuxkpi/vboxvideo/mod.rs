//! Rust-side glue for the vendored Linux v6.12 `vboxvideo` driver.
//!
//! The driver source under `linux-src/` stays unmodified. The build script
//! compiles it behind the `oracle-vboxvideo` feature and force-includes
//! `include/linux/vbox_kpi_ext.h`, which emits a module entry point that calls
//! `pci_register_driver(&vbox_pci_driver)`. This module only registers that
//! driver before the DragOS PCI scan.

use core::ffi::c_int;

#[cfg(not(feature = "oracle-vboxvideo"))]
const ENODEV: c_int = 19;

#[cfg(feature = "oracle-vboxvideo")]
static REGISTERED: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// `int __kpi_module_init_vbox_pci_driver(void)` / exit wrapper emitted by
/// the build adapter around the driver's static `vbox_pci_driver`.
///
/// SAFETY: no arguments; the init wrapper only calls `pci_register_driver`
/// on the driver's static struct, and is called once from single-threaded
/// boot before the PCI scan.
#[cfg(feature = "oracle-vboxvideo")]
unsafe extern "C" {
    fn __kpi_module_init_vbox_pci_driver() -> c_int;
    fn __kpi_module_exit_vbox_pci_driver();
}

/// Register the Linux vboxvideo PCI driver with the KPI PCI registry.
/// Idempotent. Returns 0 on success, or `-ENODEV` when the feature is off.
pub fn register() -> c_int {
    #[cfg(feature = "oracle-vboxvideo")]
    {
        if REGISTERED.swap(true, core::sync::atomic::Ordering::AcqRel) {
            return 0;
        }
        // SAFETY: see the extern block contract above.
        let rc = unsafe { __kpi_module_init_vbox_pci_driver() };
        if rc != 0 {
            REGISTERED.store(false, core::sync::atomic::Ordering::Release);
        }
        rc
    }
    #[cfg(not(feature = "oracle-vboxvideo"))]
    {
        ENODEV
    }
}

/// Unregister the driver (module-unload shape; no caller in the tree yet).
pub fn unregister() -> c_int {
    #[cfg(feature = "oracle-vboxvideo")]
    {
        if !REGISTERED.swap(false, core::sync::atomic::Ordering::AcqRel) {
            return 0;
        }
        // SAFETY: registered above; the exit wrapper only calls
        // `pci_unregister_driver` on the driver's static struct.
        unsafe { __kpi_module_exit_vbox_pci_driver() };
        0
    }
    #[cfg(not(feature = "oracle-vboxvideo"))]
    {
        ENODEV
    }
}
