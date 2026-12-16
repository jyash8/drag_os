//! Intel NIC drivers (e1000 and igc) on top of `kernel-hal`.
//!
//! This crate is the second consumer of the HAL seam (after `hwmon`): it
//! owns the Intel PRO/1000 and I225 drivers and reaches the kernel only
//! through `kernel-hal` services - logging, PCI config/BAR access,
//! physical frames, interrupt masking, IOAPIC routing, CPU id and time.
//! The kernel re-exports the two driver modules as
//! `crate::drivers::{e1000, igc}` and its net stack dispatches on
//! [`e1000::present`] / [`igc::present`].
//!
//! Locking (AGENTS.md §1): each driver's `NET_DEVICE` is a leaf lock
//! ([`kernel_hal::SpinLock`], irqsave semantics). The HAL lock masks
//! interrupts with the kernel's `Irq` service and spins on its own
//! `AtomicBool`; it takes no kernel lock, so the kernel's lock order is
//! unchanged by the indirection.
#![no_std]

extern crate alloc;

pub mod dma;
pub mod e1000;
pub mod igc;

use core::sync::atomic::{AtomicU8, Ordering};

/// PCI function address - this crate's own copy of the kernel's
/// `PciAddress`, so the drivers never depend on the kernel crate.
#[derive(Clone, Copy, Debug)]
pub struct PciAddr {
    pub bus: u8,
    pub device: u8,
    pub function: u8,
}

impl PciAddr {
    pub const fn new(bus: u8, device: u8, function: u8) -> Self {
        Self {
            bus,
            device,
            function,
        }
    }

    /// Map a memory BAR through the HAL, returning `(virtual base, len)`.
    pub fn map_bar(&self, index: u32) -> Option<(u64, usize)> {
        kernel_hal::pci_map_bar(self.bus, self.device, self.function, index)
    }

    /// 32-bit PCI configuration-space read through the HAL.
    pub fn read_config_u32(&self, register: u16) -> u32 {
        kernel_hal::pci_read32(self.bus, self.device, self.function, register)
    }
}

/// IRQ line (GSI) published by the first NIC that probes, `0xFF` = none.
///
/// This replaces the write the drivers used to do into the kernel's
/// `net::NET_IRQ_GSI`: the net stack must route this value instead (the
/// exact `net/mod.rs` lines are listed in `artifacts/drivers-net-crate/
/// REPORT.md`).
pub static IRQ_GSI: AtomicU8 = AtomicU8::new(0xFF);

/// Publish a usable IRQ line; the first probe wins, later ones are no-ops.
pub(crate) fn publish_irq_gsi(line: u8) {
    let _ = IRQ_GSI.compare_exchange(0xFF, line, Ordering::Relaxed, Ordering::Relaxed);
}

/// Busy-wait `ms` milliseconds with a CPU spin loop.
///
/// Same uncalibrated basis as the kernel's `time::busy_wait_ms` (5000
/// `spin_loop()` iterations per millisecond, order-of-magnitude only).
/// Deliberately NOT based on `kernel_hal::ticks_ms`: the PCI probe runs
/// before the LAPIC timer starts, so the tick clock may not advance yet.
pub(crate) fn busy_wait_ms(ms: u32) {
    for _ in 0..(ms as u64 * 5_000) {
        core::hint::spin_loop();
    }
}
