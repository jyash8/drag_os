//! CPU control-register, flag, FPU and port primitives.
//!
//! Pure instruction wrappers carved out of the kernel's `arch/x86_64/cpu.rs`
//! (ARCH SEAM tail). Everything that names a kernel symbol -- interrupt
//! entry/exit stubs, the scheduler context switch, idle/trampoline glue,
//! PS/2 keyboard setup and the `int 0x81`/`int 0xFE` vectors -- stays in the
//! kernel module, which re-exports these items so every
//! `crate::arch::x86_64::cpu::...` path is unchanged.
//!
//! AGENTS invariants at this boundary:
//! - §4/§4b/§6: `swapgs` is moved only as the bare instruction; the
//!   entry/exit pairing discipline and the context-switch frame layout stay
//!   with the kernel's handlers.
//! - §9: `read_cr3`/`write_cr3` are the same asm verbatim; the "only write
//!   CR3 when it changes" rule lives at the kernel call sites.
//! - §16.5: the CR3 helpers never dereference a `PhysAddr`; they only move it
//!   into/out of a control register.

use core::arch::asm;

use shared::memory::address::PhysAddr;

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

#[inline(always)]
pub unsafe fn out32(port: u16, value: u32) {
    unsafe {
        asm!("out dx, eax", in("dx") port, in("eax") value, options(nomem, nostack, preserves_flags));
    }
}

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
        write_cr3(PhysAddr(raw));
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
    unsafe {
        asm!("mov cr0, {}", in(reg) val, options(nostack, preserves_flags));
    }
}

pub fn read_cr4() -> u64 {
    let out: u64;
    unsafe {
        asm!("mov {}, cr4", out(reg) out, options(nomem, preserves_flags));
    }
    out
}

pub unsafe fn write_cr4(val: u64) {
    unsafe {
        asm!("mov cr4, {}", in(reg) val, options(nostack, preserves_flags));
    }
}

/// Initialize FPU, MMX, and SSE capabilities on the current CPU core.
/// Enables hardware FPU instructions, FXSAVE/FXRSTOR, and SSE exception handling.
pub unsafe fn init_fpu_sse() {
    // CR0: Set MP (bit 1), NE (bit 5), clear EM (bit 2), clear TS (bit 3)
    let mut cr0 = read_cr0();
    cr0 |= (1 << 1) | (1 << 5); // MP, NE
    cr0 &= !((1 << 2) | (1 << 3)); // Clear EM, TS
    unsafe { write_cr0(cr0) };

    // CR4: Set OSFXSR (bit 9), OSXMMEXCPT (bit 10), PGE (bit 7)
    let mut cr4 = read_cr4();
    cr4 |= (1 << 7) | (1 << 9) | (1 << 10);

    // Enable XSAVE/AVX if the CPU supports it (CPUID.1:ECX bits 26 and 28).
    // Without OSXSAVE + XCR0 configured, any VEX-encoded instruction (#UD in
    // user mode) — libatomic.so uses vmovdqa for 16-byte atomics.
    let xsave_avx = {
        let res = crate::cpuid::cpuid(1);
        let has_xsave = (res.ecx & (1 << 26)) != 0;
        let has_avx   = (res.ecx & (1 << 28)) != 0;
        has_xsave && has_avx
    };
    if xsave_avx {
        cr4 |= 1 << 18; // OSXSAVE
    }
    unsafe { write_cr4(cr4) };

    if xsave_avx {
        // XCR0: enable x87 (bit 0) | SSE (bit 1) | AVX (bit 2)
        let xcr0: u64 = 0x7;
        unsafe {
            asm!("xsetbv",
                 in("ecx") 0u32,
                 in("eax") (xcr0 as u32),
                 in("edx") ((xcr0 >> 32) as u32),
                 options(nostack));
        }
    }

    // Initialize FPU state with fninit and standard MXCSR (0x1f80)
    let mxcsr: u32 = 0x1f80; // Default mask all exceptions
    unsafe {
        asm!("fninit", options(nomem, nostack));
        asm!("ldmxcsr [{}]", in(reg) &mxcsr, options(nostack));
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

/// Reads CR3 exactly as hardware holds it, PCID tag and all (no masking).
#[inline(always)]
pub fn read_cr3_raw() -> u64 {
    let cr3: u64;
    unsafe {
        asm!("mov {}, cr3", out(reg) cr3, options(nomem, nostack, preserves_flags));
    }
    cr3
}

/// Reads the Time Stamp Counter (`RDTSC`).
#[inline(always)]
pub fn read_tsc() -> u64 {
    // SAFETY: _rdtsc is a bare register read available in ring 0.
    unsafe { core::arch::x86_64::_rdtsc() }
}

/// Reads the qword at `[rsp]` (the caller's return address when inlined at
/// function entry; diagnostic helper for spinlock holder tracking).
#[inline(always)]
pub fn read_stack_top() -> u64 {
    let val: u64;
    // SAFETY: reading the top slot of the active kernel stack is read-only
    // and never faults.
    unsafe {
        asm!("mov {}, [rsp]", out(reg) val, options(nomem, nostack, preserves_flags));
    }
    val
}

/// Reads the top 8 qwords from the active kernel stack (`[rsp .. rsp + 56]`).
/// Diagnostic helper for same-CPU spinlock reentry panics.
#[inline(always)]
pub fn read_stack_words_8() -> [u64; 8] {
    let mut stack_words = [0u64; 8];
    // SAFETY: diagnostic read of the top 64 bytes of the active kernel stack;
    // kernel stacks are always much larger than 64 bytes.
    unsafe {
        asm!(
            "mov {}, [rsp]",
            "mov {}, [rsp + 8]",
            "mov {}, [rsp + 16]",
            "mov {}, [rsp + 24]",
            "mov {}, [rsp + 32]",
            "mov {}, [rsp + 40]",
            "mov {}, [rsp + 48]",
            "mov {}, [rsp + 56]",
            out(reg) stack_words[0],
            out(reg) stack_words[1],
            out(reg) stack_words[2],
            out(reg) stack_words[3],
            out(reg) stack_words[4],
            out(reg) stack_words[5],
            out(reg) stack_words[6],
            out(reg) stack_words[7],
            options(nomem, nostack, preserves_flags)
        );
    }
    stack_words
}

/// Saves extended CPU FPU/SSE/AVX state with `XSAVE` (`EDX:EAX = 0x7`) to `addr`.
///
/// Uses `XSAVE` rather than `XSAVEOPT` because threads migrate across CPUs
/// and `fxsave_scratch`/`fxrstor_scratch` run in between. Both `XSAVE` and
/// `XRSTOR` require the requested feature bitmap in `EDX:EAX`; omitting it
/// left LLVM free to pass the heap pointer itself as the mask (so 64-byte-
/// aligned `FpuBuf` addresses skipped x87/SSE/AVX save & restore completely).
///
/// # Safety
/// `addr` must point to a valid, writable, 64-byte-aligned `FpuBuf` (1024B).
/// `XCR0 = 0x7` must already be configured by [`init_fpu_sse`] on this CPU.
#[inline(always)]
pub unsafe fn xsaveopt(addr: u64) {
    // SAFETY: Caller guarantees `addr` is a valid 64-byte-aligned XSAVE area
    // and `XCR0 = 0x7` is configured. Explicitly pass RFBM = 0x7 in EDX:EAX.
    unsafe {
        asm!(
            "xsave [{}]",
            in(reg) addr,
            in("eax") 0x7u32,
            in("edx") 0u32,
            options(nostack),
        );
    }
}

/// Restores extended CPU FPU/SSE/AVX state with `XRSTOR` (`EDX:EAX = 0x7`) from `addr`.
///
/// # Safety
/// `addr` must point to a valid, readable, 64-byte-aligned `FpuBuf` previously
/// populated by [`xsaveopt`] (or zero-initialized with valid `xstate_bv`).
/// `XCR0 = 0x7` must already be configured by [`init_fpu_sse`] on this CPU.
#[inline(always)]
pub unsafe fn xrstor(addr: u64) {
    // SAFETY: Caller guarantees `addr` is a valid 64-byte-aligned XSAVE area
    // and `XCR0 = 0x7` is configured. Explicitly pass RFBM = 0x7 in EDX:EAX.
    unsafe {
        asm!(
            "xrstor [{}]",
            in(reg) addr,
            in("eax") 0x7u32,
            in("edx") 0u32,
            options(nostack),
        );
    }
}

/// Saves legacy x87/MMX/SSE state with `FXSAVE` to `addr`.
///
/// # Safety
/// `addr` must point to a valid, writable, 16-byte-aligned 512-byte FXSAVE
/// area (`CpuState.fpu_scratch`).
#[inline(always)]
pub unsafe fn fxsave(addr: u64) {
    unsafe {
        asm!("fxsave [{}]", in(reg) addr, options(nostack));
    }
}

/// Restores legacy x87/MMX/SSE state with `FXRSTOR` from `addr`.
///
/// # Safety
/// `addr` must point to a valid, readable, 16-byte-aligned 512-byte FXSAVE
/// area previously saved by [`fxsave`].
#[inline(always)]
pub unsafe fn fxrstor(addr: u64) {
    unsafe {
        asm!("fxrstor [{}]", in(reg) addr, options(nostack));
    }
}
