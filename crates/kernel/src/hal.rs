//! Kernel implementation of the `kernel-hal` service table.
//!
//! `kernel-hal` is the seam that lets a sub-component (driver, network
//! stack, LinuxKPI) live in its own crate. This module is the only place
//! that knows the concrete kernel functions behind those services, and
//! `init` registers the table once at boot. Keep every entry a thin
//! forwarder: policy belongs in the kernel function it calls, and the
//! HAL must not take locks the callee already takes.

use core::sync::atomic::Ordering;

use kernel_hal::KernelOps;

use crate::arch::x86_64::ioapic::{
    DeliveryMode, DestinationMode, Polarity, RedirectionEntry, TriggerMode,
};
use crate::arch::x86_64::pci::PciAddress;
use crate::arch::{Arch, Current};

fn debug_print(args: core::fmt::Arguments<'_>) {
    crate::debugcon::_dprint(args);
}

fn current_cpu_id() -> u32 {
    crate::smp::current_cpu_id()
}

fn cpu_count() -> usize {
    crate::smp::CPU_COUNT.load(Ordering::Relaxed)
}

// arch-seam: MSRs are x86_64-only (model-specific registers); no `trait Arch`
// equivalent exists for AArch64.
unsafe fn rdmsr(msr: u32) -> u64 {
    // SAFETY: forwarded from the caller (valid MSR on this CPU).
    unsafe { crate::arch::x86_64::msr::rdmsr(msr) }
}

// arch-seam: MSRs are x86_64-only (model-specific registers); no `trait Arch`
// equivalent exists for AArch64.
unsafe fn wrmsr(msr: u32, value: u64) {
    // SAFETY: forwarded from the caller (valid MSR + value on this CPU).
    unsafe { crate::arch::x86_64::msr::wrmsr(msr, value) }
}

// arch-seam: CPUID is an x86_64 instruction returning EAX/EBX/ECX/EDX leaves;
// `kernel_hal::CpuidResult` encodes that x86-specific register layout.
fn cpuid(leaf: u32) -> kernel_hal::CpuidResult {
    let r = crate::arch::x86_64::cpuid::cpuid(leaf);
    kernel_hal::CpuidResult {
        eax: r.eax,
        ebx: r.ebx,
        ecx: r.ecx,
        edx: r.edx,
    }
}

unsafe fn inb(port: u16) -> u8 {
    // SAFETY: forwarded from the caller (port safe to read).
    unsafe { Current::inb(port) }
}

unsafe fn outb(port: u16, value: u8) {
    // SAFETY: forwarded from the caller (port safe to write).
    unsafe { Current::outb(port, value) }
}

fn ticks_ms() -> u64 {
    crate::time::TICKS.load(Ordering::Relaxed) as u64
}

fn hhdm_base() -> u64 {
    shared::boot::boot_info::HHDM_BASE.0
}

fn alloc_page() -> Option<u64> {
    crate::memory::FRAME_ALLOCATOR
        .lock()
        .alloc_zeroed()
        .ok()
        .map(|p| p.0)
}

fn free_page(phys: u64) {
    crate::memory::frame::pcp_free_one(shared::memory::address::PhysAddr(phys));
}

fn pci_read32(bus: u8, device: u8, function: u8, register: u16) -> u32 {
    Current::pci_config().read_u32(bus, device, function, register)
}

fn pci_write32(bus: u8, device: u8, function: u8, register: u16, value: u32) {
    // SAFETY: writing config space of a device this caller owns is the
    // caller's responsibility.
    unsafe { Current::pci_config().write_u32(bus, device, function, register, value) }
}

// arch-seam: BAR mapping (`PciAddress::map_bar`) is not yet part of
// `seam::PciConfig` / `trait Arch` and remains backed by `arch::x86_64::pci`.
fn pci_map_bar(bus: u8, device: u8, function: u8, bar: u32) -> Option<(u64, usize)> {
    PciAddress::new(bus, device, function)
        .map_bar(bar)
        .ok()
        .map(|(v, len)| (v.0, len))
}

fn irq_disable() -> bool {
    let was_enabled = crate::interrupts::interrupts_enabled();
    crate::interrupts::disable_interrupts();
    was_enabled
}

fn irq_enable() {
    crate::interrupts::enable_interrupts();
}

// arch-seam: `ioapic::RedirectionEntry` encodes explicit ActiveLow/Level
// polarity/trigger and raw APIC destination ID; `Current::irq_route` uses
// logical CPU IDs and `ioapic_route_irq` defaults, so this stays x86-specific
// until `KernelOps` adopts `seam::IrqRoute`.
fn ioapic_route(gsi: u8, vector: u8, dest_cpu: u8) -> bool {
    let entry = RedirectionEntry {
        vector,
        delivery_mode: DeliveryMode::Fixed,
        dest_mode: DestinationMode::Physical,
        polarity: Polarity::ActiveLow,
        trigger_mode: TriggerMode::Level,
        masked: false,
        destination: dest_cpu,
    };
    crate::arch::x86_64::ioapic::ioapic_set_redirection(gsi, entry);
    let back = crate::arch::x86_64::ioapic::ioapic_get_redirection(gsi);
    back.vector == vector && !back.masked
}

fn ioapic_mask(gsi: u8) {
    Current::irq_mask(gsi as u32);
}

static OPS: KernelOps = KernelOps {
    debug_print,
    current_cpu_id,
    cpu_count,
    rdmsr,
    wrmsr,
    cpuid,
    inb,
    outb,
    ticks_ms,
    hhdm_base,
    alloc_page,
    free_page,
    pci_read32,
    pci_write32,
    pci_map_bar,
    irq_disable,
    irq_enable,
    ioapic_route,
    ioapic_mask,
};

/// Publish the table to `kernel-hal` consumers. Idempotent.
pub fn init() {
    kernel_hal::init(&OPS);
}
