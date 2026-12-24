//! x86_64 debug-register primitives (hardware breakpoints / watchpoints).
//!
//! Callers outside `arch/` use these instead of raw `asm!` (ARCH SEAM M0).

use core::arch::asm;

/// Reads the debug status register (DR6).
#[inline(always)]
pub fn read_dr6() -> u64 {
    let dr6: u64;
    unsafe {
        asm!("mov {}, dr6", out(reg) dr6, options(nomem, nostack));
    }
    dr6
}

/// Clears DR6 and DR7, disarming every hardware breakpoint on this CPU.
///
/// # Safety
/// Debug registers are per-CPU privileged state. The caller must own this
/// CPU's breakpoint configuration (the TEMP-DIAG watchpoint code does).
#[inline(always)]
pub unsafe fn disarm_hw_breakpoints() {
    unsafe {
        asm!(
            "xor eax, eax",
            "mov dr7, rax",
            "mov dr6, rax",
            options(nostack)
        );
    }
}

/// Arms DR0/DR1 as 8-byte write watchpoints on `sp + 120` / `sp + 128`
/// (a saved frame's rip / cs slots) and enables them in DR7.
///
/// # Safety
/// Same as [`disarm_hw_breakpoints`]; `sp` must be the live saved-frame
/// address the watchpoints are meant to observe.
#[inline(always)]
pub unsafe fn arm_frame_watchpoints(sp: u64) {
    // DR7: L0|L1 enables, RW=01 (write) for DR0/DR1, LEN=10 (8B) each.
    let dr7: u64 = 0x5 | (1u64 << 16) | (1u64 << 20) | (2u64 << 18) | (2u64 << 22);
    unsafe {
        asm!("mov dr0, {}", in(reg) sp + 120, options(nostack));
        asm!("mov dr1, {}", in(reg) sp + 128, options(nostack));
        asm!("mov dr7, {}", in(reg) dr7, options(nostack));
    }
}

/// Sets a local exact (execute) breakpoint at `addr` in DR0 and enables it
/// in DR7.
///
/// # Safety
/// Debug registers are per-CPU privileged state; the caller must own this
/// CPU's breakpoint configuration.
#[inline(always)]
pub unsafe fn set_hw_breakpoint(addr: u64) {
    unsafe {
        asm!(
            "mov dr0, {0}",
            "mov rax, 0x00010001", // local exact breakpoint enable (bit 0), write-only (bit 16)
            "mov dr7, rax",
            in(reg) addr,
            out("rax") _,
        );
    }
}

/// Read the hardware breakpoint state: (DR0, DR1, DR2, DR3, DR7).
pub fn read_hw_breakpoints() -> (u64, u64, u64, u64, u64) {
    let (d0, d1, d2, d3, d7): (u64, u64, u64, u64, u64);
    unsafe {
        asm!("mov {}, dr0", out(reg) d0, options(nomem, nostack));
        asm!("mov {}, dr1", out(reg) d1, options(nomem, nostack));
        asm!("mov {}, dr2", out(reg) d2, options(nomem, nostack));
        asm!("mov {}, dr3", out(reg) d3, options(nomem, nostack));
        asm!("mov {}, dr7", out(reg) d7, options(nomem, nostack));
    }
    (d0, d1, d2, d3, d7)
}

/// Load the hardware breakpoint state and clear DR6.
///
/// # Safety
/// Debug registers are per-CPU privileged state; the caller must be
/// switching this CPU to the thread that owns this configuration.
#[inline(always)]
pub unsafe fn write_hw_breakpoints(d0: u64, d1: u64, d2: u64, d3: u64, d7: u64) {
    unsafe {
        asm!("mov dr0, {}", in(reg) d0, options(nostack));
        asm!("mov dr1, {}", in(reg) d1, options(nostack));
        asm!("mov dr2, {}", in(reg) d2, options(nostack));
        asm!("mov dr3, {}", in(reg) d3, options(nostack));
        asm!("mov dr7, {}", in(reg) d7, options(nostack));
        asm!("xor eax, eax", "mov dr6, rax", out("rax") _, options(nostack));
    }
}
