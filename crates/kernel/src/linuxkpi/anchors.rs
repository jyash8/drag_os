//! Symbol-retention anchors for every C-visible LinuxKPI entry point
//! defined by the sibling modules in this directory (`hooks`,
//! `workqueue`, `timer`, `dma`, `netdevice`).
//!
//! # The GC-stripping problem this solves
//!
//! The kernel is a library crate (`src/lib.rs`, `pub mod linuxkpi;`)
//! linked into the binary crate (`src/main.rs`, `kernel_main`) with
//! `-Tkernel.ld` (`.cargo/config.toml`). Nothing in the kernel calls
//! the C KPI symbols yet — they exist purely so that future C drivers
//! link — so nothing references `kpi_print`, `queue_work`,
//! `dma_alloc_coherent`, etc. On an rlib-linked kernel with
//! per-item section garbage collection, unreferenced
//! `#[unsafe(no_mangle)]` functions and statics are stripped from
//! the final image (parent verified with `nm`: only `jiffies` and
//! the Rust-side `tick_update_cpu0` survive, pulled in by the vDSO
//! tick call in `crates/kernel/src/vdso.rs`, which references
//! `tick_update_cpu0`, which in turn references `jiffies`).
//!
//! The fix that stays inside this directory is reachability:
//! `KPI_ANCHORS` below is a `#[used]` static whose initializer
//! references every defined KPI entry point by its Rust symbol
//! path. `#[used]` makes the compiler emit the table even though
//! no Rust code reads it, the explicit
//! `.rodata.linuxkpi_anchors` section gives it a stable home, and
//! `pub mod anchors;` under `pub mod linuxkpi;` keeps it reachable
//! from the crate root rather than a dead private item. The table's
//! relocations then keep the referenced functions/statics alive
//! through the final link. A renamed or removed KPI item breaks
//! compilation here, loudly, by design: this list is the registry.
//! Adding a new `#[unsafe(no_mangle)]` item to a sibling module
//! requires adding an anchor entry (and bumping
//! `KPI_ANCHOR_COUNT`) in the same change.
//!
//! # What the table stores (and never does)
//!
//! Plain `*const ()` addresses — function addresses for the entry
//! points, variable addresses (`addr_of!`) for the two exported
//! statics (`system_wq`, `jiffies`). The table is never called
//! through and never dereferenced; it exists only to create
//! link-time relocations and to be inspected with `nm`. Storing
//! addresses instead of typed function pointers avoids 68
//! signature spellings while the explicit `as extern "C" fn(...)`
//! casts below still pin each signature: a signature change in a
//! sibling module fails to compile here instead of silently
//! anchoring a wrong type. There are no `unsafe` blocks in this
//! file (address-taking and pointer casts are safe operations;
//! the `unsafe(link_section)` attribute is justified below).
//! (Parent integration note: fn->`*const ()` casts are const-eval
//! legal in statics; fn->`usize` casts are not — do not "simplify"
//! this back to integers.)
//!
//! # Linker-script caveat (contingency, not applied here)
//!
//! `kernel.ld` currently has no `KEEP()` directives (plain
//! `*(.text*)` / `*(.rodata*)` / `*(.data*)` / `*(.bss*)`), and
//! `.cargo/config.toml` passes no `--gc-sections` or
//! `--whole-archive` flags of its own, so retention relies on the
//! rustc target defaults plus `#[used]`. If the parent's `nm`
//! verification (see `README.md`, "Symbol retention (item 3)")
//! shows `KPI_ANCHORS` or any anchored symbol missing, the
//! drafted one-line `KEEP(*(.rodata.linuxkpi_anchors))` patch for
//! `kernel.ld` in that README section is the contingency. It is
//! deliberately not applied from here: `kernel.ld` is a
//! sensitive file (AGENTS.md) and the patch is the parent's call.

use core::ffi::{c_char, c_int, c_void};

use super::dma::DmaAddr;
use super::hooks::{KpiMutex, KpiSpinLock};
use super::idr::Idr;
use super::kref::Kref;
use super::napi::NapiStruct;
use super::netdevice::{NetDevice, NetdevQueue, Skb, SkbFrag};
use super::pci::PciDriver;

unsafe extern "C" {
    /// Defined by the C oracle archive (`crates/linuxkpi/oracle/virtio_net.c`,
    /// linked via the linuxkpi crate's build.rs). Anchored so the archive
    /// member is pulled into the kernel image; calling it from kernel
    /// init is parent wiring (see TRANSPORT.md §4).
    fn virtio_net_driver_init() -> c_int;
    /// Poll entry point of the C oracle (harvest RX, reap TX).
    /// Anchored for the same reason; called from the kernel net
    /// poll path in oracle mode (stage-1 poll transport).
    fn virtio_net_poll(dev: *mut NetDevice, budget: c_int) -> c_int;
}

/// Call the C oracle's driver registration (stage-1 live bring-up).
/// Called once from kernel init before PCI scan; registers the
/// static `vnet_pci_driver` with the KPI PCI registry.
pub fn call_virtio_net_driver_init() -> c_int {
    // SAFETY: the C entry point takes no arguments and only records
    // its static driver struct (pci_register_driver contract); the
    // kernel heap/registries it touches are up by call time and it
    // is called exactly once (boot is single-threaded here).
    unsafe { virtio_net_driver_init() }
}

/// Call the C oracle's poll on a registered device (stage-1 poll
/// transport: harvests RX into `netif_receive_skb`, reaps TX).
///
/// # Safety
/// `dev` must be the live registered oracle device (from
/// `netdevice::lookup_registered`); poll is atomic-safe per the
/// C contract (GFP_ATOMIC refill, leaf locks).
pub fn call_virtio_net_poll(dev: *mut NetDevice, budget: c_int) -> c_int {
    // A KPI e1000 device may be registered under the same "eth0" name; the C
    // virtio poll must never run against it (it would read virtio
    // capabilities out of an e1000 BAR). The e1000 driver's RX is
    // IRQ/NAPI driven, so there is no synchronous Rust-side poll to run:
    // report 0 frames drained, never a fake receive.
    if super::e1000::owns_netdev(dev) {
        return 0;
    }
    // SAFETY: caller contract above.
    unsafe { virtio_net_poll(dev, budget) }
}
use super::timer::{TimerCallback, TimerList};
use super::workqueue::{WorkStruct, WorkqueueStruct};

/// Number of anchored symbols: 234 function entry points (incl. the
/// C oracle's `virtio_net_driver_init`/`virtio_net_poll`, the 8
/// crate-allocator entry points, and the gfx/net extension family:
/// kref 5, idr 8, napi 18, netdevice 39, sleeps 3, crate dup helpers 3,
/// pci drvdata/resource 5, pci managed/region 7, pci core 16, io 29,
/// genalloc 9, dma 8, mm 6, irq 2, workqueue 6), plus the `system_wq`,
/// `jiffies` and `system_state` statics. Keep in sync with the table
/// below (a length mismatch is a compile error).
pub const KPI_ANCHOR_COUNT: usize = 417;

// SAFETY (`unsafe(link_section)` attribute, edition 2024): the
// section name is an ordinary allocatable read-only-style name
// (`.rodata.linuxkpi_anchors`, already matched by kernel.ld's
// `*(.rodata*)` glob) holding only plain address words that are
// never dereferenced or called through from this file. Placing
// the table there changes no code/data semantics, alignment, or
// permissions; it only gives the linker a stable, greppable
// input section for the table (and for the contingency `KEEP`).
/// Wrapper so the table can be a `static` (`*const ()` is not `Sync`).
/// SAFETY: the table is never dereferenced or called through; sharing
/// it between threads only exposes immutable addresses.
pub struct AnchorTable(pub [*const (); KPI_ANCHOR_COUNT]);

// SAFETY: see AnchorTable doc — immutable addresses, never dereferenced.
unsafe impl Sync for AnchorTable {}

#[used]
#[unsafe(link_section = ".rodata.linuxkpi_anchors")]
pub static KPI_ANCHORS: AnchorTable = AnchorTable([
    // --- hooks.rs: kpi_* hooks declared in crates/linuxkpi/src/lib.rs
    (super::hooks::kpi_print as extern "C" fn(c_int, *const u8, usize)) as *const (),
    (super::hooks::kpi_spin_lock as extern "C" fn(*mut KpiSpinLock)) as *const (),
    (super::hooks::kpi_spin_unlock as extern "C" fn(*mut KpiSpinLock)) as *const (),
    (super::hooks::kpi_spin_lock_irqsave as extern "C" fn(*mut KpiSpinLock) -> usize) as *const (),
    (super::hooks::kpi_spin_unlock_irqrestore as extern "C" fn(*mut KpiSpinLock, usize)) as *const (),
    (super::hooks::kpi_spin_trylock as extern "C" fn(*mut KpiSpinLock) -> c_int) as *const (),
    (super::hooks::kpi_mutex_init as extern "C" fn(*mut KpiMutex)) as *const (),
    (super::hooks::kpi_mutex_lock as extern "C" fn(*mut KpiMutex)) as *const (),
    (super::hooks::kpi_mutex_unlock as extern "C" fn(*mut KpiMutex)) as *const (),
    (super::hooks::kpi_mutex_trylock as extern "C" fn(*mut KpiMutex) -> c_int) as *const (),
    (super::hooks::kpi_udelay as extern "C" fn(u32)) as *const (),
    (super::hooks::kpi_mdelay as extern "C" fn(u32)) as *const (),
    (super::hooks::udelay as extern "C" fn(u32)) as *const (),
    (super::hooks::mdelay as extern "C" fn(u32)) as *const (),
    (super::hooks::kpi_bug_on as extern "C" fn(c_int, *const c_char, c_int, *const c_char))
        as *const (),
    (super::hooks::kpi_warn_on
        as extern "C" fn(c_int, *const c_char, c_int, *const c_char) -> c_int) as *const (),
    // --- hooks.rs: C-name wrappers (include/linux/spinlock.h, mutex.h)
    (super::hooks::spin_lock_init as extern "C" fn(*mut KpiSpinLock)) as *const (),
    (super::hooks::spin_lock as extern "C" fn(*mut KpiSpinLock)) as *const (),
    (super::hooks::spin_unlock as extern "C" fn(*mut KpiSpinLock)) as *const (),
    (super::hooks::spin_trylock as extern "C" fn(*mut KpiSpinLock) -> c_int) as *const (),
    (super::hooks::spin_lock_irqsave as extern "C" fn(*mut KpiSpinLock) -> usize) as *const (),
    (super::hooks::spin_unlock_irqrestore as extern "C" fn(*mut KpiSpinLock, usize)) as *const (),
    (super::hooks::mutex_init as extern "C" fn(*mut KpiMutex)) as *const (),
    (super::hooks::mutex_lock as extern "C" fn(*mut KpiMutex)) as *const (),
    (super::hooks::mutex_unlock as extern "C" fn(*mut KpiMutex)) as *const (),
    (super::hooks::mutex_trylock as extern "C" fn(*mut KpiMutex) -> c_int) as *const (),
    // printk is truly variadic (`mut ap: ...`); the variadic fn-pointer
    // spelling below pins that signature (a plain-VaList regression
    // would fail to compile here).
    (super::hooks::printk as unsafe extern "C" fn(*const c_char, ...) -> c_int) as *const (),
    // --- workqueue.rs (include/linux/workqueue.h): variable, then fns
    core::ptr::addr_of!(super::workqueue::system_wq) as *const (),
    (super::workqueue::queue_work as extern "C" fn(*mut WorkqueueStruct, *mut WorkStruct) -> bool)
        as *const (),
    (super::workqueue::flush_work as extern "C" fn(*mut WorkStruct)) as *const (),
    // --- timer.rs (include/linux/timer.h): variable, then fns
    core::ptr::addr_of!(super::timer::jiffies) as *const (),
    (super::timer::timer_setup as extern "C" fn(*mut TimerList, Option<TimerCallback>, u32))
        as *const (),
    (super::timer::mod_timer as extern "C" fn(*mut TimerList, u64) -> c_int) as *const (),
    (super::timer::del_timer as extern "C" fn(*mut TimerList) -> c_int) as *const (),
    // --- dma.rs (include/linux/dma-mapping.h)
    (super::dma::dma_alloc_coherent
        as extern "C" fn(*mut c_void, usize, *mut DmaAddr, u32) -> *mut c_void) as *const (),
    (super::dma::dma_free_coherent as extern "C" fn(*mut c_void, usize, *mut c_void, DmaAddr))
        as *const (),
    (super::dma::dma_map_single as extern "C" fn(*mut c_void, *mut c_void, usize, c_int) -> DmaAddr)
        as *const (),
    (super::dma::dma_unmap_single as extern "C" fn(*mut c_void, DmaAddr, usize, c_int)) as *const (),
    (super::dma::dma_sync_single_for_cpu as extern "C" fn(*mut c_void, DmaAddr, usize, c_int))
        as *const (),
    (super::dma::dma_sync_single_for_device as extern "C" fn(*mut c_void, DmaAddr, usize, c_int))
        as *const (),
    // --- netdevice.rs (include/linux/netdevice.h, skbuff.h)
    (super::netdevice::alloc_etherdev as extern "C" fn(usize) -> *mut NetDevice) as *const (),
    (super::netdevice::free_netdev as extern "C" fn(*mut NetDevice)) as *const (),
    (super::netdevice::register_netdev as extern "C" fn(*mut NetDevice) -> c_int) as *const (),
    (super::netdevice::unregister_netdev as extern "C" fn(*mut NetDevice)) as *const (),
    (super::netdevice::alloc_skb as extern "C" fn(u32, u32) -> *mut Skb) as *const (),
    (super::netdevice::dev_alloc_skb as extern "C" fn(u32, u32) -> *mut Skb) as *const (),
    (super::netdevice::kfree_skb as extern "C" fn(*mut Skb)) as *const (),
    (super::netdevice::consume_skb as extern "C" fn(*mut Skb)) as *const (),
    (super::netdevice::netif_receive_skb as extern "C" fn(*mut NetDevice, *mut Skb) -> c_int) as *const (),
    // --- pci.rs (include/linux/pci.h)
    (super::pci::pci_register_driver as extern "C" fn(*mut PciDriver) -> c_int) as *const (),
    (super::pci::pci_unregister_driver as extern "C" fn(*mut PciDriver)) as *const (),
    (super::pci::pci_enable_device as extern "C" fn(*mut super::pci::PciDev) -> c_int) as *const (),
    (super::pci::pci_set_master as extern "C" fn(*mut super::pci::PciDev)) as *const (),
    (super::pci::pci_iomap as extern "C" fn(*mut super::pci::PciDev, c_int, usize) -> *mut c_void)
        as *const (),
    (super::pci::iounmap as extern "C" fn(*mut c_void)) as *const (),
    // --- irq.rs (include/linux/interrupt.h)
    (super::irq::request_irq
        as extern "C" fn(u32, Option<super::irq::IrqHandler>, usize, *const c_char, *mut c_void)
            -> c_int) as *const (),
    (super::irq::free_irq as extern "C" fn(u32, *mut c_void)) as *const (),
    // --- virtio.rs (include/linux/virtio.h parent-required definitions)
    (super::virtio::kpi_virtio_capability_base
        as unsafe extern "C" fn(*mut super::pci::PciDev, u32, *mut u32) -> *mut u8) as *const (),
    (super::virtio::kpi_virtio_irq_vector
        as unsafe extern "C" fn(*mut super::pci::PciDev) -> u32) as *const (),
    // --- wait.rs (include/linux/wait.h)
    (super::wait::init_waitqueue_head as extern "C" fn(*mut super::wait::WaitQueueHead))
        as *const (),
    // --- crates/linuxkpi allocator family (include/linux/slab.h):
    // anchored together so a pairing symbol (`kfree`/`kvfree`) can
    // never be GC'd while its allocation counterpart survives.
    (::linuxkpi::kmalloc as extern "C" fn(usize, u32) -> *mut u8) as *const (),
    (::linuxkpi::kzalloc as extern "C" fn(usize, u32) -> *mut u8) as *const (),
    (::linuxkpi::kcalloc as extern "C" fn(usize, usize, u32) -> *mut u8) as *const (),
    (::linuxkpi::kmalloc_array as extern "C" fn(usize, usize, u32) -> *mut u8) as *const (),
    (::linuxkpi::kvzalloc as extern "C" fn(usize, u32) -> *mut u8) as *const (),
    (::linuxkpi::kzmalloc as extern "C" fn(usize, u32) -> *mut u8) as *const (),
    (::linuxkpi::kfree as extern "C" fn(*mut u8)) as *const (),
    (::linuxkpi::kvfree as extern "C" fn(*mut u8)) as *const (),
    // --- devres.rs (runtime device-managed allocations and list_del)
    (super::devres::devm_kcalloc as extern "C" fn(*mut c_void, usize, usize, u32) -> *mut c_void) as *const (),
    (super::devres::devm_gen_pool_create as extern "C" fn(*mut c_void, c_int, c_int, *const c_char) -> *mut super::genalloc::GenPool) as *const (),
    (super::devres::devm_arch_phys_wc_add as extern "C" fn(*mut c_void, usize, usize) -> c_int) as *const (),
    (super::devres::list_del as extern "C" fn(*mut c_void)) as *const (),
    // --- crate duplicate helpers (include/linux/slab.h): same allocator
    // family, anchored beside their kmalloc/kfree pair.
    (::linuxkpi::kmemdup as extern "C" fn(*const u8, usize, u32) -> *mut u8) as *const (),
    (::linuxkpi::kstrdup as extern "C" fn(*const c_char, u32) -> *mut c_char) as *const (),
    (::linuxkpi::kstrndup as extern "C" fn(*const c_char, usize, u32) -> *mut c_char) as *const (),
    // --- hooks.rs: sleep-shaped delays (include/linux/kernel.h)
    (super::hooks::msleep as extern "C" fn(u32)) as *const (),
    (super::hooks::usleep_range as extern "C" fn(u64, u64)) as *const (),
    // --- kref.rs (include/linux/kref.h)
    (super::kref::kref_init as extern "C" fn(*mut Kref)) as *const (),
    (super::kref::kref_get as extern "C" fn(*mut Kref)) as *const (),
    (super::kref::kref_get_unless_zero as extern "C" fn(*mut Kref) -> c_int) as *const (),
    (super::kref::kref_put as extern "C" fn(*mut Kref, Option<super::kref::KrefRelease>) -> c_int)
        as *const (),
    (super::kref::kref_read as extern "C" fn(*const Kref) -> u32) as *const (),
    // --- idr.rs (include/linux/idr.h)
    (super::idr::idr_init as extern "C" fn(*mut Idr)) as *const (),
    (super::idr::idr_destroy as extern "C" fn(*mut Idr)) as *const (),
    (super::idr::idr_alloc as extern "C" fn(*mut Idr, *mut c_void, c_int, c_int, u32) -> c_int)
        as *const (),
    (super::idr::idr_alloc_u32
        as extern "C" fn(*mut Idr, *mut c_void, *mut u32, usize, u32) -> c_int) as *const (),
    (super::idr::idr_find as extern "C" fn(*const Idr, usize) -> *mut c_void) as *const (),
    (super::idr::idr_get_next as extern "C" fn(*mut Idr, *mut c_int) -> *mut c_void) as *const (),
    (super::idr::idr_remove as extern "C" fn(*mut Idr, usize)) as *const (),
    (super::idr::idr_is_empty as extern "C" fn(*const Idr) -> bool) as *const (),
    // --- napi.rs (include/linux/netdevice.h NAPI surface)
    (super::napi::netif_napi_add
        as extern "C" fn(*mut NetDevice, *mut NapiStruct, Option<super::napi::NapiPollFn>, c_int))
        as *const (),
    (super::napi::netif_napi_del as extern "C" fn(*mut NapiStruct)) as *const (),
    (super::napi::napi_enable as extern "C" fn(*mut NapiStruct)) as *const (),
    (super::napi::napi_disable as extern "C" fn(*mut NapiStruct)) as *const (),
    (super::napi::napi_schedule as extern "C" fn(*mut NapiStruct)) as *const (),
    (super::napi::napi_schedule_prep as extern "C" fn(*mut NapiStruct) -> bool) as *const (),
    (super::napi::napi_reschedule as extern "C" fn(*mut NapiStruct) -> bool) as *const (),
    (super::napi::napi_complete_done as extern "C" fn(*mut NapiStruct, c_int) -> bool) as *const (),
    (super::napi::napi_complete as extern "C" fn(*mut NapiStruct)) as *const (),
    (super::napi::__napi_schedule as extern "C" fn(*mut NapiStruct)) as *const (),
    (super::napi::__napi_schedule_irqoff as extern "C" fn(*mut NapiStruct)) as *const (),
    // --- netdevice.rs receive-path additions
    (super::netdevice::eth_type_trans as extern "C" fn(*mut Skb, *mut NetDevice) -> u16)
        as *const (),
    (super::netdevice::netif_rx as extern "C" fn(*mut Skb) -> c_int) as *const (),
    (super::netdevice::netif_carrier_on as extern "C" fn(*mut NetDevice)) as *const (),
    (super::netdevice::netif_carrier_off as extern "C" fn(*mut NetDevice)) as *const (),
    (super::netdevice::netif_carrier_ok as extern "C" fn(*const NetDevice) -> c_int) as *const (),
    // --- pci.rs device-model name + drvdata + BAR resource queries
    (super::pci::pci_name as extern "C" fn(*const super::pci::PciDev) -> *const c_char) as *const (),
    (super::pci::pci_set_drvdata as extern "C" fn(*mut super::pci::PciDev, *mut c_void))
        as *const (),
    (super::pci::pci_get_drvdata as extern "C" fn(*mut super::pci::PciDev) -> *mut c_void)
        as *const (),
    (super::pci::pci_resource_start as extern "C" fn(*mut super::pci::PciDev, c_int) -> usize)
        as *const (),
    (super::pci::pci_resource_len as extern "C" fn(*mut super::pci::PciDev, c_int) -> usize)
        as *const (),
    (super::pci::pci_resource_flags as extern "C" fn(*mut super::pci::PciDev, c_int) -> usize)
        as *const (),
    (super::pci::pci_request_region
        as extern "C" fn(*mut super::pci::PciDev, c_int, *const c_char) -> c_int) as *const (),
    (super::pci::pci_release_region as extern "C" fn(*mut super::pci::PciDev, c_int)) as *const (),
    (super::pci::pcim_request_region
        as extern "C" fn(*mut super::pci::PciDev, c_int, *const c_char) -> c_int) as *const (),
    (super::pci::pcim_enable_device as extern "C" fn(*mut super::pci::PciDev) -> c_int)
        as *const (),
    (super::pci::pcim_iomap_range
        as extern "C" fn(*mut super::pci::PciDev, c_int, usize, usize) -> *mut c_void)
        as *const (),
    (super::pci::pcim_iomap as extern "C" fn(*mut super::pci::PciDev, c_int, usize) -> *mut c_void)
        as *const (),
    (super::pci::pcim_iounmap as extern "C" fn(*mut super::pci::PciDev, *mut c_void)) as *const (),
    (super::pci::pcim_iomap_regions
        as extern "C" fn(*mut super::pci::PciDev, c_int, *const c_char) -> c_int) as *const (),
    (super::pci::pcim_iomap_table
        as extern "C" fn(*mut super::pci::PciDev) -> *mut *mut c_void) as *const (),
    (super::pci::pcim_set_mwi as extern "C" fn(*mut super::pci::PciDev) -> c_int) as *const (),
    // --- io.rs (include/linux/io.h): MMIO accessors, mappings, port I/O
    (super::io::ioremap as extern "C" fn(u64, usize) -> *mut c_void) as *const (),
    (super::io::ioremap_wc as extern "C" fn(u64, usize) -> *mut c_void) as *const (),
    (super::io::readb as extern "C" fn(*const c_void) -> u8) as *const (),
    (super::io::readw as extern "C" fn(*const c_void) -> u16) as *const (),
    (super::io::readl as extern "C" fn(*const c_void) -> u32) as *const (),
    (super::io::readq as extern "C" fn(*const c_void) -> u64) as *const (),
    (super::io::writeb as extern "C" fn(u8, *mut c_void)) as *const (),
    (super::io::writew as extern "C" fn(u16, *mut c_void)) as *const (),
    (super::io::writel as extern "C" fn(u32, *mut c_void)) as *const (),
    (super::io::writeq as extern "C" fn(u64, *mut c_void)) as *const (),
    (super::io::readb_relaxed as extern "C" fn(*const c_void) -> u8) as *const (),
    (super::io::readw_relaxed as extern "C" fn(*const c_void) -> u16) as *const (),
    (super::io::readl_relaxed as extern "C" fn(*const c_void) -> u32) as *const (),
    (super::io::readq_relaxed as extern "C" fn(*const c_void) -> u64) as *const (),
    (super::io::writeb_relaxed as extern "C" fn(u8, *mut c_void)) as *const (),
    (super::io::writew_relaxed as extern "C" fn(u16, *mut c_void)) as *const (),
    (super::io::writel_relaxed as extern "C" fn(u32, *mut c_void)) as *const (),
    (super::io::writeq_relaxed as extern "C" fn(u64, *mut c_void)) as *const (),
    (super::io::memcpy_fromio as extern "C" fn(*mut c_void, *const c_void, usize)) as *const (),
    (super::io::memcpy_toio as extern "C" fn(*mut c_void, *const c_void, usize)) as *const (),
    (super::io::memset_io as extern "C" fn(*mut c_void, c_int, usize)) as *const (),
    (super::io::inb as extern "C" fn(u16) -> u8) as *const (),
    (super::io::inw as extern "C" fn(u16) -> u16) as *const (),
    (super::io::inl as extern "C" fn(u16) -> u32) as *const (),
    (super::io::outb as extern "C" fn(u8, u16)) as *const (),
    (super::io::outw as extern "C" fn(u16, u16)) as *const (),
    (super::io::outl as extern "C" fn(u32, u16)) as *const (),
    // --- genalloc.rs (include/linux/genalloc.h)
    (super::genalloc::gen_pool_create
        as extern "C" fn(c_int, c_int) -> *mut super::genalloc::GenPool) as *const (),
    (super::genalloc::gen_pool_add_virt
        as extern "C" fn(*mut super::genalloc::GenPool, usize, u64, usize, c_int) -> c_int)
        as *const (),
    (super::genalloc::gen_pool_alloc
        as extern "C" fn(*mut super::genalloc::GenPool, usize) -> usize) as *const (),
    (super::genalloc::gen_pool_dma_alloc
        as extern "C" fn(*mut super::genalloc::GenPool, usize, *mut u64) -> *mut c_void)
        as *const (),
    (super::genalloc::gen_pool_free
        as extern "C" fn(*mut super::genalloc::GenPool, usize, usize)) as *const (),
    (super::genalloc::gen_pool_virt_to_phys
        as extern "C" fn(*mut super::genalloc::GenPool, usize) -> u64) as *const (),
    (super::genalloc::gen_pool_destroy
        as extern "C" fn(*mut super::genalloc::GenPool)) as *const (),
    (super::genalloc::gen_pool_size
        as extern "C" fn(*mut super::genalloc::GenPool) -> usize) as *const (),
    (super::genalloc::gen_pool_avail
        as extern "C" fn(*mut super::genalloc::GenPool) -> usize) as *const (),
    // --- e1000 link-completeness family (phase 3): every C-visible entry
    // point the unmodified Linux e1000 objects reference. The C driver is
    // the only consumer; anchoring keeps them alive when it is not linked.
    // pci.rs: core helpers over the arch config-space primitive
    (super::pci::pci_enable_device_mem as extern "C" fn(*mut super::pci::PciDev) -> c_int)
        as *const (),
    (super::pci::pci_disable_device as extern "C" fn(*mut super::pci::PciDev)) as *const (),
    (super::pci::pci_select_bars as extern "C" fn(*mut super::pci::PciDev, usize) -> c_int)
        as *const (),
    (super::pci::pci_request_selected_regions
        as extern "C" fn(*mut super::pci::PciDev, c_int, *const c_char) -> c_int) as *const (),
    (super::pci::pci_release_selected_regions as extern "C" fn(*mut super::pci::PciDev, c_int))
        as *const (),
    (super::pci::pci_set_mwi as extern "C" fn(*mut super::pci::PciDev) -> c_int) as *const (),
    (super::pci::pci_clear_mwi as extern "C" fn(*mut super::pci::PciDev)) as *const (),
    (super::pci::pci_save_state as extern "C" fn(*mut super::pci::PciDev) -> c_int) as *const (),
    (super::pci::pci_set_power_state as extern "C" fn(*mut super::pci::PciDev, c_int) -> c_int)
        as *const (),
    (super::pci::pci_enable_wake as extern "C" fn(*mut super::pci::PciDev, c_int, bool) -> c_int)
        as *const (),
    (super::pci::pci_wake_from_d3 as extern "C" fn(*mut super::pci::PciDev, bool) -> c_int)
        as *const (),
    (super::pci::pcix_get_mmrbc as extern "C" fn(*mut super::pci::PciDev) -> c_int) as *const (),
    (super::pci::pcix_set_mmrbc as extern "C" fn(*mut super::pci::PciDev, c_int) -> c_int)
        as *const (),
    (super::pci::pci_channel_offline as extern "C" fn(*mut super::pci::PciDev) -> c_int)
        as *const (),
    (super::pci::pci_read_config_word
        as extern "C" fn(*mut super::pci::PciDev, c_int, *mut u16) -> c_int) as *const (),
    (super::pci::pci_ioremap_bar as extern "C" fn(*mut super::pci::PciDev, c_int) -> *mut c_void)
        as *const (),
    // dma.rs: page mapping + mask
    (super::dma::dma_map_page
        as extern "C" fn(*mut c_void, *mut c_void, usize, usize, c_int) -> DmaAddr) as *const (),
    (super::dma::dma_unmap_page as extern "C" fn(*mut c_void, DmaAddr, usize, c_int)) as *const (),
    (super::dma::dma_mapping_error as extern "C" fn(*mut c_void, DmaAddr) -> c_int) as *const (),
    (super::dma::dma_set_mask_and_coherent as extern "C" fn(*mut c_void, u64) -> c_int)
        as *const (),
    // netdevice.rs: netif/tx-queue/skb helpers
    (super::netdevice::netif_running as extern "C" fn(*const NetDevice) -> c_int) as *const (),
    (super::netdevice::netif_xmit_stopped as extern "C" fn(*const NetdevQueue) -> c_int)
        as *const (),
    (super::netdevice::netif_device_detach as extern "C" fn(*mut NetDevice)) as *const (),
    (super::netdevice::netif_device_attach as extern "C" fn(*mut NetDevice)) as *const (),
    (super::netdevice::netif_tx_disable as extern "C" fn(*mut NetDevice)) as *const (),
    (super::netdevice::netdev_sent_queue as extern "C" fn(*mut NetDevice, u32)) as *const (),
    (super::netdevice::netdev_completed_queue as extern "C" fn(*mut NetDevice, u32, u32))
        as *const (),
    (super::netdevice::netdev_reset_queue as extern "C" fn(*mut NetDevice)) as *const (),
    (super::netdevice::netdev_uc_count as extern "C" fn(*const NetDevice) -> c_int) as *const (),
    (super::netdevice::netdev_get_tx_queue as extern "C" fn(*const NetDevice, u32) -> *mut NetdevQueue)
        as *const (),
    (super::netdevice::netdev_xmit_more as extern "C" fn() -> bool) as *const (),
    (super::netdevice::net_ratelimit as extern "C" fn() -> c_int) as *const (),
    (super::netdevice::eth_validate_addr as extern "C" fn(*mut NetDevice) -> c_int) as *const (),
    (super::netdevice::eth_skb_pad as extern "C" fn(*mut Skb) -> c_int) as *const (),
    (super::netdevice::skb_fill_page_desc
        as extern "C" fn(*mut Skb, c_int, *mut c_void, c_int, c_int)) as *const (),
    (super::netdevice::netdev_alloc_frag as extern "C" fn(u32) -> *mut c_void) as *const (),
    (super::netdevice::skb_free_frag as extern "C" fn(*mut c_void)) as *const (),
    (super::netdevice::skb_frag_dma_map
        as extern "C" fn(*mut c_void, *const SkbFrag, usize, usize, c_int) -> u64) as *const (),
    (super::netdevice::skb_cow_head as extern "C" fn(*mut Skb, u32) -> c_int) as *const (),
    (super::netdevice::skb_tx_timestamp as extern "C" fn(*mut Skb)) as *const (),
    (super::netdevice::skb_vlan_tag_present as extern "C" fn(*const Skb) -> c_int) as *const (),
    (super::netdevice::skb_vlan_tag_get as extern "C" fn(*const Skb) -> u16) as *const (),
    (super::netdevice::__vlan_hwaccel_put_tag as extern "C" fn(*mut Skb, u16, u16))
        as *const (),
    (super::netdevice::pskb_trim as extern "C" fn(*mut Skb, u32) -> c_int) as *const (),
    (super::netdevice::__pskb_pull_tail as extern "C" fn(*mut Skb, c_int) -> *mut u8) as *const (),
    (super::netdevice::skb_checksum_none_assert as extern "C" fn(*const Skb) -> c_int)
        as *const (),
    (super::netdevice::skb_checksum_start_offset as extern "C" fn(*const Skb) -> u32)
        as *const (),
    (super::netdevice::skb_network_offset as extern "C" fn(*const Skb) -> c_int) as *const (),
    (super::netdevice::skb_transport_offset as extern "C" fn(*const Skb) -> c_int) as *const (),
    (super::netdevice::skb_tcp_all_headers as extern "C" fn(*const Skb) -> u32) as *const (),
    (super::netdevice::ip_hdr as extern "C" fn(*const Skb) -> *mut u8) as *const (),
    (super::netdevice::ipv6_hdr as extern "C" fn(*const Skb) -> *mut u8) as *const (),
    (super::netdevice::tcp_hdr as extern "C" fn(*const Skb) -> *mut u8) as *const (),
    (super::netdevice::tcp_v6_gso_csum_prep as extern "C" fn(*mut Skb) -> c_int) as *const (),
    // napi.rs: skb helpers
    (super::napi::napi_alloc_skb as extern "C" fn(*mut NapiStruct, u32) -> *mut Skb) as *const (),
    (super::napi::napi_build_skb as extern "C" fn(*mut c_void, u32) -> *mut Skb) as *const (),
    (super::napi::napi_consume_skb as extern "C" fn(*mut Skb, c_int)) as *const (),
    (super::napi::napi_get_frags as extern "C" fn(*mut NapiStruct) -> *mut Skb) as *const (),
    (super::napi::napi_free_frags as extern "C" fn(*mut NapiStruct)) as *const (),
    (super::napi::napi_gro_receive as extern "C" fn(*mut NapiStruct, *mut Skb) -> c_int)
        as *const (),
    (super::napi::napi_gro_frags as extern "C" fn(*mut NapiStruct) -> c_int) as *const (),
    // mm.rs: page allocator + vmalloc
    (super::mm::alloc_page as extern "C" fn(u32) -> *mut super::mm::Page) as *const (),
    (super::mm::page_address as extern "C" fn(*const super::mm::Page) -> *mut c_void) as *const (),
    (super::mm::page_to_phys as extern "C" fn(*mut super::mm::Page) -> u64) as *const (),
    (super::mm::put_page as extern "C" fn(*mut super::mm::Page)) as *const (),
    (super::mm::vzalloc as extern "C" fn(usize) -> *mut c_void) as *const (),
    (super::mm::vfree as extern "C" fn(*const c_void)) as *const (),
    // io.h: repeated MMIO + the HHDM translation
    (super::io::phys_to_virt as extern "C" fn(u64) -> *mut c_void) as *const (),
    (super::io::ioread16_rep as extern "C" fn(*mut c_void, *mut c_void, usize)) as *const (),
    (super::io::iowrite16_rep as extern "C" fn(*mut c_void, *const c_void, usize)) as *const (),
    // irq.rs: handler quiesce
    (super::irq::synchronize_irq as extern "C" fn(u32)) as *const (),
    // workqueue.rs: delayed work + cancellation
    (super::workqueue::schedule_delayed_work
        as extern "C" fn(*mut super::workqueue::DelayedWork, u64) -> bool) as *const (),
    (super::workqueue::cancel_delayed_work_sync
        as extern "C" fn(*mut super::workqueue::DelayedWork) -> bool) as *const (),
    (super::workqueue::cancel_work_sync as extern "C" fn(*mut WorkStruct) -> bool) as *const (),
    // hooks.rs: dev_* print wrappers (variadic, spelled like printk above),
    // strings, scheduler/timestamp helpers, and the system_state static
    core::ptr::addr_of!(super::hooks::system_state) as *const (),
    (super::hooks::dev_err
        as unsafe extern "C" fn(*const super::pci::Device, *const c_char, ...) -> c_int)
        as *const (),
    (super::hooks::dev_warn
        as unsafe extern "C" fn(*const super::pci::Device, *const c_char, ...) -> c_int)
        as *const (),
    (super::hooks::dev_info
        as unsafe extern "C" fn(*const super::pci::Device, *const c_char, ...) -> c_int)
        as *const (),
    (super::hooks::strcpy as extern "C" fn(*mut c_char, *const c_char) -> *mut c_char) as *const (),
    (super::hooks::strcmp as extern "C" fn(*const c_char, *const c_char) -> c_int) as *const (),
    (super::hooks::strscpy as extern "C" fn(*mut c_char, *const c_char, usize) -> isize)
        as *const (),
    (super::hooks::cond_resched as extern "C" fn() -> c_int) as *const (),
    (super::hooks::msleep_interruptible as extern "C" fn(u32)) as *const (),
    (super::hooks::ethtool_op_get_ts_info
        as extern "C" fn(*mut NetDevice, *mut c_void) -> c_int) as *const (),
    (super::hooks::print_hex_dump
        as unsafe extern "C" fn(
            *const c_char,
            *const c_char,
            c_int,
            c_int,
            c_int,
            *const c_void,
            usize,
            bool,
        )) as *const (),
    // --- drm/ (include/drm/drm_device.h, drm_gem.h, drm_gem_vram_helper.h, drm_modeset.h, drm_atomic.h)
    (super::drm::drm_dev_init as extern "C" fn(*mut super::drm::DrmDevice, *const super::drm::DrmDriver, *mut c_void) -> c_int) as *const (),
    (super::drm::drm_dev_alloc as extern "C" fn(*const super::drm::DrmDriver, *mut c_void) -> *mut super::drm::DrmDevice) as *const (),
    (super::drm::drm_devm_alloc as extern "C" fn(*mut c_void, *const super::drm::DrmDriver, usize, usize) -> *mut c_void) as *const (),
    (super::drm::drm_dev_get as extern "C" fn(*mut super::drm::DrmDevice)) as *const (),
    (super::drm::drm_dev_put as extern "C" fn(*mut super::drm::DrmDevice)) as *const (),
    (super::drm::drm_dev_register as extern "C" fn(*mut super::drm::DrmDevice, usize) -> c_int) as *const (),
    (super::drm::drm_dev_unregister as extern "C" fn(*mut super::drm::DrmDevice)) as *const (),
    (super::drm::drm_dev_is_unplugged as extern "C" fn(*const super::drm::DrmDevice) -> bool) as *const (),
    (super::drm::drm_dev_enter as extern "C" fn(*mut super::drm::DrmDevice, *mut c_int) -> bool) as *const (),
    (super::drm::drm_dev_exit as extern "C" fn(c_int)) as *const (),
    (super::drm::drm_drv_uses_atomic_modeset as extern "C" fn(*const super::drm::DrmDevice) -> bool) as *const (),
    (super::drm::drm_core_check_feature as extern "C" fn(*const super::drm::DrmDevice, u32) -> bool) as *const (),
    (super::drm::gem::drm_gem_private_object_init as extern "C" fn(*mut super::drm::DrmDevice, *mut super::drm::gem::DrmGemObject, usize) -> c_int) as *const (),
    (super::drm::gem::drm_gem_object_init as extern "C" fn(*mut super::drm::DrmDevice, *mut super::drm::gem::DrmGemObject, usize) -> c_int) as *const (),
    (super::drm::gem::drm_gem_object_get as extern "C" fn(*mut super::drm::gem::DrmGemObject)) as *const (),
    (super::drm::gem::drm_gem_object_put as extern "C" fn(*mut super::drm::gem::DrmGemObject)) as *const (),
    (super::drm::gem::drm_gem_object_release as extern "C" fn(*mut super::drm::gem::DrmGemObject)) as *const (),
    (super::drm::gem::drm_gem_handle_create as extern "C" fn(*mut super::drm::DrmFile, *mut super::drm::gem::DrmGemObject, *mut u32) -> c_int) as *const (),
    (super::drm::gem::drm_gem_object_lookup as extern "C" fn(*mut super::drm::DrmFile, u32) -> *mut super::drm::gem::DrmGemObject) as *const (),
    (super::drm::gem::drm_gem_handle_delete as extern "C" fn(*mut super::drm::DrmFile, u32) -> c_int) as *const (),
    (super::drm::vram::drm_gem_vram_create as extern "C" fn(*mut super::drm::DrmDevice, usize, usize) -> *mut super::drm::vram::DrmGemVramObject) as *const (),
    (super::drm::vram::drm_gem_vram_put as extern "C" fn(*mut super::drm::vram::DrmGemVramObject)) as *const (),
    (super::drm::vram::drm_gem_vram_free as extern "C" fn(*mut super::drm::vram::DrmGemVramObject)) as *const (),
    (super::drm::vram::drm_gem_vram_pin as extern "C" fn(*mut super::drm::vram::DrmGemVramObject, u64) -> c_int) as *const (),
    (super::drm::vram::drm_gem_vram_unpin as extern "C" fn(*mut super::drm::vram::DrmGemVramObject) -> c_int) as *const (),
    (super::drm::vram::drm_gem_vram_offset as extern "C" fn(*mut super::drm::vram::DrmGemVramObject) -> i64) as *const (),
    (super::drm::vram::drm_gem_vram_kmap as extern "C" fn(*mut super::drm::vram::DrmGemVramObject, *mut bool) -> *mut c_void) as *const (),
    (super::drm::vram::drm_gem_vram_kunmap as extern "C" fn(*mut super::drm::vram::DrmGemVramObject)) as *const (),
    (super::drm::vram::drm_gem_vram_vmap as extern "C" fn(*mut super::drm::vram::DrmGemVramObject) -> *mut c_void) as *const (),
    (super::drm::vram::drm_gem_vram_vunmap as extern "C" fn(*mut super::drm::vram::DrmGemVramObject)) as *const (),
    (super::drm::vram::drm_gem_vram_size as extern "C" fn(*const super::drm::vram::DrmGemVramObject) -> usize) as *const (),
    (super::drm::modeset::drm_mode_config_init as extern "C" fn(*mut super::drm::DrmDevice) -> c_int) as *const (),
    (super::drm::modeset::drm_mode_config_cleanup as extern "C" fn(*mut super::drm::DrmDevice)) as *const (),
    (super::drm::modeset::drm_mode_config_reset as extern "C" fn(*mut super::drm::DrmDevice)) as *const (),
    (super::drm::modeset::drm_mode_object_find as extern "C" fn(*mut super::drm::DrmDevice, u32, u32) -> *mut super::drm::modeset::DrmModeObject) as *const (),
    (super::drm::modeset::drm_universal_plane_init as extern "C" fn(*mut super::drm::DrmDevice, *mut super::drm::modeset::DrmPlane, u32, *const c_void, *const u32, u32, *const u64, u32, *const c_char) -> c_int) as *const (),
    (super::drm::modeset::drm_crtc_init_with_planes as extern "C" fn(*mut super::drm::DrmDevice, *mut super::drm::modeset::DrmCrtc, *mut super::drm::modeset::DrmPlane, *mut super::drm::modeset::DrmPlane, *const c_void, *const c_char) -> c_int) as *const (),
    (super::drm::modeset::drm_encoder_init as extern "C" fn(*mut super::drm::DrmDevice, *mut super::drm::modeset::DrmEncoder, *const c_void, c_int, *const c_char) -> c_int) as *const (),
    (super::drm::modeset::drm_connector_init as extern "C" fn(*mut super::drm::DrmDevice, *mut super::drm::modeset::DrmConnector, *const c_void, c_int) -> c_int) as *const (),
    (super::drm::modeset::drm_connector_attach_encoder as extern "C" fn(*mut super::drm::modeset::DrmConnector, *mut super::drm::modeset::DrmEncoder) -> c_int) as *const (),
    (super::drm::modeset::drm_connector_register as extern "C" fn(*mut super::drm::modeset::DrmConnector) -> c_int) as *const (),
    (super::drm::modeset::drm_connector_unregister as extern "C" fn(*mut super::drm::modeset::DrmConnector)) as *const (),
    (super::drm::modeset::drm_framebuffer_init as extern "C" fn(*mut super::drm::DrmDevice, *mut super::drm::modeset::DrmFramebuffer) -> c_int) as *const (),
    (super::drm::modeset::drm_framebuffer_get as extern "C" fn(*mut super::drm::modeset::DrmFramebuffer)) as *const (),
    (super::drm::modeset::drm_framebuffer_put as extern "C" fn(*mut super::drm::modeset::DrmFramebuffer)) as *const (),
    (super::drm::modeset::drm_framebuffer_lookup as extern "C" fn(*mut super::drm::DrmDevice, u32) -> *mut super::drm::modeset::DrmFramebuffer) as *const (),
    (super::drm::atomic::drm_atomic_state_alloc as extern "C" fn(*mut super::drm::DrmDevice) -> *mut super::drm::atomic::DrmAtomicState) as *const (),
    (super::drm::atomic::drm_atomic_state_get as extern "C" fn(*mut super::drm::atomic::DrmAtomicState)) as *const (),
    (super::drm::atomic::drm_atomic_state_put as extern "C" fn(*mut super::drm::atomic::DrmAtomicState)) as *const (),
    (super::drm::atomic::drm_atomic_state_clear as extern "C" fn(*mut super::drm::atomic::DrmAtomicState)) as *const (),
    (super::drm::atomic::drm_atomic_helper_check as extern "C" fn(*mut super::drm::DrmDevice, *mut super::drm::atomic::DrmAtomicState) -> c_int) as *const (),
    (super::drm::atomic::drm_atomic_commit as extern "C" fn(*mut super::drm::atomic::DrmAtomicState) -> c_int) as *const (),
    (super::drm::atomic::drm_atomic_nonblocking_commit as extern "C" fn(*mut super::drm::atomic::DrmAtomicState) -> c_int) as *const (),
    (super::drm::atomic::drm_atomic_helper_commit as extern "C" fn(*mut super::drm::DrmDevice, *mut super::drm::atomic::DrmAtomicState, bool) -> c_int) as *const (),
    // --- drm/helpers.rs (vboxvideo v6.12 link closure)
    (super::drm::helpers::drm_atomic_helper_set_config as extern "C" fn(*mut c_void, *mut c_void) -> c_int) as *const (),
    (super::drm::helpers::drm_atomic_helper_page_flip as extern "C" fn(*mut super::drm::modeset::DrmCrtc, *mut super::drm::modeset::DrmFramebuffer, *mut c_void, u32, *mut c_void) -> c_int) as *const (),
    (super::drm::helpers::drm_atomic_helper_crtc_reset as extern "C" fn(*mut super::drm::modeset::DrmCrtc)) as *const (),
    (super::drm::helpers::drm_atomic_helper_crtc_duplicate_state as extern "C" fn(*mut super::drm::modeset::DrmCrtc) -> *mut c_void) as *const (),
    (super::drm::helpers::drm_atomic_helper_crtc_destroy_state as extern "C" fn(*mut super::drm::modeset::DrmCrtc, *mut c_void)) as *const (),
    (super::drm::helpers::drm_atomic_helper_plane_reset as extern "C" fn(*mut super::drm::modeset::DrmPlane)) as *const (),
    (super::drm::helpers::drm_atomic_helper_plane_duplicate_state as extern "C" fn(*mut super::drm::modeset::DrmPlane) -> *mut c_void) as *const (),
    (super::drm::helpers::drm_atomic_helper_plane_destroy_state as extern "C" fn(*mut super::drm::modeset::DrmPlane, *mut c_void)) as *const (),
    (super::drm::helpers::drm_atomic_helper_update_plane as extern "C" fn() -> c_int) as *const (),
    (super::drm::helpers::drm_atomic_helper_disable_plane as extern "C" fn() -> c_int) as *const (),
    (super::drm::helpers::drm_atomic_helper_connector_reset as extern "C" fn(*mut super::drm::modeset::DrmConnector)) as *const (),
    (super::drm::helpers::drm_atomic_helper_connector_duplicate_state as extern "C" fn(*mut super::drm::modeset::DrmConnector) -> *mut c_void) as *const (),
    (super::drm::helpers::drm_atomic_helper_connector_destroy_state as extern "C" fn(*mut super::drm::modeset::DrmConnector, *mut c_void)) as *const (),
    (super::drm::helpers::drm_gem_fb_create_with_dirty as extern "C" fn(*mut super::drm::DrmDevice, *mut super::drm::DrmFile, *const c_void) -> *mut super::drm::modeset::DrmFramebuffer) as *const (),
    (super::drm::helpers::drm_helper_probe_single_connector_modes as extern "C" fn(*mut super::drm::modeset::DrmConnector, u32, u32) -> c_int) as *const (),
    (super::drm::helpers::drm_vram_helper_mode_valid as extern "C" fn(*mut super::drm::DrmDevice, *const c_void) -> c_int) as *const (),
    (super::drm::helpers::drm_atomic_helper_shutdown as extern "C" fn(*mut super::drm::DrmDevice)) as *const (),
    (super::drm::helpers::drm_fbdev_ttm_setup as extern "C" fn(*mut super::drm::DrmDevice, u32)) as *const (),
    // --- drm/ttm.rs (include/drm/ttm/*.h)
    (super::drm::ttm::ttm_device_init as extern "C" fn(*mut super::drm::ttm::TtmDevice, *const super::drm::ttm::TtmDeviceFuncs, *mut c_void, *mut c_void, *mut c_void, bool, bool) -> c_int) as *const (),
    (super::drm::ttm::ttm_device_fini as extern "C" fn(*mut super::drm::ttm::TtmDevice)) as *const (),
    (super::drm::ttm::ttm_range_man_init as extern "C" fn(*mut super::drm::ttm::TtmDevice, u32, bool, u64) -> c_int) as *const (),
    (super::drm::ttm::ttm_range_man_fini as extern "C" fn(*mut super::drm::ttm::TtmDevice, u32) -> c_int) as *const (),
    (super::drm::ttm::ttm_resource_alloc as extern "C" fn(*mut super::drm::ttm::TtmBufferObject, *const super::drm::ttm::TtmPlace, *mut *mut super::drm::ttm::TtmResource) -> c_int) as *const (),
    (super::drm::ttm::ttm_resource_free as extern "C" fn(*mut super::drm::ttm::TtmBufferObject, *mut *mut super::drm::ttm::TtmResource)) as *const (),
    (super::drm::ttm::ttm_bo_move_null as extern "C" fn(*mut super::drm::ttm::TtmBufferObject, *mut super::drm::ttm::TtmResource)) as *const (),
    (super::drm::ttm::ttm_bo_validate as extern "C" fn(*mut super::drm::ttm::TtmBufferObject, *mut super::drm::ttm::TtmPlacement, *mut super::drm::ttm::TtmOperationCtx) -> c_int) as *const (),
    (super::drm::ttm::ttm_bo_init_validate as extern "C" fn(*mut super::drm::ttm::TtmDevice, *mut super::drm::ttm::TtmBufferObject, u32, *mut super::drm::ttm::TtmPlacement, u32, *mut super::drm::ttm::TtmOperationCtx, Option<extern "C" fn(*mut super::drm::ttm::TtmBufferObject)>) -> c_int) as *const (),
    (super::drm::ttm::ttm_bo_put as extern "C" fn(*mut super::drm::ttm::TtmBufferObject)) as *const (),
    (super::drm::ttm::ttm_bo_pin as extern "C" fn(*mut super::drm::ttm::TtmBufferObject)) as *const (),
    (super::drm::ttm::ttm_bo_unpin as extern "C" fn(*mut super::drm::ttm::TtmBufferObject)) as *const (),
    (super::drm::ttm::ttm_bo_kmap as extern "C" fn(*mut super::drm::ttm::TtmBufferObject, usize, usize, *mut super::drm::ttm::TtmBoKmapObj) -> c_int) as *const (),
    (super::drm::ttm::ttm_bo_kunmap as extern "C" fn(*mut super::drm::ttm::TtmBoKmapObj)) as *const (),
    (super::drm::ttm::ttm_bo_wait as extern "C" fn(*mut super::drm::ttm::TtmBufferObject, bool, bool) -> c_int) as *const (),
    (super::drm::ttm::ttm_bo_get as extern "C" fn(*mut super::drm::ttm::TtmBufferObject) -> *mut super::drm::ttm::TtmBufferObject) as *const (),
    (super::drm::ttm::ttm_bo_wait_ctx as extern "C" fn(*mut super::drm::ttm::TtmBufferObject, *mut super::drm::ttm::TtmOperationCtx) -> c_int) as *const (),
    (super::drm::ttm::ttm_bo_reserve as extern "C" fn(*mut super::drm::ttm::TtmBufferObject, bool, bool, *mut c_void) -> c_int) as *const (),
    (super::drm::ttm::ttm_bo_unreserve as extern "C" fn(*mut super::drm::ttm::TtmBufferObject)) as *const (),
    (super::drm::ttm::ttm_bo_move_to_lru_tail as extern "C" fn(*mut super::drm::ttm::TtmBufferObject)) as *const (),
    (super::drm::ttm::ttm_resource_manager_evict_all as extern "C" fn(*mut super::drm::ttm::TtmDevice, u32) -> c_int) as *const (),
    // --- drm/dma_fence.rs (include/linux/dma-fence.h, dma-resv.h)
    (super::drm::dma_fence::dma_fence_context_alloc as extern "C" fn(u32) -> u64) as *const (),
    (super::drm::dma_fence::dma_fence_init as extern "C" fn(*mut super::drm::dma_fence::DmaFence, *const super::drm::dma_fence::DmaFenceOps, *mut c_void, u64, u64)) as *const (),
    (super::drm::dma_fence::dma_fence_get as extern "C" fn(*mut super::drm::dma_fence::DmaFence) -> *mut super::drm::dma_fence::DmaFence) as *const (),
    (super::drm::dma_fence::dma_fence_put as extern "C" fn(*mut super::drm::dma_fence::DmaFence)) as *const (),
    (super::drm::dma_fence::dma_fence_set_error as extern "C" fn(*mut super::drm::dma_fence::DmaFence, c_int)) as *const (),
    (super::drm::dma_fence::dma_fence_is_signaled as extern "C" fn(*mut super::drm::dma_fence::DmaFence) -> bool) as *const (),
    (super::drm::dma_fence::dma_fence_signal as extern "C" fn(*mut super::drm::dma_fence::DmaFence) -> c_int) as *const (),
    (super::drm::dma_fence::dma_fence_add_callback as extern "C" fn(*mut super::drm::dma_fence::DmaFence, *mut super::drm::dma_fence::DmaFenceCb, Option<super::drm::dma_fence::DmaFenceFuncT>) -> c_int) as *const (),
    (super::drm::dma_fence::dma_fence_remove_callback as extern "C" fn(*mut super::drm::dma_fence::DmaFence, *mut super::drm::dma_fence::DmaFenceCb) -> bool) as *const (),
    (super::drm::dma_fence::dma_fence_wait_timeout as extern "C" fn(*mut super::drm::dma_fence::DmaFence, bool, core::ffi::c_long) -> core::ffi::c_long) as *const (),
    (super::drm::dma_fence::dma_fence_wait as extern "C" fn(*mut super::drm::dma_fence::DmaFence, bool) -> c_int) as *const (),
    (super::drm::dma_fence::dma_resv_init as extern "C" fn(*mut super::drm::dma_fence::DmaResv)) as *const (),
    (super::drm::dma_fence::dma_resv_fini as extern "C" fn(*mut super::drm::dma_fence::DmaResv)) as *const (),
    (super::drm::dma_fence::dma_resv_add_fence as extern "C" fn(*mut super::drm::dma_fence::DmaResv, *mut super::drm::dma_fence::DmaFence, u32) -> c_int) as *const (),
    (super::drm::dma_fence::dma_resv_test_signaled as extern "C" fn(*mut super::drm::dma_fence::DmaResv, u32) -> bool) as *const (),
    (super::drm::dma_fence::dma_resv_wait_timeout as extern "C" fn(*mut super::drm::dma_fence::DmaResv, u32, bool, core::ffi::c_long) -> core::ffi::c_long) as *const (),
    (super::drm::dma_fence::dma_resv_trylock as extern "C" fn(*mut super::drm::dma_fence::DmaResv) -> bool) as *const (),
    (super::drm::dma_fence::dma_resv_lock as extern "C" fn(*mut super::drm::dma_fence::DmaResv, *mut c_void) -> c_int) as *const (),
    (super::drm::dma_fence::dma_resv_unlock as extern "C" fn(*mut super::drm::dma_fence::DmaResv)) as *const (),
    // --- drm/events.rs (pending events, vblank state, core ioctl flags)
    (super::drm::events::drm_event_reserve_init as extern "C" fn(*mut c_void, *mut c_void, *mut super::drm::events::DrmPendingEvent, *mut c_void) -> c_int) as *const (),
    (super::drm::events::drm_event_cancel_free as extern "C" fn(*mut c_void, *mut super::drm::events::DrmPendingEvent)) as *const (),
    (super::drm::events::drm_send_event_locked as extern "C" fn(*mut c_void, *mut super::drm::events::DrmPendingEvent)) as *const (),
    (super::drm::events::drm_crtc_vblank_on as extern "C" fn(*mut c_void)) as *const (),
    (super::drm::events::drm_crtc_vblank_off as extern "C" fn(*mut c_void)) as *const (),
    (super::drm::events::drm_crtc_vblank_get as extern "C" fn(*mut c_void) -> c_int) as *const (),
    (super::drm::events::drm_crtc_vblank_put as extern "C" fn(*mut c_void)) as *const (),
    (super::drm::events::drm_crtc_accurate_vblank_count as extern "C" fn(*mut c_void) -> u64) as *const (),
    (super::drm::events::drm_crtc_send_vblank_event as extern "C" fn(*mut c_void, *mut super::drm::events::DrmPendingEvent)) as *const (),
    (super::drm::events::drm_crtc_arm_vblank_event as extern "C" fn(*mut c_void, *mut super::drm::events::DrmPendingEvent)) as *const (),
    (super::drm::events::drm_crtc_handle_vblank as extern "C" fn(*mut c_void) -> bool) as *const (),
    (super::drm::events::drm_ioctl_flags as extern "C" fn(u32, *mut u32) -> bool) as *const (),
    // --- drm/prime.rs & modeset.rs (PRIME/dma_buf, vmap, FB cleanup, CRTC find)
    (super::drm::prime::ttm_bo_vmap as extern "C" fn(*mut super::drm::ttm::TtmBufferObject, *mut super::drm::prime::IosysMap) -> c_int) as *const (),
    (super::drm::prime::ttm_bo_vunmap as extern "C" fn(*mut super::drm::ttm::TtmBufferObject, *mut super::drm::prime::IosysMap)) as *const (),
    (super::drm::prime::dma_buf_vmap as extern "C" fn(*mut c_void, *mut super::drm::prime::IosysMap) -> c_int) as *const (),
    (super::drm::prime::dma_buf_vunmap as extern "C" fn(*mut c_void, *mut super::drm::prime::IosysMap)) as *const (),
    (super::drm::prime::drm_gem_prime_handle_to_fd as extern "C" fn(*mut super::drm::DrmDevice, *mut super::drm::DrmFile, u32, u32, *mut c_int) -> c_int) as *const (),
    (super::drm::prime::drm_gem_prime_fd_to_handle as extern "C" fn(*mut super::drm::DrmDevice, *mut super::drm::DrmFile, c_int, *mut u32) -> c_int) as *const (),
    (super::drm::prime::sg_alloc_table_from_pages_segment as extern "C" fn(*mut super::drm::prime::SgTable, *mut *mut c_void, u32, u32, core::ffi::c_ulong, u32, u32) -> c_int) as *const (),
    (super::drm::prime::sg_free_table as extern "C" fn(*mut super::drm::prime::SgTable)) as *const (),
    (super::drm::prime::drm_prime_pages_to_sg as extern "C" fn(*mut c_void, *mut *mut c_void, u32) -> *mut super::drm::prime::SgTable) as *const (),
    (super::drm::prime::drm_prime_sg_to_page_array as extern "C" fn(*const super::drm::prime::SgTable, *mut *mut c_void, c_int) -> c_int) as *const (),
    (super::drm::prime::drm_prime_sg_to_dma_addr_array as extern "C" fn(*const super::drm::prime::SgTable, *mut u64, c_int) -> c_int) as *const (),
    (super::drm::prime::dma_buf_mmap as extern "C" fn(*mut c_void, *mut c_void, core::ffi::c_ulong) -> c_int) as *const (),
    (super::drm::prime::__sg_page_iter_start as extern "C" fn(*mut super::drm::prime::SgDmaPageIter, *mut c_void, u32, core::ffi::c_ulong)) as *const (),
    (super::drm::prime::__sg_page_iter_dma_next as extern "C" fn(*mut super::drm::prime::SgDmaPageIter) -> bool) as *const (),
    (super::drm::prime::sg_page_iter_dma_address as extern "C" fn(*const super::drm::prime::SgDmaPageIter) -> u64) as *const (),
    (super::drm::prime::dma_map_sgtable as extern "C" fn(*mut c_void, *mut super::drm::prime::SgTable, c_int, core::ffi::c_ulong) -> c_int) as *const (),
    (super::drm::prime::dma_unmap_sgtable as extern "C" fn(*mut c_void, *mut super::drm::prime::SgTable, c_int, core::ffi::c_ulong)) as *const (),
    (super::drm::prime::dma_set_max_seg_size as extern "C" fn(*mut c_void, u32) -> c_int) as *const (),
    (super::drm::prime::dma_get_max_seg_size as extern "C" fn(*mut c_void) -> u32) as *const (),
    (super::drm::modeset::drm_framebuffer_cleanup as extern "C" fn(*mut super::drm::modeset::DrmFramebuffer)) as *const (),
    (super::drm::modeset::drm_crtc_find as extern "C" fn(*mut super::drm::DrmDevice, *mut c_void, u32) -> *mut super::drm::modeset::DrmCrtc) as *const (),
    // --- drm/sched.rs (include/drm/gpu_scheduler.h)
    (super::drm::sched::drm_sched_check_timeout as extern "C" fn(*mut super::drm::sched::DrmGpuScheduler) -> u32) as *const (),
    (super::drm::sched::drm_sched_fence_get as extern "C" fn(*mut super::drm::sched::DrmSchedFence) -> *mut super::drm::sched::DrmSchedFence) as *const (),
    (super::drm::sched::drm_sched_fence_put as extern "C" fn(*mut super::drm::sched::DrmSchedFence)) as *const (),
    (super::drm::sched::drm_sched_fence_is_signaled as extern "C" fn(*const super::drm::sched::DrmSchedFence) -> bool) as *const (),
    (super::drm::sched::drm_sched_fence_signal as extern "C" fn(*mut super::drm::sched::DrmSchedFence, c_int)) as *const (),
    (super::drm::sched::drm_sched_init as extern "C" fn(*mut super::drm::sched::DrmGpuScheduler, *const super::drm::sched::DrmSchedBackendOps, u32, u32, u32, core::ffi::c_long, *mut c_void, *const c_char, *mut c_void) -> c_int) as *const (),
    (super::drm::sched::drm_sched_fini as extern "C" fn(*mut super::drm::sched::DrmGpuScheduler)) as *const (),
    (super::drm::sched::drm_sched_entity_init as extern "C" fn(*mut super::drm::sched::DrmSchedEntity, u32, *const *mut super::drm::sched::DrmGpuScheduler, u32, *mut core::sync::atomic::AtomicI32) -> c_int) as *const (),
    (super::drm::sched::drm_sched_entity_destroy as extern "C" fn(*mut super::drm::sched::DrmSchedEntity)) as *const (),
    (super::drm::sched::drm_sched_job_init as extern "C" fn(*mut super::drm::sched::DrmSchedJob, *mut super::drm::sched::DrmSchedEntity, u32, *mut c_void) -> c_int) as *const (),
    (super::drm::sched::drm_sched_job_arm as extern "C" fn(*mut super::drm::sched::DrmSchedJob)) as *const (),
    (super::drm::sched::drm_sched_job_cleanup as extern "C" fn(*mut super::drm::sched::DrmSchedJob)) as *const (),
    (super::drm::sched::drm_sched_process_job as extern "C" fn(*mut super::drm::sched::DrmGpuScheduler, *mut super::drm::sched::DrmSchedJob)) as *const (),
    (super::drm::sched::drm_sched_entity_push_job as extern "C" fn(*mut super::drm::sched::DrmSchedJob)) as *const (),
    // --- firmware.rs (include/linux/firmware.h)
    (super::firmware::request_firmware as extern "C" fn(*mut *const super::firmware::Firmware, *const c_char, *mut c_void) -> c_int) as *const (),
    (super::firmware::release_firmware as extern "C" fn(*const super::firmware::Firmware)) as *const (),
    // --- pcie_pm.rs (real PCI/PCIe/PM config-space helpers)
    (super::pcie_pm::pci_find_capability as extern "C" fn(*mut super::pci::PciDev, c_int) -> c_int) as *const (),
    (super::pcie_pm::pci_write_config_word as extern "C" fn(*mut super::pci::PciDev, c_int, u16) -> c_int) as *const (),
    (super::pcie_pm::pci_read_config_byte as extern "C" fn(*const super::pci::PciDev, c_int, *mut u8) -> c_int) as *const (),
    (super::pcie_pm::pci_write_config_byte as extern "C" fn(*const super::pci::PciDev, c_int, u8) -> c_int) as *const (),
    (super::pcie_pm::pci_clear_master as extern "C" fn(*mut super::pci::PciDev)) as *const (),
    (super::pcie_pm::pci_is_pcie as extern "C" fn(*const super::pci::PciDev) -> c_int) as *const (),
    (super::pcie_pm::pcie_capability_clear_word as extern "C" fn(*mut super::pci::PciDev, c_int, u16) -> c_int) as *const (),
    (super::pcie_pm::pcie_capability_set_word as extern "C" fn(*mut super::pci::PciDev, c_int, u16) -> c_int) as *const (),
    (super::pcie_pm::pci_status_get_and_clear_errors as extern "C" fn(*mut super::pci::PciDev) -> u16) as *const (),
    (super::pcie_pm::pci_set_power_state as extern "C" fn(*mut super::pci::PciDev, c_int) -> c_int) as *const (),
    (super::pcie_pm::pci_select_bars as extern "C" fn(*const super::pci::PciDev, core::ffi::c_ulong) -> c_int) as *const (),
    // --- C oracle archive (crates/linuxkpi/oracle/virtio_net.c)
    (virtio_net_driver_init as unsafe extern "C" fn() -> c_int) as *const (),
    (virtio_net_poll as unsafe extern "C" fn(*mut NetDevice, c_int) -> c_int) as *const (),
]);
