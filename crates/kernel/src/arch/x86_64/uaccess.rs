//! x86_64 user-access stubs (`stac`/`clac` + `rep movsb` copies, SMAP-safe).
//!
//! The fixup-table symbols exported here are consumed by the page-fault
//! handler through `crate::memory::uaccess::{fixup_nofault, fixup_for}`;
//! the extern declarations and fixup classification stay in
//! `memory/uaccess.rs` (they are policy, not instruction encoding).
//! Moved verbatim from `memory/uaccess.rs` (ARCH SEAM M0).

use core::arch::global_asm;

global_asm!(r#"
.text
.global uaccess_copy
uaccess_copy:
    mov %rdx, %rcx
    stac
.global uaccess_insn
uaccess_insn:
    rep movsb
    clac
    xor %eax, %eax
    ret
.global uaccess_fixup
uaccess_fixup:
    clac
    mov %rcx, %rax
    ret

/* no-fault user copy: (dst, src, n) -> 0 ok / nonzero fault without invoking demand paging */
.global uaccess_copy_nofault
uaccess_copy_nofault:
    mov %rdx, %rcx
    stac
.global uaccess_nofault_insn
uaccess_nofault_insn:
    rep movsb
    clac
    xor %eax, %eax
    ret
.global uaccess_nofault_fixup
uaccess_nofault_fixup:
    clac
    mov $1, %eax
    ret

/* no-fault scatter-to-user copy: (dst, runs_ptr, count) -> 0 ok / 1 fault (ONE stac/clac) */
.global uaccess_copy_runs_nofault
uaccess_copy_runs_nofault:
    test %rdx, %rdx
    jz 2f
    mov %rsi, %r8
    mov %rdx, %r9
    stac
1:  mov (%r8), %rsi
    mov 8(%r8), %rcx
.global uaccess_runs_nofault_insn
uaccess_runs_nofault_insn:
    rep movsb
    add $16, %r8
    dec %r9
    jnz 1b
    clac
2:  xor %eax, %eax
    ret
.global uaccess_runs_nofault_fixup
uaccess_runs_nofault_fixup:
    clac
    mov $1, %eax
    ret

/* zero user memory: (dst, len) -> 0 ok / nonzero fault */
.global uaccess_clear
uaccess_clear:
    xor %eax, %eax
    stac
.global uaccess_clear_s
uaccess_clear_s:
    cmp $1, %rsi
    jne 1f
    movb $0, (%rdi)
    clac
    ret
1:  mov %rsi, %rcx
    rep stosb
.global uaccess_clear_e
uaccess_clear_e:
    clac
    ret
.global uaccess_clear_fixup
uaccess_clear_fixup:
    clac
    mov $-1, %eax
    ret

/* u32 compare-exchange on user memory: (ptr, expected, new) -> old in eax, rdx=0 ok / 1 fault */
.global uaccess_cmpxchg32
uaccess_cmpxchg32:
    mov %esi, %eax
    xor %ecx, %ecx
    stac
.global uaccess_cmpxchg_insn
uaccess_cmpxchg_insn:
    lock cmpxchg %edx, (%rdi)
    clac
    mov %rcx, %rdx
    ret
.global uaccess_cmpxchg_fixup
uaccess_cmpxchg_fixup:
    clac
    mov $1, %edx
    ret
"#, options(att_syntax));
