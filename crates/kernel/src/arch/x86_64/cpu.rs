use core::{
    arch::asm,
    ptr::{addr_of, addr_of_mut},
};

use shared::memory::address::PhysAddr;

use crate::{
    arch::x86_64::gdt::{USER_CODE_SELECTOR, USER_DATA_SELECTOR},
    syscalls::SHELL_CTX,
};

// Pure instruction primitives moved to `kernel-arch` (ARCH SEAM tail).
// Re-exported so every `crate::arch::x86_64::cpu::...` path is unchanged.
pub use kernel_arch::cpu::{
    active_pml4_phys, cld, cli, flush_current_context, fxsave, fxrstor, hlt, init_fpu_sse, out32,
    read_cr0, read_cr3, read_cr3_raw, read_cr4, read_flags, read_rsp, read_stack_top,
    read_stack_words_8, read_tsc, sti, swapgs, without_interrupts, write_cr0, write_cr3, write_cr4,
    xrstor, xsaveopt,
};

pub static mut KERNEL_CR3: PhysAddr = PhysAddr(0);

/// Waits for PS/2 controller to not be busy (bit 1 of port 0x64).
/// Returns false on timeout — with QEMU `-machine i8042=off` (or hardware
/// without an 8042) port 0x64 reads 0xFF forever; callers must skip init.
unsafe fn ps2_wait_ready() -> bool {
    let mut n = 0usize;
    loop {
        let c = crate::arch::x86_64::io::inb(0x64);
        if c & 0x02 == 0 {
            return true;
        }
        n += 1;
        if n >= 100_000 {
            return false;
        }
    }
}

/// Configures PS/2 keyboard controller to send interrupt requests.
/// Writes to PS/2 controller at I/O port 0x64 to enable keyboard operation.
// ponytail: claims this keyboard's own evdev node (first alloc at boot, so
// minor 0) + sysfs/uevent registration; pushes target it, never an aggregate.
pub unsafe fn ps2_keyboard_init() {
    // Enable keyboard port (0xAE) via controller command port (0x64)
    if !ps2_wait_ready() {
        crate::dprintln!("[PS2KBD] no 8042 controller, skipping");
        return;
    }
    crate::arch::x86_64::io::outb(0x64, 0xAE);
    let minor = crate::drivers::keyboard::input_alloc_node(
        crate::drivers::keyboard::kbd_caps("dragos-ps2kbd"),
    );
    crate::drivers::keyboard::PS2_KBD_DEV
        .store(minor, core::sync::atomic::Ordering::Relaxed);
    crate::fs::sysfs::sysfs_register_input(minor, crate::fs::sysfs::EVDEV_CAPS_KBD);
    crate::dprintln!("[PS2KBD] evdev node event{minor} (minor {minor})");
}

/// Forward LED state to the PS/2 keyboard (P3 Task 3).
///
/// Sends the "Set LEDs" command (0xED) followed by the LED mask byte on the
/// PS/2 keyboard data port (0x60), waiting for ACK (0xFA) after each byte.
/// No-op if no 8042 controller is present.
pub unsafe fn ps2_set_leds(led_state: u8) {
    if !ps2_wait_ready() {
        return;
    }
    // Send "Set LEDs" command.
    crate::arch::x86_64::io::outb(0x60, 0xED);
    if !ps2_wait_for_ack() {
        return;
    }
    // Send LED mask byte.
    crate::arch::x86_64::io::outb(0x60, led_state);
    let _ = ps2_wait_for_ack();
}

/// Wait for PS/2 ACK (0xFA) from the keyboard on data port 0x60.
unsafe fn ps2_wait_for_ack() -> bool {
    let mut n = 0usize;
    loop {
        let c = crate::arch::x86_64::io::inb(0x60);
        if c == 0xFA {
            return true;
        }
        n += 1;
        if n >= 100_000 {
            return false;
        }
    }
}

pub unsafe extern "C" fn jump_to_user_mode(entry_point: u64, user_stack: u64) -> ! {
    // RFLAGS: 0x200 is the Interrupt Enable flag (IF).
    // 0x2 is a reserved bit that the x86 manual mandates must ALWAYS be 1.
    let rflags: u64 = 0x202;

    let user_data = USER_DATA_SELECTOR as u64;
    let user_code = USER_CODE_SELECTOR as u64;

    unsafe {
        asm!(
            "mov ds, {0:e}",
            "mov es, {0:e}",
            "mov fs, {0:e}",
            "mov gs, {0:e}",
            "push {0}", // SS (Stack segment)
            "push {1}", // RSP (Stack Pointer)
            "push {2}", // RFLAGS
            "push {3}", // CS (Code segment)
            "push {4}", // RIP (Instruction Pointer)
            // Clear out general purpose registers to prevent
            // leaking kernel data to user space
            "xor rax, rax",
            "xor rbx, rbx",
            "xor rcx, rcx",
            "xor rdx, rdx",
            "xor r8, r8",
            "xor r9, r9",
            "xor r10, r10",
            "xor r11, r11",
            "xor r12, r12",
            "xor r13, r13",
            "xor r14, r14",
            "xor r15, r15",

            "iretq",

            in(reg) user_data,
            in(reg) user_stack,
            in(reg) rflags,
            in(reg) user_code,
            in(reg) entry_point,
            options(noreturn)
        );
    }
}

pub unsafe fn execute_and_resume(entry: u64, stack: u64) {
    let ctx_ptr = addr_of_mut!(SHELL_CTX);

    unsafe {
        asm!(
            // Save all the calle-preserved registers
            "mov [r8+0x00], rbx",
            "mov [r8+0x08], rbp",
            "mov [r8+0x10], r12",
            "mov [r8+0x18], r13",
            "mov [r8+0x20], r14",
            "mov [r8+0x28], r15",

            // Save the shell's stack pointer
            "mov [r8 + 0x30], rsp",

            // Safe the instruction pointer (rip) of the local label '2'
            "lea r9, [rip + 2f]",
            "mov [r8 + 0x38], r9",

            "call {jump_func}",

            "2:",

            jump_func = sym jump_to_user_mode,

            in("r8") ctx_ptr,
            in("rdi") entry,
            in("rsi") stack,

            clobber_abi("C")
        );
    }
}

pub unsafe fn return_to_shell() -> ! {
    let ctx_ptr = addr_of!(SHELL_CTX);

    unsafe {
        asm!(
            "mov rbx, [r8 + 0x00]",
            "mov rbp, [r8 + 0x08]",
            "mov r12, [r8 + 0x10]",
            "mov r13, [r8 + 0x18]",
            "mov r14, [r8 + 0x20]",
            "mov r15, [r8 + 0x28]",

            "mov rsp, [r8 + 0x30]",

            "mov r9, [r8 + 0x38]",
            "jmp r9",

            in("r8") ctx_ptr,
            options(noreturn)
        )
    }
}

/// `sti; int 0x81`: enables interrupts and requests a voluntary reschedule.
/// `sti` takes effect after the next instruction, so the saved RFLAGS of the
/// yield carry IF=1 and interrupts can fire again once the thread is resumed.
///
/// # Safety
/// Only legal where yielding is (syscall body / idle), and no lock may be
/// held across the yield (AGENTS.md §1).
#[inline(always)]
pub unsafe fn enable_irqs_and_yield() {
    unsafe {
        asm!("sti", "int 0x81");
    }
}

/// Entry for both LAPIC timer ticks and voluntary `int 0x81` yields.
/// Discriminates by return address (`[rsp]` at entry): yield iff the return
/// address is within `YIELD_CALL_WINDOW` past `yield_rust_handler`'s start
/// and not within that window past `timer_rust_handler`'s start. SysV:
/// rdi = current_stack_ptr preserved, rsi = from_yield set, tail-jmp to the
/// checked inner fn. Naked so `[rsp]` is exactly the caller's return
/// address (docs and measurement discipline: `crate::smp`, AGENTS.md §16.15).
#[unsafe(naked)]
pub extern "C" fn timer_tick_on_core(_current_stack_ptr: u64) -> u64 {
    core::arch::naked_asm!(
        "mov rsi, qword ptr [rsp]",
        "lea rcx, [rip + {yield_handler}]",
        "sub rsi, rcx",
        "cmp rsi, {win}",
        "jae 1f",
        "mov rax, qword ptr [rsp]",
        "lea rcx, [rip + {timer_handler}]",
        "sub rax, rcx",
        "cmp rax, {win}",
        "jb 1f",
        "mov esi, 1",
        "jmp 2f",
        "1:",
        "xor esi, esi",
        "2:",
        "jmp {inner}",
        yield_handler = sym crate::time::yield_rust_handler,
        timer_handler = sym crate::time::timer_rust_handler,
        inner = sym crate::smp::timer_tick_on_core_checked,
        win = const crate::smp::YIELD_CALL_WINDOW,
    )
}

/// Naked idle entry: switches RSP to this CPU's private idle stack before
/// running any Rust (see `crate::smp::cpu_idle_loop` for the rationale).
#[unsafe(naked)]
pub extern "C" fn cpu_idle_loop(_my_id: usize) -> ! {
    core::arch::naked_asm!(
        // Keep IF=0 while switching off the caller's (parked/exiting
        // thread's) kernel stack: a tick before `mov rsp, rax` runs on
        // that stack after `current` is None and the thread may be picked
        // on another CPU (probe22/28/29 all faulted at top - 0x10d0 after
        // being interrupted at `mov rsp, rax`). `cpu_idle_loop_inner`
        // re-enables IRQs once safely on the private per-CPU idle stack.
        "cli",
        "call {cpu_id}",
        "mov rdi, rax",
        "call {idle_top}",
        "mov rsp, rax",
        "call {cpu_id2}",
        "mov rdi, rax",
        "call {inner}",
        cpu_id = sym crate::smp::current_cpu_id_for_idle,
        idle_top = sym crate::smp::idle_stack_top_for,
        cpu_id2 = sym crate::smp::current_cpu_id_for_idle,
        inner = sym crate::smp::cpu_idle_loop_inner,
    );
}

/// Software interrupt `int 0x81` without modifying `RFLAGS.IF`.
///
/// # Safety
/// 0x81 is the kernel's voluntary-yield vector (IDT interrupt gate, DPL 0);
/// the handler saves and restores this thread's full frame, and the asm makes
/// no register or memory assumption. Callers must satisfy the boundedness
/// contract in `crate::tasks::mm_lock::reschedule_under_lock`.
#[inline(always)]
pub unsafe fn yield_now_keep_if() {
    unsafe {
        asm!("int 0x81");
    }
}

/// Self-sends the TLB shootdown interrupt vector (`int 0xFE`).
///
/// # Safety
/// 0xFE is the shootdown vector, a DPL-0 interrupt gate, and callers must be
/// at ring 0. The handler preserves the interrupted register state
/// (`x86-interrupt` prologue/epilogue) and `iretq` restores `RFLAGS`.
#[inline(always)]
pub unsafe fn raise_tlb_shootdown_ipi() {
    unsafe {
        asm!("int 0xFE");
    }
}

/// Switches `RSP` to `stack_ptr`, runs `finish_switch` and `fz_tail_check`,
/// pops all 15 GPRs, balances `swapgs` if returning to ring 3, and executes
/// `iretq`.
///
/// # Safety
/// `stack_ptr` must point to a valid `CpuContext` + `iretq` frame matching
/// AGENTS.md §4 on a live kernel stack. Never returns.
#[unsafe(naked)]
pub unsafe extern "C" fn switch_to_stack_and_iretq(stack_ptr: u64) -> ! {
    core::arch::naked_asm!(
        "mov rsp, rdi",
        // finish_switch handoff (see timer/yield naked handlers): rsp is
        // on the target stack; enqueue any stashed prev here.
        "mov rbx, rsp",
        "and rbx, 15",
        "sub rsp, rbx",
        "call finish_switch",
        "add rsp, rbx",
        // Last-chance frame check (diag: fz_tail_check reports; non-diag:
        // empty). rdi = the CpuContext about to be popped; all GPRs are
        // restored from it below, so clobbering them here is free. rbx is
        // callee-saved, so it survives the call for the realignment.
        "mov rdi, rsp",
        "mov rbx, rsp",
        "and rbx, 15",
        "sub rsp, rbx",
        "call fz_tail_check",
        "add rsp, rbx",
        "pop rax",
        "pop rbx",
        "pop rcx",
        "pop rdx",
        "pop rsi",
        "pop rdi",
        "pop rbp",
        "pop r8",
        "pop r9",
        "pop r10",
        "pop r11",
        "pop r12",
        "pop r13",
        "pop r14",
        "pop r15",
        // Check if we are returning to User mode
        "test qword ptr [rsp + 8], 3",
        "jz 1f",
        "swapgs",
        "1:",
        "iretq",
    );
}

/// Naked LAPIC timer interrupt stub (vector 0x20). Saves all 15 GPRs in the
/// AGENTS.md §4 layout, calls `crate::time::timer_rust_handler`, switches to
/// the returned stack, runs `finish_switch`/`fz_tail_check`, restores GPRs,
/// balances `swapgs`, and returns via `iretq`.
#[unsafe(naked)]
pub extern "C" fn timer_interrupt_handler() {
    core::arch::naked_asm!(
        "cld", // DF=0 kernel invariant (see SFMASK note)
        // On entry, stack looks like:
        // RSP+0: RIP
        // RSP+8: CS
        // ...
        // We need to check if CS is User mode (CS & 3 == 3).
        "test qword ptr [rsp + 8], 3",
        "jz 1f",
        "swapgs",
        "1:",
        "push r15",
        "push r14",
        "push r13",
        "push r12",
        "push r11",
        "push r10",
        "push r9",
        "push r8",
        "push rbp",
        "push rdi",
        "push rsi",
        "push rdx",
        "push rcx",
        "push rbx",
        "push rax",
        "mov rdi, rsp",
        "call timer_rust_handler",
        "mov rsp, rax",
        // finish_switch handoff: rsp is now on next's stack and this
        // CPU never touches prev's stack again; enqueue prev here
        // (alignment trampoline: rbx is callee-saved scratch, all
        // other regs are next's to be popped below).
        "mov rbx, rsp",
        "and rbx, 15",
        "sub rsp, rbx",
        "call finish_switch",
        "add rsp, rbx",
        // Last-chance frame check (diag: fz_tail_check reports; empty
        // otherwise). rdi = the CpuContext about to be popped, checked
        // after every funnel and every mutation. All GPRs are restored
        // from the frame below, so clobbering them here is free; rbx is
        // callee-saved across the call.
        "mov rdi, rsp",
        "mov rbx, rsp",
        "and rbx, 15",
        "sub rsp, rbx",
        "call fz_tail_check",
        "add rsp, rbx",
        "pop rax",
        "pop rbx",
        "pop rcx",
        "pop rdx",
        "pop rsi",
        "pop rdi",
        "pop rbp",
        "pop r8",
        "pop r9",
        "pop r10",
        "pop r11",
        "pop r12",
        "pop r13",
        "pop r14",
        "pop r15",
        // Check if we are returning to User mode
        "test qword ptr [rsp + 8], 3",
        "jz 1f",
        "swapgs",
        "1:",
        "iretq",
    );
}

/// Naked voluntary software-yield interrupt stub (vector 0x81). Same frame
/// layout and handoff as [`timer_interrupt_handler`], dispatching to
/// `crate::time::yield_rust_handler`.
#[unsafe(naked)]
pub extern "C" fn yield_interrupt_handler() {
    core::arch::naked_asm!(
        "cld", // DF=0 kernel invariant (see SFMASK note)
        "test qword ptr [rsp + 8], 3",
        "jz 1f",
        "swapgs",
        "1:",
        "push r15",
        "push r14",
        "push r13",
        "push r12",
        "push r11",
        "push r10",
        "push r9",
        "push r8",
        "push rbp",
        "push rdi",
        "push rsi",
        "push rdx",
        "push rcx",
        "push rbx",
        "push rax",
        "mov rdi, rsp",
        "call yield_rust_handler",
        "mov rsp, rax",
        // finish_switch handoff (see timer handler).
        "mov rbx, rsp",
        "and rbx, 15",
        "sub rsp, rbx",
        "call finish_switch",
        "add rsp, rbx",
        // Last-chance frame check (diag: fz_tail_check reports; empty
        // otherwise). rdi = the CpuContext about to be popped, checked
        // after every funnel and every mutation. All GPRs are restored
        // from the frame below, so clobbering them here is free; rbx is
        // callee-saved across the call.
        "mov rdi, rsp",
        "mov rbx, rsp",
        "and rbx, 15",
        "sub rsp, rbx",
        "call fz_tail_check",
        "add rsp, rbx",
        "pop rax",
        "pop rbx",
        "pop rcx",
        "pop rdx",
        "pop rsi",
        "pop rdi",
        "pop rbp",
        "pop r8",
        "pop r9",
        "pop r10",
        "pop r11",
        "pop r12",
        "pop r13",
        "pop r14",
        "pop r15",
        // Check if we are returning to User mode
        "test qword ptr [rsp + 8], 3",
        "jz 1f",
        "swapgs",
        "1:",
        "iretq",
    );
}

/// Cooperative callee-saved context switch between two `CpuContext` snapshots.
///
/// Saves SysV callee-saved registers (`rbx`, `rbp`, `r12`–`r15`), `cs`, `ss`,
/// `rflags`, the caller's `rsp`, and the return address (`rip`) into `prev`,
/// then restores the corresponding fields from `next` and jumps to `next.rip`.
/// Does not replace the preemptive `switch_to_stack_and_iretq` path used by
/// the timer/yield interrupt handlers.
///
/// # Safety
/// - `prev` must be a valid, writable pointer to a `CpuContext`.
/// - `next` must be a valid, readable pointer to a `CpuContext` prepared by
///   `cooperative_ctx_switch` or `Arch::ctx_init` with a live kernel stack.
#[unsafe(naked)]
pub unsafe extern "C" fn cooperative_ctx_switch(
    prev: *mut crate::tasks::CpuContext,
    next: *const crate::tasks::CpuContext,
) {
    core::arch::naked_asm!(
        // Save callee-saved GPRs into `prev` (rdi). Offsets match #[repr(C)]
        // CpuContext (pinned via const offset_of! asserts in arch/x86_64/seam.rs).
        "mov [rdi + 0x08], rbx",
        "mov [rdi + 0x30], rbp",
        "mov [rdi + 0x58], r12",
        "mov [rdi + 0x60], r13",
        "mov [rdi + 0x68], r14",
        "mov [rdi + 0x70], r15",
        // Save return address (rip), rflags, caller rsp, cs, ss.
        "mov rax, [rsp]",
        "mov [rdi + 0x78], rax",
        "pushfq",
        "pop rax",
        "mov [rdi + 0x88], rax",
        "lea rax, [rsp + 8]",
        "mov [rdi + 0x90], rax",
        "mov ax, cs",
        "movzx rax, ax",
        "mov [rdi + 0x80], rax",
        "mov ax, ss",
        "movzx rax, ax",
        "mov [rdi + 0x98], rax",
        // Restore callee-saved GPRs, rflags, rsp, and jump to rip from `next` (rsi).
        "mov rbx, [rsi + 0x08]",
        "mov rbp, [rsi + 0x30]",
        "mov r12, [rsi + 0x58]",
        "mov r13, [rsi + 0x60]",
        "mov r14, [rsi + 0x68]",
        "mov r15, [rsi + 0x70]",
        "mov rax, [rsi + 0x88]",
        "push rax",
        "popfq",
        "mov rsp, [rsi + 0x90]",
        "jmp qword ptr [rsi + 0x78]",
    );
}
