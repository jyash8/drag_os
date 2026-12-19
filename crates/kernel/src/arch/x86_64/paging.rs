//! x86_64 paging primitives: fault-address reads and TLB invalidation.
//!
//! Callers outside `arch/` use these instead of raw `asm!` (ARCH SEAM M0).

use core::arch::asm;

/// Reads the page-fault linear address register (CR2).
#[inline(always)]
pub fn read_cr2() -> u64 {
    let cr2: u64;
    unsafe {
        asm!("mov {}, cr2", out(reg) cr2, options(nomem, nostack, preserves_flags));
    }
    cr2
}

/// Invalidates the TLB entry for one page.
///
/// # Safety
/// `invlpg` is a privileged instruction. It is safe for any address the
/// kernel may name, including an unmapped one (the SDM defines it as a
/// no-op for non-present translations), but it must run at CPL0.
#[inline(always)]
pub unsafe fn invlpg(addr: u64) {
    unsafe {
        asm!("invlpg [{}]", in(reg) addr, options(nostack, preserves_flags));
    }
}

/// INVPCID type 2 (single-context): flushes all non-global entries tagged
/// with `pcid` on this CPU.
///
/// # Safety
/// Requires CPUID.7.0:EBX.10 (callers gate on `has_invpcid()`); the
/// descriptor built here is the architecturally required two-word form
/// `[pcid, 0]` for type 2.
#[inline(always)]
pub unsafe fn invpcid_single_ctx(pcid: u16) {
    let desc: [u64; 2] = [pcid as u64, 0];
    unsafe {
        asm!("invpcid {}, [{}]", in(reg) 2u64, in(reg) &desc, options(nostack));
    }
}

/// Naked page-fault entry: stores the fault-time source registers into the
/// `crate::interrupts::PF_CAP_*` diagnostic slots, then jumps into the
/// `x86-interrupt` handler with the CPU's stack exactly as it left it
/// (error code + iret frame). The IDT points at this stub (vector 14).
#[unsafe(naked)]
pub extern "C" fn page_fault_entry() {
    core::arch::naked_asm!(
        "mov qword ptr [rip + {rdx}], rdx",
        "mov qword ptr [rip + {rax}], rax",
        "mov qword ptr [rip + {rdi}], rdi",
        "mov qword ptr [rip + {rsi}], rsi",
        "jmp {handler}",
        rdx = sym crate::interrupts::PF_CAP_RDX,
        rax = sym crate::interrupts::PF_CAP_RAX,
        rdi = sym crate::interrupts::PF_CAP_RDI,
        rsi = sym crate::interrupts::PF_CAP_RSI,
        handler = sym crate::interrupts::page_fault_handler,
    );
}
