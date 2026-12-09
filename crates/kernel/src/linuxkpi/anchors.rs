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
//! addresses instead of typed function pointers avoids 43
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
use super::netdevice::{NetDevice, Skb};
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
    // SAFETY: caller contract above.
    unsafe { virtio_net_poll(dev, budget) }
}
use super::timer::{TimerCallback, TimerList};
use super::workqueue::{WorkStruct, WorkqueueStruct};

/// Number of anchored symbols: 52 `#[unsafe(no_mangle)]` functions
/// (incl. the C oracle's `virtio_net_driver_init`/`virtio_net_poll`)
/// plus the `system_wq` and `jiffies` statics. Keep in sync with
/// the table below (a length mismatch is a compile error).
pub const KPI_ANCHOR_COUNT: usize = 54;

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
    // printk is variadic: its fn-item type uses the nightly VaList form,
    // which has no stable cast target spelling — anchor it directly.
    (super::hooks::printk as *const ()),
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
    // --- pci.rs (include/linux/pci.h)
    (super::pci::pci_register_driver as extern "C" fn(*mut PciDriver) -> c_int) as *const (),
    (super::pci::pci_unregister_driver as extern "C" fn(*mut PciDriver)) as *const (),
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
    // --- C oracle archive (crates/linuxkpi/oracle/virtio_net.c)
    (virtio_net_driver_init as unsafe extern "C" fn() -> c_int) as *const (),
    (virtio_net_poll as unsafe extern "C" fn(*mut NetDevice, c_int) -> c_int) as *const (),
]);
