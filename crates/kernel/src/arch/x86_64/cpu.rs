use core::{
    arch::asm,
    ptr::{addr_of, addr_of_mut},
};

use shared::memory::address::PhysAddr;

use crate::arch::x86_64::{
    gdt::{USER_CODE_SELECTOR, USER_DATA_SELECTOR},
    syscalls::SHELL_CTX,
};

pub static mut KERNEL_CR3: PhysAddr = PhysAddr(0);

/// Halts the CPU until the next interrupt arrives.
#[inline(always)]
pub fn hlt() {
    unsafe {
        asm!("hlt", options(nomem, nostack, preserves_flags));
    }
}

/// Disables hardware interrupts (Clears the Interrupt Flag).
#[inline(always)]
pub fn cli() {
    unsafe {
        asm!("cli", options(nomem, nostack));
    }
}

/// Enables hardware interrupts (Sets the Interrupt Flag).
#[inline(always)]
pub fn sti() {
    unsafe {
        asm!("sti", options(nomem, nostack));
    }
}

/// Executes `f` with hardware interrupts disabled, restoring the previous
/// interrupt-enable state (`RFLAGS.IF`) upon return.
#[inline]
pub fn without_interrupts<F, R>(f: F) -> R
where
    F: FnOnce() -> R,
{
    let rflags: u64;
    unsafe {
        asm!("pushfq; pop {}", out(reg) rflags, options(nomem, preserves_flags));
    }
    let was_enabled = (rflags & (1 << 9)) != 0;
    if was_enabled {
        cli();
    }
    let ret = f();
    if was_enabled {
        sti();
    }
    ret
}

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

#[inline(always)]
pub unsafe fn out32(port: u16, value: u32) {
    unsafe {
        asm!("out dx, eax", in("dx") port, in("eax") value, options(nomem, nostack, preserves_flags));
    }
}

#[inline(always)]
pub fn active_pml4_phys() -> u64 {
    let cr3: u64;
    unsafe {
        core::arch::asm!(
            "mov {}, cr3",
            out(reg) cr3,
            options(nomem, nostack, preserves_flags)
        );
    }
    // The lower 12 bits of CR3 are used for configuration flags.
    // We mask them out to get the pure, 4KB-aligned physical address.
    cr3 & 0x000F_FFFF_FFFF_F000
}

/// Reads the physical address of the active PML4 table from the CR3 register
pub fn read_cr3() -> PhysAddr {
    let cr3: u64;
    unsafe {
        asm!(
            "mov {}, cr3",
            out(reg) cr3,
            options(nomem, nostack, preserves_flags)
        );
    }
    PhysAddr::new(cr3 & 0x000F_FFFF_FFFF_F000)
}

pub unsafe fn write_cr3(addr: PhysAddr) {
    let cr3_val = addr.as_u64();

    // No need to mask lower bits, hardware ensures that
    unsafe {
        asm!(
            "mov cr3, {}",
            in(reg) cr3_val,
            options(nostack, preserves_flags)
        )
    }
}

/// Flush the CURRENT PCID context by reloading CR3 with its own tag.
/// With CR4.PCIDE a MOV to CR3 only invalidates entries of the PCID in the
/// new value (SDM 4.10.4.1); the masked `read_cr3()` drops the tag, so
/// `write_cr3(read_cr3())` would flush PCID 0 and leave the running
/// context's tagged entries live while callers assume a full flush --
/// and the shadow `pcid_gen` state then marks them clean, so a later
/// NOFLUSH switch can reactivate them over freed/reused frames.
pub unsafe fn flush_current_context() {
    let raw: u64;
    // SAFETY: plain CR3 read; the write restores the same value with the
    // no-flush bit (63) clear, which the CPU treats as a flush of the
    // running context.
    unsafe {
        asm!("mov {}, cr3", out(reg) raw, options(nomem, nostack, preserves_flags));
        write_cr3(shared::memory::address::PhysAddr(raw));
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

pub fn read_cr0() -> u64 {
    let out: u64;
    unsafe {
        asm!("mov {}, cr0", out(reg) out, options(nomem, preserves_flags));
    }
    out
}

pub unsafe fn write_cr0(val: u64) {
    asm!("mov cr0, {}", in(reg) val, options(nostack, preserves_flags));
}

pub fn read_cr4() -> u64 {
    let out: u64;
    unsafe {
        asm!("mov {}, cr4", out(reg) out, options(nomem, preserves_flags));
    }
    out
}

pub unsafe fn write_cr4(val: u64) {
    asm!("mov cr4, {}", in(reg) val, options(nostack, preserves_flags));
}

/// Initialize FPU, MMX, and SSE capabilities on the current CPU core.
/// Enables hardware FPU instructions, FXSAVE/FXRSTOR, and SSE exception handling.
pub unsafe fn init_fpu_sse() {
    // CR0: Set MP (bit 1), NE (bit 5), clear EM (bit 2), clear TS (bit 3)
    let mut cr0 = read_cr0();
    cr0 |= (1 << 1) | (1 << 5); // MP, NE
    cr0 &= !((1 << 2) | (1 << 3)); // Clear EM, TS
    write_cr0(cr0);

    // CR4: Set OSFXSR (bit 9), OSXMMEXCPT (bit 10), PGE (bit 7)
    let mut cr4 = read_cr4();
    cr4 |= (1 << 7) | (1 << 9) | (1 << 10);

    // Enable XSAVE/AVX if the CPU supports it (CPUID.1:ECX bits 26 and 28).
    // Without OSXSAVE + XCR0 configured, any VEX-encoded instruction (#UD in
    // user mode) — libatomic.so uses vmovdqa for 16-byte atomics.
    let xsave_avx = {
        let res = crate::arch::x86_64::cpuid::cpuid(1);
        let has_xsave = (res.ecx & (1 << 26)) != 0;
        let has_avx   = (res.ecx & (1 << 28)) != 0;
        has_xsave && has_avx
    };
    if xsave_avx {
        cr4 |= 1 << 18; // OSXSAVE
    }
    write_cr4(cr4);

    if xsave_avx {
        // XCR0: enable x87 (bit 0) | SSE (bit 1) | AVX (bit 2)
        let xcr0: u64 = 0x7;
        asm!("xsetbv",
             in("ecx") 0u32,
             in("eax") (xcr0 as u32),
             in("edx") ((xcr0 >> 32) as u32),
             options(nostack));
    }

    // Initialize FPU state with fninit and standard MXCSR (0x1f80)
    asm!("fninit", options(nomem, nostack));
    let mxcsr: u32 = 0x1f80; // Default mask all exceptions
    asm!("ldmxcsr [{}]", in(reg) &mxcsr, options(nostack));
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

/// Reads the current RFLAGS word (`pushfq; pop`).
#[inline(always)]
pub fn read_flags() -> u64 {
    let flags: u64;
    unsafe {
        asm!("pushfq; pop {}", out(reg) flags, options(nomem, preserves_flags));
    }
    flags
}

/// Reads the current stack pointer.
#[inline(always)]
pub fn read_rsp() -> u64 {
    let rsp: u64;
    unsafe {
        asm!("mov {}, rsp", out(reg) rsp, options(nomem, nostack));
    }
    rsp
}

/// Clears the direction flag. Handlers run Rust with DF=0 even when the
/// interrupted context carried DF=1; `iretq` restores the frame's DF.
#[inline(always)]
pub fn cld() {
    unsafe {
        asm!("cld", options(nostack, preserves_flags));
    }
}

/// Exchanges GS with KERNEL_GS_BASE (the per-CPU pointer pair).
///
/// # Safety
/// Only valid in kernel context with the user/kernel GS pair in the state
/// the entry/exit discipline expects; an unbalanced `swapgs` corrupts the
/// per-CPU pointer (AGENTS.md §4b).
#[inline(always)]
pub unsafe fn swapgs() {
    unsafe {
        asm!("swapgs", options(nostack, preserves_flags));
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

/// Reads CR3 exactly as hardware holds it, PCID tag and all (no masking).
#[inline(always)]
pub fn read_cr3_raw() -> u64 {
    let cr3: u64;
    unsafe {
        asm!("mov {}, cr3", out(reg) cr3, options(nomem, nostack, preserves_flags));
    }
    cr3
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
        "mov rcx, {yield_handler}",
        "sub rsi, rcx",
        "cmp rsi, {win}",
        "jae 1f",
        "mov rax, qword ptr [rsp]",
        "mov rcx, {timer_handler}",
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
