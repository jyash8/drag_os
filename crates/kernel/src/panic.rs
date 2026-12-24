// arch-seam: no `Arch` method for reading the current stack pointer yet.
use crate::arch::x86_64::cpu::read_rsp;
use crate::arch::{Arch, Current};
use crate::serial_macro::COM1_PORT;
use core::panic::PanicInfo;

/// Forcibly unlocks the COM1 port. ONLY call this from the panic handler!
pub unsafe fn force_unlock_serial() {
    // We don't want to accidentally initialize the serial port if it panicked
    // before it was ever used, so we only unlock if the Lazy value has already
    // been forced. For simplicity right now, we can just force it:
    unsafe {
        COM1_PORT.force_unlock();
    }
}

/// Forcibly unlocks the COM1 port and the kernel spinlocks that a panic may
/// be holding when it fires. ONLY call this from the panic handler!
///
/// # Safety
/// A panic (e.g. a page fault in kernel mode while `exec` holds
/// `FRAME_ALLOCATOR` across `load_elf`) leaves that lock held on the panicking
/// core. Any other core spinning on `FRAME_ALLOCATOR.lock()` with interrupts
/// masked then hits the `SPIN DEADLOCK` detector, panics again, and — with a
/// second core faulting under its own masked-IDT state — escalates to a double
/// fault then a triple fault, which QEMU (under `-no-reboot`) reads as a machine
/// reset. Releasing the lock lets the waiter proceed instead of freeze the
/// machine. The allocator state on the panicking core is already corrupt and
/// the kernel is halting; the waiters continuing is strictly safer than the
/// guaranteed whole-machine freeze. Mirrors the `force_unlock_serial` and
/// `free_leaf`-clamp decisions AGENTS.md documents for the same deadlock.
pub unsafe fn force_unlock_kernel_locks() {
    unsafe {
        crate::memory::FRAME_ALLOCATOR.force_unlock();
        crate::tasks::force_unlock_current_process();
    }
}

#[cfg(not(test))] // blog_os: separate test-mode panic handler (see test_panic_handler)
#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    // Snapshot RSP first: the dump below must walk the FAULTING
    // call chain, not the panic printer's own frames.
    let panic_rsp: u64 = read_rsp();
    // Disable interrupts immediately.
    // We don't want a timer interrupt to context-switch away from our panic,
    // and we don't want hardware interrupts muddying the state.
    let _ = Current::irq_save();

    // This CPU is halting forever: clear its online bit so later TLB
    // shootdowns stop targeting it. A halted CPU never ticks
    // (heartbeat frozen), never acks an IPI (IF=0), and its bit is
    // otherwise never cleared -- every all-cores shootdown from the
    // surviving CPUs then burns the full spin budget before
    // TIMEOUT-PROCEED. Only here, never on a timeout: a timed-out
    // target may be a live CPU in a long IF=0 section that must keep
    // receiving flushes.
    crate::smp::CPU_ONLINE_MASK.fetch_and(
        !(1u64 << crate::smp::current_cpu_id() as usize),
        core::sync::atomic::Ordering::SeqCst,
    );

    unsafe {
        force_unlock_serial();
        force_unlock_kernel_locks();
    }

    crate::tprintln!("\n==================================================");
    crate::tprintln!("🚨 KERNEL PANIC");
    crate::tprintln!("==================================================");

    crate::tprintln!("Message: {}", info.message());
    crate::println!("KERNEL PANIC: {}", info.message()); // TEMP serial mirror

    if let Some(location) = info.location() {
        crate::tprintln!("Location: {}:{}", location.file(), location.line());
        crate::println!("PANIC@ {}:{}", location.file(), location.line()); // TEMP serial mirror
    } else {
        crate::tprintln!("Location: Unknown");
    }

    // Return-address chain (TEMP-DIAG): panic locations in alloc.rs
    // (capacity overflow) name the machinery, not the caller; the
    // stack words at the panic point identify the allocation site
    // via nm. Mirrors the REENTRY panic stk dump.
    {
        for i in 0..48u64 {
            let a = panic_rsp + i * 8;
            // Never fault the panic dump: a panic near the top of the
            // stack would read past the mapped stack into the guard page
            // and recurse, losing the original panic output.
            let mapped = crate::memory::space::probe_leaf_pte(Current::root(), a)
                .map_or(false, |(f, _)| (f & 1) != 0);
            if !mapped {
                crate::dprintln!("  [panic stk cutoff at +{:#x}]", i * 8);
                break;
            }
            // SAFETY: probe_leaf_pte confirmed the page is present in this
            // address space; the slot is inside the live panic stack.
            let w = unsafe { (a as *const u64).read_volatile() };
            crate::dprintln!("  [panic stk+{:#x}] = {:#x}", i * 8, w);
            crate::println!("  [panic stk+{:#x}] = {:#x}", i * 8, w);
        }
    }

    crate::tprintln!("==================================================");
    crate::tprintln!("System halted.");

    // Test boots power off instead of halting: a halted guest burns
    // the harness's full timeout (300-1200s) after the panic output
    // is already captured above. BOOT_TEST_MODE is set by the
    // bootloader only when the harness booted us (boot_info.reserved
    // bit 0); interactive boots keep halt-and-inspect behavior.
    // poweroff() diverges (ACPI _S5 + port fallbacks + halt loop).
    if crate::BOOT_TEST_MODE.load(core::sync::atomic::Ordering::Relaxed) {
        // Mirror to debugcon as well (uefi_debug.log survives the
        // poweroff even if the serial FIFO drops tail bytes).
        crate::dprintln!("KERNEL PANIC (test mode): powering off");
        if let Some(location) = info.location() {
            crate::dprintln!("PANIC@ {}:{}", location.file(), location.line());
        }
        crate::println!("KERNEL PANIC (test mode): powering off");
        Current::shutdown();
    }

    #[cfg(test)]
    crate::test_runner::exit_qemu(crate::test_runner::QemuExitCode::Failed);

    loop {
        Current::halt();
    }
}

/// Test-mode panic handler (blog_os `test_panic_handler`).
///
/// Prints the failure on serial and exits QEMU with `QemuExitCode::Failed`
/// so `cargo test` reports a red test instead of hanging the machine.
#[cfg(test)]
pub fn test_panic_handler(info: &PanicInfo) -> ! {
    let _ = Current::irq_save();
    unsafe {
        force_unlock_serial();
    }
    crate::println!("[failed]");
    crate::println!("Error: {}\n", info);
    crate::tprintln!("[failed]\nError: {}\n", info);
    crate::test_runner::exit_qemu(crate::test_runner::QemuExitCode::Failed);
    loop {
        Current::halt();
    }
}

#[cfg(test)]
#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    test_panic_handler(info)
}
