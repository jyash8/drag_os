//! `x86_64` implementation of [`crate::arch::seam::Arch`].
//!
//! Wires sections A–L of the seam contract to the existing `arch::x86_64`
//! helpers and kernel subsystems. Methods whose final factoring belongs to
//! M3 (interrupt/syscall/timer/IPI/SMP refactor) carry explicit `TODO(M3)`
//! comments with minimal safe equivalents or stubs.

use core::sync::atomic::Ordering;

use shared::boot::boot_info::BootInfo;
use shared::memory::address::{PhysAddr, VirtAddr};

use crate::arch::seam::{Arch, DateTime, Firmware, Ipi, IrqRoute, PciConfig, Polarity, Trigger};
use crate::arch::x86_64::{acpi, apic, cpu, gdt, io, ioapic, paging, pci, random, trampoline};
use crate::memory::uaccess::CopyRun;
use crate::syscalls;
use crate::tasks::{CpuContext, FpuBuf};

/// Zero-sized marker type implementing the `x86_64` side of the `Arch` seam.
pub struct X86_64;

/// Saved `RFLAGS` snapshot for [`X86_64::irq_save`] / [`X86_64::irq_restore`].
pub type X86_64IrqFlags = u64;

const RFLAGS_IF: u64 = 1 << 9;
const DEBUGCON_PORT: u16 = 0x402;
const TLB_SHOOTDOWN_VECTOR: u8 = 0xFE;
const RESCHEDULE_VECTOR: u8 = 0x81;

// Global assembly stubs defined in `arch::x86_64::uaccess`.
// Signature of `uaccess_copy_runs_nofault` reuses `memory::uaccess::CopyRun`
// so the extern declaration matches verbatim (no `clashing_extern_declarations`).
unsafe extern "C" {
    fn uaccess_copy(dst: *mut u8, src: *const u8, n: usize) -> usize;
    fn uaccess_clear(dst: *mut u8, n: usize) -> usize;
    fn uaccess_copy_runs_nofault(dst: *mut u8, runs: *const CopyRun, count: usize) -> usize;
}

/// Legacy CF8/CFC PCI configuration space accessor.
struct X86PciConfig;

static X86_PCI_CONFIG: X86PciConfig = X86PciConfig;

impl PciConfig for X86PciConfig {
    fn read_u8(&self, bus: u8, dev: u8, func: u8, offset: u16) -> u8 {
        let addr = pci::PciAddress::new(bus, dev, func);
        // SAFETY: CF8/CFC read-only config cycle on a BDF coordinate; absent
        // devices return 0xFF.
        unsafe { addr.read_config_u8(offset as u32) }
    }

    fn read_u16(&self, bus: u8, dev: u8, func: u8, offset: u16) -> u16 {
        let addr = pci::PciAddress::new(bus, dev, func);
        // SAFETY: CF8/CFC read-only config cycle on a BDF coordinate.
        unsafe { addr.read_config_u16(offset as u32) }
    }

    fn read_u32(&self, bus: u8, dev: u8, func: u8, offset: u16) -> u32 {
        let addr = pci::PciAddress::new(bus, dev, func);
        // SAFETY: CF8/CFC read-only config cycle on a BDF coordinate.
        unsafe { addr.read_config_u32(offset as u32) }
    }

    unsafe fn write_u8(&self, bus: u8, dev: u8, func: u8, offset: u16, val: u8) {
        let addr = pci::PciAddress::new(bus, dev, func);
        // SAFETY: Caller upholds PciConfig::write_u8 contract. `PciAddress`
        // exposes 16- and 32-bit writes, so perform a read-modify-write on the
        // aligned dword.
        unsafe {
            let aligned = (offset as u32) & !3;
            let shift = ((offset as u32) & 3) * 8;
            let dword = addr.read_config_u32(aligned);
            let updated = (dword & !(0xFFu32 << shift)) | (u32::from(val) << shift);
            addr.write_config_u32(aligned, updated);
        }
    }

    unsafe fn write_u16(&self, bus: u8, dev: u8, func: u8, offset: u16, val: u16) {
        let addr = pci::PciAddress::new(bus, dev, func);
        // SAFETY: Caller upholds PciConfig::write_u16 contract.
        unsafe { addr.write_config_u16(offset as u32, val) }
    }

    unsafe fn write_u32(&self, bus: u8, dev: u8, func: u8, offset: u16, val: u32) {
        let addr = pci::PciAddress::new(bus, dev, func);
        // SAFETY: Caller upholds PciConfig::write_u32 contract.
        unsafe { addr.write_config_u32(offset as u32, val) }
    }
}

/// Convert a neutral [`IrqRoute`] into an x86_64 IOAPIC [`ioapic::RedirectionEntry`].
#[allow(dead_code)]
fn to_ioapic_entry(route: IrqRoute) -> ioapic::RedirectionEntry {
    let trigger_mode = match route.trigger {
        Trigger::Edge => ioapic::TriggerMode::Edge,
        Trigger::Level => ioapic::TriggerMode::Level,
    };
    let polarity = match route.polarity {
        Polarity::ActiveHigh => ioapic::Polarity::ActiveHigh,
        Polarity::ActiveLow => ioapic::Polarity::ActiveLow,
    };
    ioapic::RedirectionEntry {
        vector: route.vector,
        delivery_mode: ioapic::DeliveryMode::Fixed,
        dest_mode: ioapic::DestinationMode::Physical,
        polarity,
        trigger_mode,
        masked: false,
        destination: route.cpu as u8,
    }
}

impl Arch for X86_64 {
    type Ctx = CpuContext;
    type Frame = CpuContext;
    type Fpu = FpuBuf;
    type IrqFlags = X86_64IrqFlags;

    // ------------------------------------------------------------------
    // A. Boot entry + early console
    // ------------------------------------------------------------------

    unsafe fn kernel_main(bi: *const BootInfo) -> ! {
        #[cfg(test)]
        {
            // SAFETY: Caller guarantees `bi` points to the bootloader's BootInfo.
            crate::kernel_main(bi)
        }
        #[cfg(not(test))]
        {
            unsafe extern "sysv64" {
                fn kernel_main(boot_info: *const ()) -> !;
            }
            // SAFETY: Caller guarantees `bi` points to the bootloader's `BootInfo`.
            // Both this call site and the `kernel_main` definition exported by
            // `main.rs` are compiled in the same build with the `sysv64` ABI and
            // pass the thin pointer in `rdi`; `*const ()` avoids `improper_ctypes`
            // on the non-`#[repr(C)]` `BootInfo` pointee.
            unsafe { kernel_main(bi.cast::<()>()) }
        }
    }

    fn early_console_init() {
        // QEMU isa-debugcon at port 0x402 requires no initialization.
    }

    fn early_write(b: u8) {
        // SAFETY: Writing a byte to the isa-debugcon port (0x402) has only
        // debug-log output side effects.
        unsafe { io::outb(DEBUGCON_PORT, b) };
    }

    fn shutdown() -> ! {
        acpi::poweroff()
    }

    fn reboot() -> ! {
        acpi::reboot()
    }

    // ------------------------------------------------------------------
    // B. Paging & TLB management
    // ------------------------------------------------------------------

    fn root() -> PhysAddr {
        cpu::read_cr3()
    }

    unsafe fn set_root(p: PhysAddr) {
        // SAFETY: Caller guarantees `p` is a valid PML4 containing the kernel
        // higher-half mappings and active code/stack.
        unsafe { cpu::write_cr3(p) };
    }

    fn flush_page(va: VirtAddr) {
        // SAFETY: `invlpg` runs at CPL0 and is defined as a no-op for
        // non-present addresses.
        unsafe { paging::invlpg(va.0) };
    }

    fn flush_all() {
        // SAFETY: Reloads CR3 with its existing PCID tag and no-flush bit
        // clear, invalidating all non-global entries for the current context.
        unsafe { cpu::flush_current_context() };
    }

    fn shootdown(va: Option<VirtAddr>, all: bool) {
        if all {
            let _ = crate::smp::flush_tlb_all_cores();
        } else if let Some(addr) = va {
            let _ = crate::smp::flush_tlb_page(addr.0);
        }
    }

    // ------------------------------------------------------------------
    // C. CPU / IRQ masking / idle
    // ------------------------------------------------------------------

    fn irq_save() -> Self::IrqFlags {
        let flags = cpu::read_flags();
        if (flags & RFLAGS_IF) != 0 {
            cpu::cli();
        }
        flags
    }

    fn irq_restore(f: Self::IrqFlags) {
        if (f & RFLAGS_IF) != 0 {
            cpu::sti();
        }
    }

    fn irq_enabled() -> bool {
        (cpu::read_flags() & RFLAGS_IF) != 0
    }

    fn halt() {
        cpu::hlt();
    }

    fn wait_irq() {
        cpu::sti();
        cpu::hlt();
    }

    fn cpu_id() -> u32 {
        crate::smp::current_cpu_id()
    }

    fn cpu_count() -> usize {
        crate::smp::CPU_COUNT.load(Ordering::Relaxed)
    }

    // ------------------------------------------------------------------
    // D. Context switch + thread entry
    // ------------------------------------------------------------------

    unsafe fn ctx_init(stack_top: u64, entry: extern "C" fn()) -> Self::Ctx {
        let mut ctx = CpuContext::default();
        ctx.rip = entry as *const () as u64;
        ctx.rsp = stack_top;
        ctx.cs = gdt::KERNEL_CODE_SELECTOR as u64;
        ctx.ss = gdt::KERNEL_DATA_SELECTOR as u64;
        ctx.rflags = RFLAGS_IF | 0x2; // IF=1, reserved bit 1 always set
        ctx
    }

    unsafe fn switch(prev: *mut Self::Ctx, next: *const Self::Ctx) {
        const _: () = {
            assert!(core::mem::offset_of!(CpuContext, rbx) == 0x08);
            assert!(core::mem::offset_of!(CpuContext, rbp) == 0x30);
            assert!(core::mem::offset_of!(CpuContext, r12) == 0x58);
            assert!(core::mem::offset_of!(CpuContext, r13) == 0x60);
            assert!(core::mem::offset_of!(CpuContext, r14) == 0x68);
            assert!(core::mem::offset_of!(CpuContext, r15) == 0x70);
            assert!(core::mem::offset_of!(CpuContext, rip) == 0x78);
            assert!(core::mem::offset_of!(CpuContext, cs) == 0x80);
            assert!(core::mem::offset_of!(CpuContext, rflags) == 0x88);
            assert!(core::mem::offset_of!(CpuContext, rsp) == 0x90);
            assert!(core::mem::offset_of!(CpuContext, ss) == 0x98);
        };
        // SAFETY: Caller upholds `Arch::switch` contract (`prev` writable,
        // `next` initialized by `switch` or `ctx_init` with a live stack).
        // Const assertions above pin `CpuContext` field offsets to match
        // `cpu::cooperative_ctx_switch`.
        unsafe { cpu::cooperative_ctx_switch(prev, next) };
    }

    unsafe fn enter_user(entry: u64, sp: u64) -> ! {
        // SAFETY: Caller guarantees `entry` and `sp` are valid user addresses
        // in the active address space.
        unsafe { cpu::jump_to_user_mode(entry, sp) }
    }

    unsafe fn resume(frame: *mut Self::Frame) -> ! {
        // SAFETY: Caller guarantees `frame` points to a valid `CpuContext` +
        // `iretq` frame matching AGENTS.md §4 on a live kernel stack.
        unsafe { cpu::switch_to_stack_and_iretq(frame as u64) }
    }

    // ------------------------------------------------------------------
    // E. Interrupt / exception entry
    // ------------------------------------------------------------------

    fn install_handlers() {
        crate::interrupts::init();
    }

    fn exception_dispatch(f: &mut Self::Frame) {
        // Note: `CpuContext` does not carry a hardware vector or error code;
        // vector-specific exceptions are dispatched directly by the per-vector
        // IDT handlers in `crate::interrupts`. For a generic frame routed
        // through the seam, terminate faulting user tasks with SIGSEGV (11)
        // and panic on kernel-mode faults (respecting `BOOT_TEST_MODE` ACPI
        // poweroff per AGENTS.md §0a).
        if (f.cs & 3) == 3 {
            crate::dprintln!(
                "USER EXCEPTION via Arch::exception_dispatch: rip={:#x}, cs={:#x}, rflags={:#x}, rsp={:#x}",
                f.rip, f.cs, f.rflags, f.rsp
            );
            crate::tasks::exit_signal_ctx(11, true);
        } else {
            crate::dprintln!(
                "KERNEL EXCEPTION via Arch::exception_dispatch: rip={:#x}, cs={:#x}, rflags={:#x}, rsp={:#x}",
                f.rip, f.cs, f.rflags, f.rsp
            );
            panic!("unhandled kernel exception via Arch::exception_dispatch");
        }
    }

    fn irq_ack(_vector: u8) {
        // x86_64 xAPIC acknowledges interrupts on vector delivery; EOI is
        // sent via `irq_eoi`.
    }

    fn irq_eoi(_vector: u8) {
        apic::lapic_eoi();
    }

    fn irq_route(gsi: u32, vector: u8, cpu: u32) -> bool {
        if gsi > u8::MAX as u32 {
            return false;
        }
        let max_entries = ioapic::ioapic_max_redirection_entries();
        if gsi >= max_entries {
            return false;
        }
        let apic_id = crate::smp::CPU_APIC_IDS
            .get(cpu as usize)
            .map(|id| id.load(Ordering::Relaxed))
            .unwrap_or(cpu);
        // Shared-GSI guard: one redirection entry exists per GSI, so a line
        // another device already owns must not be retargeted -- the caller's
        // IDT vector could never receive it and the first owner would go
        // silent. Report failure instead (precedent: linuxkpi/virtio.rs
        // refuses to steal an already-routed INTx).
        let current = ioapic::ioapic_get_redirection(gsi as u8);
        if !current.masked && current.vector != 0 && current.vector != vector {
            crate::dprintln!(
                "[irq] gsi={} already routed to vec={:#x}; refusing to retarget to vec={:#x}",
                gsi,
                current.vector,
                vector
            );
            return false;
        }
        ioapic::ioapic_route_irq(gsi as u8, vector, apic_id);
        let back = ioapic::ioapic_get_redirection(gsi as u8);
        back.vector == vector && !back.masked && back.destination == apic_id as u8
    }

    fn irq_mask(gsi: u32) {
        if gsi <= u8::MAX as u32 {
            ioapic::ioapic_mask_irq(gsi as u8);
        }
    }

    fn irq_unmask(gsi: u32) {
        if gsi <= u8::MAX as u32 {
            ioapic::ioapic_unmask_irq(gsi as u8);
        }
    }

    fn send_ipi(cpu: u32, ipi: Ipi) {
        let apic_id = crate::smp::CPU_APIC_IDS
            .get(cpu as usize)
            .map(|id| id.load(Ordering::Relaxed))
            .unwrap_or(cpu);
        match ipi {
            Ipi::Reschedule => apic::lapic_send_ipi(apic_id, RESCHEDULE_VECTOR as u32),
            Ipi::TlbShootdown => apic::lapic_send_ipi(apic_id, TLB_SHOOTDOWN_VECTOR as u32),
            Ipi::Stop => {
                // Deliver stop via NMI rather than a maskable fixed vector so
                // it cannot be blocked by IF=0 and runs on `NMI_IST_INDEX` in
                // `crate::interrupts::nmi_handler`.
                apic::lapic_send_nmi(apic_id);
            }
            Ipi::Nmi => apic::lapic_send_nmi(apic_id),
            Ipi::Fixed(vec) => apic::lapic_send_ipi(apic_id, vec as u32),
        }
    }

    // ------------------------------------------------------------------
    // F. Syscall entry
    // ------------------------------------------------------------------

    fn syscall_init() {
        syscalls::init_syscalls();
    }

    #[unsafe(naked)]
    unsafe extern "C" fn syscall_entry() {
        // SAFETY: Tail-jumps directly to `crate::syscalls::syscall_entry`
        // without touching the stack or any register, preserving the hardware
        // `syscall` entry contract (user RSP, RCX=RIP, R11=RFLAGS, IF=0).
        core::arch::naked_asm!("jmp {}", sym syscalls::syscall_entry);
    }

    fn syscall_nr(f: &Self::Frame) -> u64 {
        f.rax
    }

    fn syscall_args(f: &Self::Frame) -> [u64; 6] {
        [f.rdi, f.rsi, f.rdx, f.r10, f.r8, f.r9]
    }

    fn syscall_set_return(f: &mut Self::Frame, v: i64) {
        f.rax = v as u64;
    }

    // ------------------------------------------------------------------
    // G. Timer & clocks
    // ------------------------------------------------------------------

    fn timer_init(hz: u32) {
        apic::calibrate_lapic();
        let period_us = if hz == 0 {
            apic::lapic_period_us()
        } else {
            (1_000_000u32 / hz).max(50)
        };
        apic::lapic_timer_start(crate::interrupts::TIMER_INTERRUPT_ID, period_us);
    }

    fn timer_arm(deadline_ticks: u64) {
        let now = crate::time::TICKS.load(Ordering::Relaxed) as u64;
        let delta_us = deadline_ticks
            .saturating_sub(now)
            .saturating_mul(1000)
            .clamp(50, 4000);
        apic::lapic_timer_rearm(delta_us as u32);
    }

    fn ticks() -> u64 {
        crate::time::TICKS.load(Ordering::Relaxed) as u64
    }

    fn cycles() -> u64 {
        cpu::read_tsc()
    }

    fn cycles_per_sec() -> u64 {
        crate::prof::tsc_khz().saturating_mul(1000)
    }

    fn wall_clock() -> DateTime {
        let dt = crate::drivers::rtc::read_datetime();
        DateTime {
            year: dt.year,
            month: dt.month,
            day: dt.day,
            hours: dt.hours,
            minutes: dt.minutes,
            seconds: dt.seconds,
        }
    }

    // ------------------------------------------------------------------
    // H. Port I/O or MMIO
    // ------------------------------------------------------------------

    unsafe fn inb(p: u16) -> u8 {
        // SAFETY: Caller upholds `Arch::inb` contract.
        unsafe { io::inb(p) }
    }

    unsafe fn outb(p: u16, v: u8) {
        // SAFETY: Caller upholds `Arch::outb` contract.
        unsafe { io::outb(p, v) }
    }

    unsafe fn inl(p: u16) -> u32 {
        // SAFETY: Caller upholds `Arch::inl` contract.
        unsafe { io::inl(p) }
    }

    unsafe fn outl(p: u16, v: u32) {
        // SAFETY: Caller upholds `Arch::outl` contract.
        unsafe { io::outl(p, v) }
    }

    unsafe fn ioremap(pa: PhysAddr, len: usize) -> VirtAddr {
        crate::memory::mmio::map_device_memory(pa, len)
            .expect("x86_64::ioremap: no MMIO window space")
    }

    // ------------------------------------------------------------------
    // I. User memory access
    // ------------------------------------------------------------------

    unsafe fn copy_from_user(dst: *mut u8, src: u64, n: usize) -> usize {
        if n == 0 {
            return 0;
        }
        // SAFETY: Caller guarantees `dst` is writable for `n` bytes. Faults
        // on `src` are trapped by `arch::x86_64::uaccess`'s fixup table and
        // return the number of bytes not copied.
        unsafe { uaccess_copy(dst, src as *const u8, n) }
    }

    unsafe fn copy_to_user(dst: u64, src: *const u8, n: usize) -> usize {
        if n == 0 {
            return 0;
        }
        // SAFETY: Caller guarantees `src` is readable for `n` bytes. Faults
        // on `dst` are trapped by `arch::x86_64::uaccess`'s fixup table and
        // return the number of bytes not copied.
        unsafe { uaccess_copy(dst as *mut u8, src, n) }
    }

    unsafe fn clear_user(dst: u64, n: usize) -> usize {
        if n == 0 {
            return 0;
        }
        // SAFETY: Faults on `dst` are trapped by `arch::x86_64::uaccess`'s
        // fixup table and return nonzero.
        unsafe { uaccess_clear(dst as *mut u8, n) }
    }

    unsafe fn copy_runs_nofault(dst: u64, runs: &[(u64, usize)]) -> bool {
        if runs.is_empty() {
            return true;
        }
        const _: () = {
            assert!(core::mem::size_of::<(u64, usize)>() == core::mem::size_of::<CopyRun>());
            assert!(core::mem::align_of::<(u64, usize)>() == core::mem::align_of::<CopyRun>());
        };
        // SAFETY: Caller guarantees every `(ptr, len)` run references a valid
        // readable kernel buffer. The const asserts above verify size/align
        // parity with `#[repr(C)] CopyRun { src: *const u8, len: usize }`.
        unsafe {
            uaccess_copy_runs_nofault(dst as *mut u8, runs.as_ptr().cast::<CopyRun>(), runs.len())
                == 0
        }
    }

    // ------------------------------------------------------------------
    // J. FPU / SIMD state
    // ------------------------------------------------------------------

    fn fpu_init() {
        // SAFETY: Configures CR0/CR4/XCR0 and initializes x87/MXCSR on the
        // current CPU core.
        unsafe { cpu::init_fpu_sse() };
    }

    fn fpu_size() -> usize {
        core::mem::size_of::<FpuBuf>()
    }

    unsafe fn fpu_save(p: *mut u8) {
        // SAFETY: Caller guarantees `p` is a valid, writable, 64-byte-aligned
        // `FpuBuf` buffer and `fpu_init()` has run on this CPU.
        unsafe { cpu::xsaveopt(p as u64) };
    }

    unsafe fn fpu_restore(p: *const u8) {
        // SAFETY: Caller guarantees `p` is a valid, readable, 64-byte-aligned
        // `FpuBuf` buffer and `fpu_init()` has run on this CPU.
        unsafe { cpu::xrstor(p as u64) };
    }

    // ------------------------------------------------------------------
    // K. SMP AP bring-up
    // ------------------------------------------------------------------

    unsafe fn start_ap(idx: usize, hw_id: u32, entry: extern "C" fn()) {
        // TODO(M3): wire trampoline page/entry installation directly once
        // `crate::smp::boot_aps` is refactored behind the seam. The INIT-SIPI
        // sequence delegates to `arch::x86_64::trampoline::wake_ap`.
        let _ = (idx, entry);
        trampoline::wake_ap(hw_id);
    }

    // ------------------------------------------------------------------
    // L. Platform discovery & entropy
    // ------------------------------------------------------------------

    fn firmware(bi: &BootInfo) -> Firmware {
        match bi.rdsp {
            Some(rsdp) => Firmware::Acpi { rsdp },
            None => Firmware::None,
        }
    }

    fn pci_config() -> &'static dyn PciConfig {
        &X86_PCI_CONFIG
    }

    fn random_seed() -> u64 {
        random::rdrand_u64().unwrap_or_else(cpu::read_tsc)
    }
}
