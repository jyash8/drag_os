//! x86_64 paging primitives: fault-address reads and TLB invalidation.
//!
//! The pure CR/TLB helpers moved to `kernel-arch` (crate split, final
//! increment) and are re-exported here so every
//! `crate::arch::x86_64::paging::...` path is unchanged. The naked
//! page-fault entry stays in the kernel: it names the kernel's
//! `interrupts::PF_CAP_*` diagnostic slots and `interrupts::page_fault_handler`.

pub use kernel_arch::paging::{invlpg, invpcid_single_ctx, read_cr2};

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
        "mov qword ptr [rip + {rbx}], rbx",
        "mov qword ptr [rip + {rcx}], rcx",
        "mov qword ptr [rip + {r14}], r14",
        "mov qword ptr [rip + {r15}], r15",
        "jmp {handler}",
        rdx = sym crate::interrupts::PF_CAP_RDX,
        rax = sym crate::interrupts::PF_CAP_RAX,
        rdi = sym crate::interrupts::PF_CAP_RDI,
        rsi = sym crate::interrupts::PF_CAP_RSI,
        rbx = sym crate::interrupts::PF_CAP_RBX,
        rcx = sym crate::interrupts::PF_CAP_RCX,
        r14 = sym crate::interrupts::PF_CAP_R14,
        r15 = sym crate::interrupts::PF_CAP_R15,
        handler = sym crate::interrupts::page_fault_handler,
    );
}
