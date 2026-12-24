//! AArch64 architecture backend skeleton (M4).
//!
//! Targets the QEMU `virt` machine (4 KiB translation granule) for M5 bring-up.
//! Every hardware-facing method is intentionally stubbed with
//! `unimplemented!("aarch64: ...")` until M5–M7 fill in the real code.
//!
//! # Contract
//! Implements [`crate::arch::seam::Arch`] (`PLAN.md` §2, sections A–L).
//! Wired into `crates/kernel/src/arch/mod.rs` under `cfg(target_arch = "aarch64")`.
//!
//! # Planned Hardware Mapping (QEMU `virt`)
//! - **Early console (`console`)**: PL011 UART at `0x0900_0000` (MMIO; no port I/O).
//! - **Paging (`paging`)**: `TTBR0_EL1` (user), `TTBR1_EL1` (kernel), `TCR_EL1`,
//!   `MAIR_EL1` (normal WB / device nGnRnE), `TLBI` shootdown, ASIDs.
//! - **Interrupts (`gic`)**: GICv3 distributor `0x0800_0000`, redistributor
//!   `0x080A_0000`, SGI/PPI/SPI routing (`ICC_*` system registers).
//! - **Timer (`timer`)**: ARM architectural generic timer (`CNTPCT_EL0`,
//!   `CNTFRQ_EL0`, `CNTP_TVAL_EL0` / `CNTP_CTL_EL0`).
//! - **SMP (`psci`)**: PSCI `CPU_ON` / `SYSTEM_OFF` / `SYSTEM_RESET` via `hvc`/`smc`,
//!   per-CPU pointer in `TPIDR_EL1`.
//! - **PCI (`pci`)**: PCIe ECAM configuration space at `0x40_1000_0000`.
//! - **FPU (`fpsimd`)**: 32 × 128-bit vector registers (`q0`–`q31`) + `FPCR`/`FPSR`
//!   (520 bytes total, 16-byte aligned).
//! - **Firmware / discovery**: Flattened Device Tree (FDT/DTB); no ACPI/CPUID.
//! - **Linker layout**: `kernel-aarch64.ld` (physical load base `0x4008_0000`).

use shared::boot::boot_info::BootInfo;
use shared::memory::address::{PhysAddr, VirtAddr};

use crate::arch::seam::{Arch, DateTime, Firmware, Ipi, PciConfig};

/// Zero-sized marker type implementing the AArch64 side of the `Arch` seam.
pub struct Aarch64;

/// Saved callee-saved kernel context (`x19`–`x28`, `fp`/`x29`, `lr`/`x30`, `sp`).
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct Aarch64Ctx {
    pub x19_x28: [u64; 10],
    pub fp: u64,
    pub lr: u64,
    pub sp: u64,
}

/// Full EL1 exception/trap frame (`x0`–`x30`, `sp_el0`, `elr_el1`, `spsr_el1`).
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct Aarch64Frame {
    pub x: [u64; 31],
    pub sp_el0: u64,
    pub elr_el1: u64,
    pub spsr_el1: u64,
}

/// Per-thread FPSIMD state (`q0`–`q31` + `FPCR` + `FPSR`).
#[repr(C, align(16))]
#[derive(Debug, Clone, Copy)]
pub struct Aarch64Fpu {
    pub v: [u128; 32],
    pub fpcr: u32,
    pub fpsr: u32,
}

/// Saved `DAIF` interrupt-mask register snapshot.
pub type Aarch64IrqFlags = u64;

/// Canonical MMIO bases on the QEMU `virt` platform (M5).
pub mod virt_map {
    /// Physical RAM start on QEMU `virt`.
    pub const RAM_BASE: u64 = 0x4000_0000;
    /// Kernel link/load address (RAM + 512 KiB; matches `kernel-aarch64.ld`).
    pub const KERNEL_LOAD_BASE: u64 = 0x4008_0000;
    /// PL011 UART0 base address.
    pub const PL011_UART0_BASE: u64 = 0x0900_0000;
    /// GICv3 distributor base address.
    pub const GICD_BASE: u64 = 0x0800_0000;
    /// GICv3 redistributor base address.
    pub const GICR_BASE: u64 = 0x080A_0000;
    /// PCIe high ECAM configuration window base address.
    pub const PCIE_ECAM_BASE: u64 = 0x40_1000_0000;
}

/// Placeholder module for the PL011 UART early console (M5).
pub mod console {
    /// PL011 base address on QEMU `virt`.
    pub const BASE: u64 = super::virt_map::PL011_UART0_BASE;
}

/// Placeholder module for AArch64 4 KiB-granule paging (`TTBR0/1`, `TCR`, `MAIR`) (M5).
pub mod paging {
    /// Translation granule size in bytes (4 KiB).
    pub const GRANULE_SIZE: usize = 4096;
}

/// Placeholder module for the GICv3 interrupt controller (M5).
pub mod gic {
    /// GICv3 distributor base address.
    pub const GICD_BASE: u64 = super::virt_map::GICD_BASE;
    /// GICv3 redistributor base address.
    pub const GICR_BASE: u64 = super::virt_map::GICR_BASE;
}

/// Placeholder module for the ARM architectural generic timer (M5).
pub mod timer {}

/// Placeholder module for PSCI power control and SMP AP bring-up (M5).
pub mod psci {
    /// PSCI `SYSTEM_OFF` function ID (SMC64/HVC64).
    pub const SYSTEM_OFF: u32 = 0x8400_0008;
    /// PSCI `SYSTEM_RESET` function ID (SMC64/HVC64).
    pub const SYSTEM_RESET: u32 = 0x8400_0009;
    /// PSCI `CPU_ON` function ID (64-bit).
    pub const CPU_ON_64: u32 = 0xC400_0003;
}

/// Placeholder module for PCIe ECAM configuration access (M7).
pub mod pci {
    use crate::arch::seam::PciConfig;

    /// High ECAM window base on QEMU `virt`.
    pub const ECAM_BASE: u64 = super::virt_map::PCIE_ECAM_BASE;

    /// Stub ECAM PCI configuration accessor (M7).
    pub struct EcamPciConfig;

    impl PciConfig for EcamPciConfig {
        fn read_u8(&self, _bus: u8, _dev: u8, _func: u8, _offset: u16) -> u8 {
            unimplemented!("aarch64: ECAM pci read_u8 (M7)")
        }

        fn read_u16(&self, _bus: u8, _dev: u8, _func: u8, _offset: u16) -> u16 {
            unimplemented!("aarch64: ECAM pci read_u16 (M7)")
        }

        fn read_u32(&self, _bus: u8, _dev: u8, _func: u8, _offset: u16) -> u32 {
            unimplemented!("aarch64: ECAM pci read_u32 (M7)")
        }

        unsafe fn write_u8(&self, _bus: u8, _dev: u8, _func: u8, _offset: u16, _val: u8) {
            unimplemented!("aarch64: ECAM pci write_u8 (M7)")
        }

        unsafe fn write_u16(&self, _bus: u8, _dev: u8, _func: u8, _offset: u16, _val: u16) {
            unimplemented!("aarch64: ECAM pci write_u16 (M7)")
        }

        unsafe fn write_u32(&self, _bus: u8, _dev: u8, _func: u8, _offset: u16, _val: u32) {
            unimplemented!("aarch64: ECAM pci write_u32 (M7)")
        }
    }

    pub static ECAM: EcamPciConfig = EcamPciConfig;
}

/// Placeholder module for FPSIMD save/restore (`q0`–`q31`, `FPCR`, `FPSR`) (M5).
pub mod fpsimd {
    /// Size of [`super::Aarch64Fpu`] in bytes.
    pub const STATE_SIZE: usize = core::mem::size_of::<super::Aarch64Fpu>();
}

impl Arch for Aarch64 {
    type Ctx = Aarch64Ctx;
    type Frame = Aarch64Frame;
    type Fpu = Aarch64Fpu;
    type IrqFlags = Aarch64IrqFlags;

    // --- A. Boot entry + early console (PL011) ---

    /// Entry point after the M5 EL1 boot stub configures `SP` and `VBAR_EL1`.
    unsafe fn kernel_main(_bi: *const BootInfo) -> ! {
        unimplemented!("aarch64: kernel_main (M5)")
    }

    /// Initialize PL011 UART0 at [`virt_map::PL011_UART0_BASE`].
    fn early_console_init() {
        unimplemented!("aarch64: PL011 early_console_init (M5)")
    }

    /// Write a single byte to PL011 UART0 (busy-wait on TXFF).
    fn early_write(_b: u8) {
        unimplemented!("aarch64: PL011 early_write (M5)")
    }

    /// Power off via PSCI `SYSTEM_OFF`.
    fn shutdown() -> ! {
        unimplemented!("aarch64: PSCI SYSTEM_OFF shutdown (M5)")
    }

    /// Reboot via PSCI `SYSTEM_RESET`.
    fn reboot() -> ! {
        unimplemented!("aarch64: PSCI SYSTEM_RESET reboot (M5)")
    }

    // --- B. Paging (`TTBR0_EL1` / `TTBR1_EL1` / `TCR_EL1` / `MAIR_EL1`) ---

    /// Read current user page-table root from `TTBR0_EL1`.
    fn root() -> PhysAddr {
        unimplemented!("aarch64: read TTBR0_EL1 (M5)")
    }

    /// Switch user page-table root via `TTBR0_EL1` + `isb`.
    unsafe fn set_root(_p: PhysAddr) {
        unimplemented!("aarch64: write TTBR0_EL1 (M5)")
    }

    /// Invalidate a single virtual address via `TLBI VAE1IS`.
    fn flush_page(_va: VirtAddr) {
        unimplemented!("aarch64: TLBI flush_page (M5)")
    }

    /// Invalidate all EL1/EL0 TLB entries via `TLBI VMALLE1IS`.
    fn flush_all() {
        unimplemented!("aarch64: TLBI flush_all (M5)")
    }

    /// Broadcast TLB invalidation across the inner-shareable domain.
    fn shootdown(_va: Option<VirtAddr>, _all: bool) {
        unimplemented!("aarch64: TLBI shootdown (M5)")
    }

    // --- C. CPU / IRQ masking (`DAIF`) / idle (`wfi`) ---

    /// Save `DAIF` and mask IRQs (`msr daifset, #2`).
    fn irq_save() -> Self::IrqFlags {
        unimplemented!("aarch64: DAIF irq_save (M5)")
    }

    /// Restore `DAIF` from a previous [`Arch::irq_save`] call.
    fn irq_restore(_f: Self::IrqFlags) {
        unimplemented!("aarch64: DAIF irq_restore (M5)")
    }

    /// Return whether IRQs are currently unmasked (`DAIF.I == 0`).
    fn irq_enabled() -> bool {
        unimplemented!("aarch64: DAIF irq_enabled (M5)")
    }

    /// Halt the core (`wfi` loop with IRQs masked).
    fn halt() {
        unimplemented!("aarch64: halt (M5)")
    }

    /// Wait for an interrupt (`wfi`).
    fn wait_irq() {
        unimplemented!("aarch64: wfi wait_irq (M5)")
    }

    /// Return the logical CPU index (from `TPIDR_EL1` / `MPIDR_EL1`).
    fn cpu_id() -> u32 {
        unimplemented!("aarch64: cpu_id via TPIDR_EL1/MPIDR_EL1 (M5)")
    }

    /// Return the number of online CPUs.
    fn cpu_count() -> usize {
        unimplemented!("aarch64: cpu_count (M5)")
    }

    // --- D. Context switch + thread entry ---

    /// Build an initial kernel context targeting `entry` with stack `stack_top`.
    unsafe fn ctx_init(_stack_top: u64, _entry: extern "C" fn()) -> Self::Ctx {
        unimplemented!("aarch64: ctx_init (M5)")
    }

    /// Save callee-saved registers into `prev` and restore from `next`.
    unsafe fn switch(_prev: *mut Self::Ctx, _next: *const Self::Ctx) {
        unimplemented!("aarch64: context switch (M5)")
    }

    /// Drop to EL0 at `entry` with user stack `sp` via `eret`.
    unsafe fn enter_user(_entry: u64, _sp: u64) -> ! {
        unimplemented!("aarch64: enter_user eret (M6)")
    }

    /// Restore a saved trap frame and resume via `eret`.
    unsafe fn resume(_frame: *mut Self::Frame) -> ! {
        unimplemented!("aarch64: resume eret (M5)")
    }

    // --- E. Interrupt / exception entry (GICv3) ---

    /// Install the EL1 exception vector table into `VBAR_EL1`.
    fn install_handlers() {
        unimplemented!("aarch64: install VBAR_EL1 handlers (M5)")
    }

    /// Dispatch a synchronous exception / IRQ / FIQ / SError from `ESR_EL1`.
    fn exception_dispatch(_f: &mut Self::Frame) {
        unimplemented!("aarch64: exception_dispatch (M5)")
    }

    /// Acknowledge an interrupt (`ICC_IAR1_EL1`).
    fn irq_ack(_vector: u8) {
        unimplemented!("aarch64: GICv3 irq_ack (M5)")
    }

    /// Signal end-of-interrupt (`ICC_EOIR1_EL1`).
    fn irq_eoi(_vector: u8) {
        unimplemented!("aarch64: GICv3 irq_eoi (M5)")
    }

    /// Route an SPI/PPI to a target CPU via GICD/GICR.
    fn irq_route(_gsi: u32, _vector: u8, _cpu: u32) -> bool {
        unimplemented!("aarch64: GICv3 irq_route (M5)")
    }

    /// Mask an interrupt line in GICv3 (`ICENABLER`).
    fn irq_mask(_gsi: u32) {
        unimplemented!("aarch64: GICv3 irq_mask (M5)")
    }

    /// Unmask an interrupt line in GICv3 (`ISENABLER`).
    fn irq_unmask(_gsi: u32) {
        unimplemented!("aarch64: GICv3 irq_unmask (M5)")
    }

    /// Send an SGI (`ICC_SGI1R_EL1`) to `cpu`.
    fn send_ipi(_cpu: u32, _ipi: Ipi) {
        unimplemented!("aarch64: GICv3 SGI send_ipi (M5)")
    }

    // --- F. Syscall entry (`svc #0`) ---

    /// Configure syscall entry (handled through the EL0 sync vector in `VBAR_EL1`).
    fn syscall_init() {
        unimplemented!("aarch64: syscall_init (M6)")
    }

    /// Raw EL0 `svc #0` entry trampoline.
    unsafe extern "C" fn syscall_entry() {
        unimplemented!("aarch64: svc syscall_entry (M6)")
    }

    /// Linux AArch64 ABI syscall number (`x8`).
    fn syscall_nr(_f: &Self::Frame) -> u64 {
        unimplemented!("aarch64: syscall_nr x8 (M6)")
    }

    /// Linux AArch64 ABI syscall arguments (`x0`–`x5`).
    fn syscall_args(_f: &Self::Frame) -> [u64; 6] {
        unimplemented!("aarch64: syscall_args x0..x5 (M6)")
    }

    /// Write syscall return value (`x0`).
    fn syscall_set_return(_f: &mut Self::Frame, _v: i64) {
        unimplemented!("aarch64: syscall_set_return x0 (M6)")
    }

    // --- G. Timer (ARM generic timer) ---

    /// Initialize the physical/virtual generic timer using `CNTFRQ_EL0`.
    fn timer_init(_hz: u32) {
        unimplemented!("aarch64: generic timer_init (M5)")
    }

    /// Rearm the one-shot timer (`CNTP_CVAL_EL0` / `CNTP_TVAL_EL0`).
    fn timer_arm(_deadline_ticks: u64) {
        unimplemented!("aarch64: generic timer_arm (M5)")
    }

    /// Return monotonic scheduler ticks.
    fn ticks() -> u64 {
        unimplemented!("aarch64: timer ticks (M5)")
    }

    /// Read the hardware counter (`CNTPCT_EL0`).
    fn cycles() -> u64 {
        unimplemented!("aarch64: CNTPCT_EL0 cycles (M5)")
    }

    /// Read the counter frequency (`CNTFRQ_EL0`).
    fn cycles_per_sec() -> u64 {
        unimplemented!("aarch64: CNTFRQ_EL0 cycles_per_sec (M5)")
    }

    /// Read the platform real-time wall clock (PL031 RTC in M7).
    fn wall_clock() -> DateTime {
        unimplemented!("aarch64: PL031 wall_clock (M7)")
    }

    // --- H. Port-IO (absent on AArch64) & MMIO ---

    /// Port I/O is absent on AArch64.
    unsafe fn inb(_p: u16) -> u8 {
        unimplemented!("aarch64: no port I/O (inb); use MMIO")
    }

    /// Port I/O is absent on AArch64.
    unsafe fn outb(_p: u16, _v: u8) {
        unimplemented!("aarch64: no port I/O (outb); use MMIO")
    }

    /// Port I/O is absent on AArch64.
    unsafe fn inl(_p: u16) -> u32 {
        unimplemented!("aarch64: no port I/O (inl); use MMIO")
    }

    /// Port I/O is absent on AArch64.
    unsafe fn outl(_p: u16, _v: u32) {
        unimplemented!("aarch64: no port I/O (outl); use MMIO")
    }

    /// Map a physical MMIO region with Device-nGnRnE attributes (`MAIR_EL1`).
    unsafe fn ioremap(_pa: PhysAddr, _len: usize) -> VirtAddr {
        unimplemented!("aarch64: ioremap Device-nGnRnE (M5)")
    }

    // --- I. User-memory access (PAN / exception fixup tables) ---

    /// Copy bytes from userspace into kernel memory.
    unsafe fn copy_from_user(_dst: *mut u8, _src: u64, _n: usize) -> usize {
        unimplemented!("aarch64: copy_from_user (M6)")
    }

    /// Copy bytes from kernel memory into userspace.
    unsafe fn copy_to_user(_dst: u64, _src: *const u8, _n: usize) -> usize {
        unimplemented!("aarch64: copy_to_user (M6)")
    }

    /// Zero a range of userspace memory.
    unsafe fn clear_user(_dst: u64, _n: usize) -> usize {
        unimplemented!("aarch64: clear_user (M6)")
    }

    /// Copy multiple runs into userspace without taking a fault handler panic.
    unsafe fn copy_runs_nofault(_dst: u64, _runs: &[(u64, usize)]) -> bool {
        unimplemented!("aarch64: copy_runs_nofault (M6)")
    }

    // --- J. FPU (FPSIMD) ---

    /// Enable EL1/EL0 FP/SIMD access via `CPACR_EL1.FPEN`.
    fn fpu_init() {
        unimplemented!("aarch64: CPACR_EL1 FPSIMD fpu_init (M5)")
    }

    /// Return the per-thread FPSIMD save-area size in bytes.
    fn fpu_size() -> usize {
        fpsimd::STATE_SIZE
    }

    /// Save `q0`–`q31`, `FPCR`, and `FPSR` to `p`.
    unsafe fn fpu_save(_p: *mut u8) {
        unimplemented!("aarch64: FPSIMD fpu_save (M5)")
    }

    /// Restore `q0`–`q31`, `FPCR`, and `FPSR` from `p`.
    unsafe fn fpu_restore(_p: *const u8) {
        unimplemented!("aarch64: FPSIMD fpu_restore (M5)")
    }

    // --- K. SMP AP bring-up (PSCI `CPU_ON`) ---

    /// Bring up a secondary core via PSCI `CPU_ON`.
    unsafe fn start_ap(_idx: usize, _hw_id: u32, _entry: extern "C" fn()) {
        unimplemented!("aarch64: PSCI CPU_ON start_ap (M5)")
    }

    // --- L. Discovery (FDT / ECAM / entropy) ---

    /// Discover the Flattened Device Tree (FDT/DTB) from `bi`.
    fn firmware(_bi: &BootInfo) -> Firmware {
        unimplemented!("aarch64: FDT firmware discovery (M5)")
    }

    /// Return the static PCIe ECAM configuration accessor.
    fn pci_config() -> &'static dyn PciConfig {
        &pci::ECAM
    }

    /// Return a seed derived from `CNTPCT_EL0` jitter (or `RNDR` when FEAT_RNG exists).
    fn random_seed() -> u64 {
        unimplemented!("aarch64: random_seed via CNTPCT_EL0/RNDR (M5)")
    }
}
