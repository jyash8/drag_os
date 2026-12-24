//! Hardware/architecture abstraction for DragOS sub-components.
//!
//! The kernel is one freestanding binary whose drivers, network stack and
//! LinuxKPI layer all reach into the same globals. This crate is the seam
//! that lets a sub-component move into its own crate: it declares the
//! services a component may use (logging, CPU/MSR access, time, physical
//! memory, PCI, IRQ routing) as a plain function-pointer table, and the
//! kernel registers one `KernelOps` instance at boot.
//!
//! There are no dependencies and no allocator here: the table is a
//! `&'static KernelOps` stored in an `AtomicPtr`, so access is lock-free
//! and safe from interrupt context. A component must not be used before
//! `init` has run (`ops()` panics, `is_ready()` lets callers avoid that).
#![no_std]

use core::sync::atomic::{AtomicPtr, Ordering};

pub type PhysAddr = u64;
pub type VirtAddr = u64;

/// Result of one CPUID leaf (`eax/ebx/ecx/edx`), owned by the HAL so
/// both sides of the seam agree without sharing a kernel type.
///
/// `kernel-arch`'s raw `cpuid` re-exports this same type, so the x86_64
/// instruction wrapper and the `KernelOps` service cannot drift into two
/// layout-identical copies.
#[derive(Clone, Copy, Debug, Default)]
pub struct CpuidResult {
    pub eax: u32,
    pub ebx: u32,
    pub ecx: u32,
    pub edx: u32,
}

/// Service table implemented by the kernel and registered once at boot.
///
/// Every entry is a plain function pointer: no closures, no allocation,
/// no locks. `unsafe fn` entries carry the caller obligation in their
/// doc comment, mirroring the kernel function they forward to.
pub struct KernelOps {
    // -- logging ------------------------------------------------------
    /// Write one formatted message to the kernel's diagnostic sink
    /// (debugcon, and serial where the kernel mirrors it).
    pub debug_print: fn(core::fmt::Arguments<'_>),

    // -- CPU ----------------------------------------------------------
    /// Index of the CPU executing this call.
    pub current_cpu_id: fn() -> u32,
    /// Number of CPUs discovered at boot (never 0).
    pub cpu_count: fn() -> usize,
    /// Read an MSR.
    ///
    /// # Safety
    /// `msr` must be a valid MSR on the current CPU (reading an
    /// unimplemented MSR raises #GP, which this kernel treats as fatal).
    pub rdmsr: unsafe fn(u32) -> u64,
    /// Write an MSR.
    ///
    /// # Safety
    /// Same as `rdmsr`, plus `value` must be valid for the MSR.
    pub wrmsr: unsafe fn(u32, u64),
    /// Execute CPUID for one leaf (subleaf 0).
    pub cpuid: fn(u32) -> CpuidResult,
    /// Read one byte from an I/O port.
    ///
    /// # Safety
    /// The port must be safe to read on this machine (port I/O has
    /// hardware side effects; an unclaimed port reads 0xFF and does
    /// not fault).
    pub inb: unsafe fn(u16) -> u8,
    /// Write one byte to an I/O port.
    ///
    /// # Safety
    /// The port must be safe to write on this machine (hardware side
    /// effects; unclaimed ports ignore writes).
    pub outb: unsafe fn(u16, u8),

    // -- time ---------------------------------------------------------
    /// Milliseconds since boot (the scheduler tick clock; monotonic).
    pub ticks_ms: fn() -> u64,

    // -- physical memory ---------------------------------------------
    /// Base of the direct physical-memory mapping (HHDM).
    pub hhdm_base: fn() -> VirtAddr,
    /// Allocate one zeroed 4 KiB frame, returning its physical address.
    pub alloc_page: fn() -> Option<PhysAddr>,
    /// Return one frame obtained from `alloc_page`.
    pub free_page: fn(PhysAddr),

    // -- PCI ----------------------------------------------------------
    /// PCI configuration-space read (32-bit).
    pub pci_read32: fn(u8, u8, u8, u16) -> u32,
    /// PCI configuration-space write (32-bit).
    pub pci_write32: fn(u8, u8, u8, u16, u32),
    /// Map a memory BAR, returning (virtual address, length in bytes).
    pub pci_map_bar: fn(u8, u8, u8, u32) -> Option<(VirtAddr, usize)>,

    // -- interrupts ----------------------------------------------------
    /// Route a legacy IRQ (GSI) to `vector` on CPU `dest_cpu` through the
    /// IOAPIC. Returns true when the redirection entry verifies.
    /// Disable interrupts on this CPU, returning whether they were
    /// enabled before the call (the irqsave state a guard restores).
    pub irq_disable: fn() -> bool,
    /// Enable interrupts on this CPU.
    pub irq_enable: fn(),
    pub ioapic_route: fn(u8, u8, u8) -> bool,
    /// Mask a GSI at the IOAPIC.
    pub ioapic_mask: fn(u8),
}

static OPS: AtomicPtr<KernelOps> = AtomicPtr::new(core::ptr::null_mut());

/// Register the kernel's service table. Called once, before any
/// sub-component runs; a later call replaces the table (tests only).
pub fn init(ops: &'static KernelOps) {
    OPS.store((ops as *const KernelOps).cast_mut(), Ordering::Release);
}

/// Whether `init` has run.
#[inline]
pub fn is_ready() -> bool {
    !OPS.load(Ordering::Acquire).is_null()
}

/// The registered service table.
///
/// Panics when called before `init` - a component running that early is
/// a boot-ordering bug, not a recoverable condition.
#[inline]
pub fn ops() -> &'static KernelOps {
    let p = OPS.load(Ordering::Acquire);
    assert!(!p.is_null(), "kernel-hal used before init");
    // SAFETY: init() only ever stores a &'static KernelOps, and the
    // table is never removed, so the pointer is valid for 'static.
    unsafe { &*p }
}

/// Formatted write to the kernel diagnostic sink (no-op before init).
#[inline]
pub fn print_fmt(args: core::fmt::Arguments<'_>) {
    if is_ready() {
        (ops().debug_print)(args);
    }
}

/// `print_fmt` with `format_args!` syntax.
#[macro_export]
macro_rules! kprint {
    ($($arg:tt)*) => { $crate::print_fmt(format_args!($($arg)*)) };
}

/// Same as `kprint`, with a trailing newline.
#[macro_export]
macro_rules! kprintln {
    () => { $crate::print_fmt(format_args!("\n")) };
    ($($arg:tt)*) => { $crate::print_fmt(format_args!("{}\n", format_args!($($arg)*))) };
}

#[inline]
pub fn current_cpu_id() -> u32 {
    (ops().current_cpu_id)()
}
#[inline]
pub fn cpu_count() -> usize {
    (ops().cpu_count)()
}
/// Read an MSR.
///
/// # Safety
/// See [`KernelOps::rdmsr`].
#[inline]
pub unsafe fn rdmsr(msr: u32) -> u64 {
    // SAFETY: forwarded from the caller (valid MSR on this CPU).
    unsafe { (ops().rdmsr)(msr) }
}
/// Write an MSR.
///
/// # Safety
/// See [`KernelOps::wrmsr`].
#[inline]
pub unsafe fn wrmsr(msr: u32, value: u64) {
    // SAFETY: forwarded from the caller (valid MSR + value on this CPU).
    unsafe { (ops().wrmsr)(msr, value) }
}

/// Execute CPUID for one leaf.
#[inline]
pub fn cpuid(leaf: u32) -> CpuidResult {
    (ops().cpuid)(leaf)
}
/// Read one byte from an I/O port.
///
/// # Safety
/// See [`KernelOps::inb`].
#[inline]
pub unsafe fn inb(port: u16) -> u8 {
    // SAFETY: forwarded from the caller (port safe to read).
    unsafe { (ops().inb)(port) }
}
/// Write one byte to an I/O port.
///
/// # Safety
/// See [`KernelOps::outb`].
#[inline]
pub unsafe fn outb(port: u16, value: u8) {
    // SAFETY: forwarded from the caller (port safe to write).
    unsafe { (ops().outb)(port, value) }
}

#[inline]
pub fn ticks_ms() -> u64 {
    (ops().ticks_ms)()
}

#[inline]
pub fn hhdm_base() -> VirtAddr {
    (ops().hhdm_base)()
}
/// Physical -> kernel virtual through the HHDM.
#[inline]
pub fn phys_to_virt(phys: PhysAddr) -> VirtAddr {
    hhdm_base().wrapping_add(phys)
}
#[inline]
pub fn alloc_page() -> Option<PhysAddr> {
    (ops().alloc_page)()
}
#[inline]
pub fn free_page(phys: PhysAddr) {
    (ops().free_page)(phys)
}

#[inline]
pub fn pci_read32(bus: u8, device: u8, function: u8, register: u16) -> u32 {
    (ops().pci_read32)(bus, device, function, register)
}
#[inline]
pub fn pci_write32(bus: u8, device: u8, function: u8, register: u16, value: u32) {
    (ops().pci_write32)(bus, device, function, register, value)
}
#[inline]
pub fn pci_map_bar(bus: u8, device: u8, function: u8, bar: u32) -> Option<(VirtAddr, usize)> {
    (ops().pci_map_bar)(bus, device, function, bar)
}

#[inline]
pub fn irq_disable() -> bool {
    (ops().irq_disable)()
}
#[inline]
pub fn irq_enable() {
    (ops().irq_enable)()
}

#[inline]
pub fn ioapic_route(gsi: u8, vector: u8, dest_cpu: u8) -> bool {
    (ops().ioapic_route)(gsi, vector, dest_cpu)
}
#[inline]
pub fn ioapic_mask(gsi: u8) {
    (ops().ioapic_mask)(gsi)
}

// -- Sync service: irqsave spin lock ---------------------------------
//
// The HAL copy of the kernel `SpinLock` contract
// (`crates/kernel/src/arch/sync/spinlock.rs`): acquiring masks
// interrupts through the `Irq` service and the guard restores the
// caller's previous IF state on drop. The lock body is a plain
// `AtomicBool` here; the kernel lock's holder-trail diagnostics and
// deadlock dump are not part of the HAL contract, but same-CPU reentry
// still fails fast (it can never succeed).

use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
// `Ordering` is already imported at the top of lib.rs; only add the
// atomics this service needs.
use core::sync::atomic::{AtomicBool, AtomicU32};

/// Irqsave mutual exclusion over `T`.
pub struct SpinLock<T> {
    locked: AtomicBool,
    /// CPU holding the lock, `u32::MAX` when free (reentry detection).
    holder_cpu: AtomicU32,
    data: UnsafeCell<T>,
}

// SAFETY: access to `data` is serialized by the atomic `locked` flag and
// the guard's exclusive `&mut`, exactly like the kernel SpinLock.
unsafe impl<T: Send> Sync for SpinLock<T> {}
unsafe impl<T: Send> Send for SpinLock<T> {}

impl<T> SpinLock<T> {
    pub const fn new(data: T) -> Self {
        Self {
            locked: AtomicBool::new(false),
            holder_cpu: AtomicU32::new(u32::MAX),
            data: UnsafeCell::new(data),
        }
    }

    /// Acquire the lock, masking interrupts until the guard is dropped.
    #[track_caller]
    pub fn lock(&self) -> SpinLockGuard<'_, T> {
        let irq_was_enabled = irq_disable();
        let mut my_cpu = u32::MAX;
        while self
            .locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            if my_cpu == u32::MAX {
                my_cpu = current_cpu_id();
            }
            // Same-CPU reentry can never succeed; fail fast instead of
            // spinning forever (mirrors the kernel SpinLock panic).
            assert!(
                self.holder_cpu.load(Ordering::Relaxed) != my_cpu,
                "kernel-hal SpinLock: same-CPU reentry at {:#x}",
                self as *const _ as usize
            );
            core::hint::spin_loop();
        }
        if my_cpu == u32::MAX {
            my_cpu = current_cpu_id();
        }
        self.holder_cpu.store(my_cpu, Ordering::Relaxed);
        SpinLockGuard {
            lock: self,
            irq_was_enabled,
        }
    }

    /// Try to acquire; never spins. Masks interrupts only on success
    /// (and only until the guard drops).
    #[track_caller]
    pub fn try_lock(&self) -> Option<SpinLockGuard<'_, T>> {
        let irq_was_enabled = irq_disable();
        if self
            .locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            self.holder_cpu.store(current_cpu_id(), Ordering::Relaxed);
            Some(SpinLockGuard {
                lock: self,
                irq_was_enabled,
            })
        } else {
            if irq_was_enabled {
                irq_enable();
            }
            None
        }
    }
}

/// RAII guard: releases the lock and restores the saved interrupt state.
pub struct SpinLockGuard<'a, T> {
    lock: &'a SpinLock<T>,
    irq_was_enabled: bool,
}

impl<'a, T> Deref for SpinLockGuard<'a, T> {
    type Target = T;
    fn deref(&self) -> &Self::Target {
        // SAFETY: the guard proves exclusive access to `data`.
        unsafe { &*self.lock.data.get() }
    }
}

impl<'a, T> DerefMut for SpinLockGuard<'a, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: the guard proves exclusive access to `data`.
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<'a, T> Drop for SpinLockGuard<'a, T> {
    fn drop(&mut self) {
        self.lock.holder_cpu.store(u32::MAX, Ordering::Relaxed);
        // Release: all writes under the guard are visible before any
        // other CPU observes the lock as free.
        self.lock.locked.store(false, Ordering::Release);
        if self.irq_was_enabled {
            irq_enable();
        }
    }
}
