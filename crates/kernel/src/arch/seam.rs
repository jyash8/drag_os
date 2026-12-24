//! Architecture-independent kernel seam contract (`trait Arch`).
//!
//! This module defines the minimum hardware abstraction boundary required to
//! support multiple CPU architectures (first `x86_64`, later `aarch64`) as
//! specified in `artifacts/arch-seam/PLAN.md` §2.
//!
//! All types and signatures here must remain strictly architecture-neutral:
//! no `x86_64` or `aarch64` register names, segment selectors, or interrupt
//! controller structs may appear in this file.

use shared::boot::boot_info::BootInfo;
use shared::memory::address::{PhysAddr, VirtAddr};

/// Architecture-neutral inter-processor interrupt kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ipi {
    /// Request the target CPU to reschedule.
    Reschedule,
    /// Request the target CPU to invalidate TLB entries.
    TlbShootdown,
    /// Request the target CPU to halt permanently (panic / shutdown).
    Stop,
    /// Non-maskable interrupt (used for hang dumps / last-resort wakeup).
    Nmi,
    /// Raw architecture vector delivery (for legacy/transitional callers).
    Fixed(u8),
}

/// Interrupt line trigger mode (neutral analogue of IOAPIC / GIC trigger).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    Edge,
    Level,
}

/// Interrupt line electrical polarity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Polarity {
    ActiveHigh,
    ActiveLow,
}

/// Architecture-neutral interrupt routing descriptor.
///
/// Replaces direct exposure of x86_64 `ioapic::RedirectionEntry` across
/// drivers and HAL boundaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IrqRoute {
    pub gsi: u32,
    pub vector: u8,
    pub cpu: u32,
    pub trigger: Trigger,
    pub polarity: Polarity,
}

/// Platform firmware table discovery result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Firmware {
    /// ACPI RSDP physical address (typical on x86_64 UEFI).
    Acpi { rsdp: u64 },
    /// Flattened Device Tree blob physical address (typical on AArch64).
    Fdt { dtb: u64 },
    /// No firmware description table provided by the bootloader.
    None,
}

/// Calendar wall-clock timestamp returned by [`Arch::wall_clock`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DateTime {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hours: u8,
    pub minutes: u8,
    pub seconds: u8,
}

/// Architecture-neutral PCI configuration space access (CF8/CFC on x86_64,
/// ECAM on AArch64 / modern PCIe).
pub trait PciConfig: Sync {
    /// Read an 8-bit register from PCI config space.
    fn read_u8(&self, bus: u8, dev: u8, func: u8, offset: u16) -> u8;
    /// Read a 16-bit register from PCI config space.
    fn read_u16(&self, bus: u8, dev: u8, func: u8, offset: u16) -> u16;
    /// Read a 32-bit register from PCI config space.
    fn read_u32(&self, bus: u8, dev: u8, func: u8, offset: u16) -> u32;
    /// Write an 8-bit register to PCI config space.
    ///
    /// # Safety
    /// Arbitrary config-space writes can reconfigure BARs, bus mastering, or
    /// interrupt routing for live devices.
    unsafe fn write_u8(&self, bus: u8, dev: u8, func: u8, offset: u16, val: u8);
    /// Write a 16-bit register to PCI config space.
    ///
    /// # Safety
    /// See [`PciConfig::write_u8`].
    unsafe fn write_u16(&self, bus: u8, dev: u8, func: u8, offset: u16, val: u16);
    /// Write a 32-bit register to PCI config space.
    ///
    /// # Safety
    /// See [`PciConfig::write_u8`].
    unsafe fn write_u32(&self, bus: u8, dev: u8, func: u8, offset: u16, val: u32);
}

/// Core hardware abstraction seam implemented once per target architecture.
///
/// Sections A–L match `artifacts/arch-seam/PLAN.md` §2.
pub trait Arch {
    /// Saved callee-saved kernel context (kernel stack layout).
    type Ctx;
    /// Full trap/interrupt frame saved on exception, IRQ, or syscall entry.
    type Frame;
    /// Per-thread floating-point / SIMD save area.
    type Fpu;
    /// Opaque saved interrupt-enable state returned by [`Arch::irq_save`].
    type IrqFlags: Copy;

    // ------------------------------------------------------------------
    // A. Boot entry + early console
    // ------------------------------------------------------------------

    /// Architecture boot entry point called from the loader.
    ///
    /// # Safety
    /// `bi` must be a valid pointer to a bootloader-initialized [`BootInfo`].
    unsafe fn kernel_main(bi: *const BootInfo) -> !;

    /// Initialize the earliest debug/bring-up console (no allocator required).
    fn early_console_init();

    /// Emit a single byte to the early debug console.
    fn early_write(b: u8);

    /// Power off the machine cleanly (never returns).
    fn shutdown() -> !;

    /// Reset/reboot the machine cleanly (never returns).
    fn reboot() -> !;

    // ------------------------------------------------------------------
    // B. Paging & TLB management
    // ------------------------------------------------------------------

    /// Return the physical address of the active top-level page table root.
    fn root() -> PhysAddr;

    /// Switch the active top-level page table root to `p`.
    ///
    /// # Safety
    /// `p` must point to a valid, properly mapped page table root containing
    /// the kernel higher-half mappings and the currently executing code/stack.
    unsafe fn set_root(p: PhysAddr);

    /// Invalidate the local TLB translation for a single virtual page.
    fn flush_page(va: VirtAddr);

    /// Flush all non-global TLB entries for the current address-space context.
    fn flush_all();

    /// Coordinate a TLB shootdown across peer CPUs.
    ///
    /// If `all` is true, flush the full context; otherwise invalidate `va`
    /// when `Some(va)`.
    fn shootdown(va: Option<VirtAddr>, all: bool);

    // ------------------------------------------------------------------
    // C. CPU / IRQ masking / idle
    // ------------------------------------------------------------------

    /// Disable interrupts on the current CPU and return the previous state.
    fn irq_save() -> Self::IrqFlags;

    /// Restore interrupt-enable state previously returned by [`Arch::irq_save`].
    fn irq_restore(f: Self::IrqFlags);

    /// Return `true` if maskable hardware interrupts are currently enabled.
    fn irq_enabled() -> bool;

    /// Halt the current CPU until the next interrupt.
    fn halt();

    /// Enable interrupts and wait for an interrupt (idle-loop primitive).
    fn wait_irq();

    /// Return the logical CPU index (0..`cpu_count()`).
    fn cpu_id() -> u32;

    /// Return the number of detected/online CPUs.
    fn cpu_count() -> usize;

    // ------------------------------------------------------------------
    // D. Context switch + thread entry
    // ------------------------------------------------------------------

    /// Construct an initial kernel context starting at `entry` with stack `stack_top`.
    ///
    /// # Safety
    /// `stack_top` must be a valid, aligned top-of-stack address for a live
    /// kernel stack allocated for the thread.
    unsafe fn ctx_init(stack_top: u64, entry: extern "C" fn()) -> Self::Ctx;

    /// Save callee-saved context into `prev` and switch to `next`.
    ///
    /// # Safety
    /// Both pointers must reference valid [`Arch::Ctx`] frames on live stacks.
    unsafe fn switch(prev: *mut Self::Ctx, next: *const Self::Ctx);

    /// Drop privilege and transfer control to userspace at `entry` with stack `sp`.
    ///
    /// # Safety
    /// `entry` and `sp` must be valid user-mapped addresses for the active
    /// address space.
    unsafe fn enter_user(entry: u64, sp: u64) -> !;

    /// Restore a full trap/interrupt frame and return to the interrupted context.
    ///
    /// # Safety
    /// `frame` must point to a valid, properly aligned [`Arch::Frame`] on a
    /// live kernel stack.
    unsafe fn resume(frame: *mut Self::Frame) -> !;

    // ------------------------------------------------------------------
    // E. Interrupt / exception entry
    // ------------------------------------------------------------------

    /// Install architecture exception and interrupt handler tables on this CPU.
    fn install_handlers();

    /// Dispatch a synchronous exception captured in `f`.
    fn exception_dispatch(f: &mut Self::Frame);

    /// Acknowledge an interrupt vector prior to/during handling.
    fn irq_ack(vector: u8);

    /// Signal end-of-interrupt to the local interrupt controller.
    fn irq_eoi(vector: u8);

    /// Route global system interrupt `gsi` to `vector` on logical `cpu`.
    /// Returns `true` if routing succeeded.
    fn irq_route(gsi: u32, vector: u8, cpu: u32) -> bool;

    /// Mask global system interrupt `gsi`.
    fn irq_mask(gsi: u32);

    /// Unmask global system interrupt `gsi`.
    fn irq_unmask(gsi: u32);

    /// Send an inter-processor interrupt `ipi` to logical `cpu`.
    fn send_ipi(cpu: u32, ipi: Ipi);

    // ------------------------------------------------------------------
    // F. Syscall entry
    // ------------------------------------------------------------------

    /// Configure hardware syscall entry state on the current CPU.
    fn syscall_init();

    /// Low-level hardware syscall entry stub.
    ///
    /// # Safety
    /// Invoked solely by the CPU syscall/supervisor-call entry mechanism.
    unsafe extern "C" fn syscall_entry();

    /// Extract the syscall number from a trapped frame.
    fn syscall_nr(f: &Self::Frame) -> u64;

    /// Extract up to 6 syscall arguments from a trapped frame.
    fn syscall_args(f: &Self::Frame) -> [u64; 6];

    /// Store the syscall return value into a trapped frame.
    fn syscall_set_return(f: &mut Self::Frame, v: i64);

    // ------------------------------------------------------------------
    // G. Timer & clocks
    // ------------------------------------------------------------------

    /// Initialize and start the per-CPU periodic/one-shot timer at `hz`.
    fn timer_init(hz: u32);

    /// Arm the local timer for `deadline_ticks` in kernel tick units.
    fn timer_arm(deadline_ticks: u64);

    /// Return the monotonic kernel tick count.
    fn ticks() -> u64;

    /// Return the current CPU cycle/timestamp counter reading.
    fn cycles() -> u64;

    /// Return the calibrated cycle counter frequency in Hz.
    fn cycles_per_sec() -> u64;

    /// Read the platform real-time wall clock.
    fn wall_clock() -> DateTime;

    // ------------------------------------------------------------------
    // H. Port I/O or MMIO
    // ------------------------------------------------------------------

    /// Read a byte from an I/O port (returns 0 or traps on portless arches).
    ///
    /// # Safety
    /// Caller must ensure `p` is a valid device port and access has no
    /// unintended side effects.
    unsafe fn inb(p: u16) -> u8;

    /// Write a byte to an I/O port.
    ///
    /// # Safety
    /// See [`Arch::inb`].
    unsafe fn outb(p: u16, v: u8);

    /// Read a 32-bit dword from an I/O port.
    ///
    /// # Safety
    /// See [`Arch::inb`].
    unsafe fn inl(p: u16) -> u32;

    /// Write a 32-bit dword to an I/O port.
    ///
    /// # Safety
    /// See [`Arch::inb`].
    unsafe fn outl(p: u16, v: u32);

    /// Map a physical MMIO region into kernel virtual address space.
    ///
    /// # Safety
    /// Caller must pass a valid device physical base and length not aliasing
    /// usable RAM.
    unsafe fn ioremap(pa: PhysAddr, len: usize) -> VirtAddr;

    // ------------------------------------------------------------------
    // I. User memory access (fixup tables registered by this arch)
    // ------------------------------------------------------------------

    /// Copy `n` bytes from user address `src` into kernel buffer `dst`.
    /// Returns the number of bytes **not** copied (0 on full success).
    ///
    /// # Safety
    /// `dst` must be writable for `n` bytes.
    unsafe fn copy_from_user(dst: *mut u8, src: u64, n: usize) -> usize;

    /// Copy `n` bytes from kernel buffer `src` into user address `dst`.
    /// Returns the number of bytes **not** copied (0 on full success).
    ///
    /// # Safety
    /// `src` must be readable for `n` bytes.
    unsafe fn copy_to_user(dst: u64, src: *const u8, n: usize) -> usize;

    /// Zero `n` bytes at user address `dst`.
    /// Returns 0 on success, nonzero on fault.
    ///
    /// # Safety
    /// Range validity should be checked by the caller; faults are trapped by
    /// the architecture's uaccess fixup table.
    unsafe fn clear_user(dst: u64, n: usize) -> usize;

    /// Scatter-copy kernel `(src_ptr, len)` runs into user address `dst`
    /// without invoking demand paging. Returns `true` on full success.
    ///
    /// # Safety
    /// Each `(ptr, len)` entry in `runs` must point to a valid readable kernel
    /// buffer.
    unsafe fn copy_runs_nofault(dst: u64, runs: &[(u64, usize)]) -> bool;

    // ------------------------------------------------------------------
    // J. FPU / SIMD state
    // ------------------------------------------------------------------

    /// Enable FPU/SIMD extensions on the current CPU.
    fn fpu_init();

    /// Return the byte size of [`Arch::Fpu`] save buffer.
    fn fpu_size() -> usize;

    /// Save the current CPU's FPU/SIMD state into `p`.
    ///
    /// # Safety
    /// `p` must point to a writable, properly aligned buffer of at least
    /// [`Arch::fpu_size`] bytes.
    unsafe fn fpu_save(p: *mut u8);

    /// Restore FPU/SIMD state from `p` into the current CPU.
    ///
    /// # Safety
    /// `p` must point to a readable, properly aligned buffer previously saved
    /// by [`Arch::fpu_save`] or validly initialized.
    unsafe fn fpu_restore(p: *const u8);

    // ------------------------------------------------------------------
    // K. SMP AP bring-up
    // ------------------------------------------------------------------

    /// Boot secondary processor `idx` (hardware ID `hw_id`) starting at `entry`.
    ///
    /// # Safety
    /// May only be called once per AP during SMP bring-up after per-CPU stacks
    /// and boot trampolines are prepared.
    unsafe fn start_ap(idx: usize, hw_id: u32, entry: extern "C" fn());

    // ------------------------------------------------------------------
    // L. Platform discovery & entropy
    // ------------------------------------------------------------------

    /// Discover the platform firmware description table from `bi`.
    fn firmware(bi: &BootInfo) -> Firmware;

    /// Return the static PCI configuration space accessor for this platform.
    fn pci_config() -> &'static dyn PciConfig;

    /// Obtain a best-effort hardware entropy seed word.
    fn random_seed() -> u64;
}
