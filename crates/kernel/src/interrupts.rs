use alloc::collections::VecDeque;
use shared::boot::boot_info::HHDM_BASE;

use crate::{
    arch::{
        sync::{lazy::Lazy, spinlock::SpinLock},
        x86_64::{
            cpu::{cli, sti},
            gdt,
            idt::{Idt, InterruptStackFrame},
            io::{inb, outb},
            pic::PICS,
            tss,
        },
    },
    drivers::keyboard::Keyboard,
    memory::{
        FRAME_ALLOCATOR,
        space::cow_write_fault,
    },
    println,
};

#[inline]
pub fn interrupts_enabled() -> bool {
    let rflags: u64;
    unsafe {
        // pushfq pushes the RFLAGS register to the stack,
        // pop pulls it into our variable.
        core::arch::asm!(
            "pushfq",
            "pop {}",
            out(reg) rflags,
            options(nomem, preserves_flags)
        );
    }
    // Check if bit 9 is set (0x200)
    (rflags & (1 << 9)) != 0
}

#[inline]
pub fn disable_interrupts() {
    cli();
}

#[inline]
pub fn enable_interrupts() {
    sti();
}

pub static STDIN_BUFFER: Lazy<SpinLock<VecDeque<u8>>> =
    Lazy::new(|| SpinLock::new(VecDeque::new()));

pub const PIC_1_OFFSET: u8 = 32;
pub const TIMER_INTERRUPT_ID: u8 = PIC_1_OFFSET;
pub const KEYBOARD_INTERRUPT_ID: u8 = PIC_1_OFFSET + 1;
pub const COM1_INTERRUPT_ID: u8 = PIC_1_OFFSET + 4;
pub const MOUSE_INTERRUPT_ID: u8 = PIC_1_OFFSET + 12;
pub const XHCI_INTERRUPT_ID: u8 = 0x40;
pub const YIELD_INTERRUPT_ID: u8 = 0x81;
pub const TLB_SHOOTDOWN_IPI_ID: u8 = 0xFE;
pub const NET_RX_INTERRUPT_ID: u8 = 0x60;
/// Virtio-blk INTx (IOAPIC-routed, mirrors virtio-net): free vector --
/// 0x40 xhci, 0x50..=0x57 linuxkpi pool, 0x60 net, 0x81 yield,
/// 0xFE shootdown, PIC 0x20..=0x2F are taken; 0x61 was unused.
pub const BLK_INTERRUPT_ID: u8 = 0x61;

pub static IDT: Lazy<Idt> = Lazy::new(|| {
    let mut idt = Idt::new();
    let cs = gdt::KERNEL_CODE_SELECTOR;

    idt.entries[3].set_user_handler(breakpoint_handler as *const () as u64, cs);
    idt.entries[6].set_handler(invalid_opcode_handler as *const () as u64, cs);
    idt.entries[13].set_handler(gpf_handler as *const () as u64, cs);
    idt.entries[14].set_handler(page_fault_handler as *const () as u64, cs);
    idt.entries[0].set_handler(divide_by_zero_handler as *const () as u64, cs);
    // NMI (vector 2): hang dump (see nmi_handler). Always installed;
    // triggered by Ctrl+Alt+F10 self-IPI, never by QEMU inject-nmi (broken).
    idt.entries[2].set_handler(nmi_handler as *const () as u64, cs);
    // NMI + machine-check run on dedicated IST stacks (Ferrite shape):
    // a wedged main stack must not mask the hang/MCE diagnostics.
    idt.entries[2].set_ist(crate::arch::x86_64::tss::NMI_IST_INDEX as u8 + 1);
    idt.entries[18].set_handler(machine_check_handler as *const () as u64, cs);
    idt.entries[18].set_ist(crate::arch::x86_64::tss::MC_IST_INDEX as u8 + 1);

    // Setup Double Fault handler to use our new safe stack
    idt.entries[8].set_handler(double_fault_handler as *const () as u64, cs);
    // This is the new line: tell the IDT to use the IST for this specific exception!
    idt.entries[8].set_ist(tss::DOUBLE_FAULT_IST_INDEX as u8 + 1); // CPU expects 1-based index (1-7)

    // Timer, keyboard, serial, and yield interrupt handlers
    idt.entries[TIMER_INTERRUPT_ID as usize]
        .set_handler(crate::time::timer_interrupt_handler as *const () as u64, cs);
    idt.entries[YIELD_INTERRUPT_ID as usize]
        .set_handler(crate::time::yield_interrupt_handler as *const () as u64, cs);
    idt.entries[KEYBOARD_INTERRUPT_ID as usize]
        .set_handler(keyboard_interrupt_handler as *const () as u64, cs);
    idt.entries[COM1_INTERRUPT_ID as usize]
        .set_handler(com1_interrupt_handler as *const () as u64, cs);
    idt.entries[MOUSE_INTERRUPT_ID as usize]
        .set_handler(mouse_interrupt_handler as *const () as u64, cs);
    idt.entries[XHCI_INTERRUPT_ID as usize]
        .set_handler(xhci_interrupt_handler as *const () as u64, cs);
    idt.entries[TLB_SHOOTDOWN_IPI_ID as usize]
        .set_handler(tlb_shootdown_handler as *const () as u64, cs);
    idt.entries[NET_RX_INTERRUPT_ID as usize]
        .set_handler(virtio_net_rx_handler as *const () as u64, cs);
    idt.entries[BLK_INTERRUPT_ID as usize]
        .set_handler(virtio_blk_handler as *const () as u64, cs);

    // LinuxKPI device vectors (pool 0x50..=0x57): generic
    // request_irq trampolines (linuxkpi/irq.rs; anchor in
    // oracle/TRANSPORT.md). Installed at IDT build time - the
    // global IDT is loaded once (AGENTS.md section 16.9).
    crate::linuxkpi::irq::install_kpi_irq_hooks(&mut idt, cs);

    idt
});

// Global thread-safe Keyboard state
pub static KEYBOARD: Lazy<SpinLock<Keyboard>> = Lazy::new(|| SpinLock::new(Keyboard::new()));

pub fn init() {
    unsafe { IDT.load() }
}

extern "x86-interrupt" fn breakpoint_handler(stack_frame: InterruptStackFrame) {
    // DF=0 kernel invariant: handler Rust may run string ops; the
    // interrupted context may carry DF=1 from compiler-rt memcpy's
    // std window. cld here; iretq restores the frame DF on return.
    unsafe { core::arch::asm!("cld", options(nostack, preserves_flags)) };
    let from_user = (stack_frame.code_segment & 3) == 3;
    if from_user {
        // x86-interrupt ABI doesn't swapgs; balance it on user-mode entry.
        unsafe { core::arch::asm!("swapgs", options(nostack, preserves_flags)) };
        crate::println!(
            "USER BREAKPOINT (INT3): rip={:#x}, cs={:#x}, rflags={:#x}, rsp={:#x}",
            stack_frame.instruction_pointer, stack_frame.code_segment, stack_frame.cpu_flags,
            stack_frame.stack_pointer
        );
        // Linux delivers SIGTRAP (5) for a user-space #BP; the default action
        // terminates the process. Exit with 128+SIGTRAP, mirroring how other
        // fatal user exceptions (GPF, PF) are handled. (Previously INT3 was a
        // DPL=0 gate, so a user INT3 raised #GP → SIGSEGV instead.)
        crate::tasks::exit_signal(5);
    }
    // Kernel-mode breakpoint is a kernel bug.
    crate::dprintln!("BREAKPOINT in kernel mode:\n{:#?}", stack_frame);
    panic!("kernel breakpoint");
}

extern "x86-interrupt" fn divide_by_zero_handler(stack_frame: InterruptStackFrame) {
    // DF=0 kernel invariant: handler Rust may run string ops; the
    // interrupted context may carry DF=1 from compiler-rt memcpy's
    // std window. cld here; iretq restores the frame DF on return.
    unsafe { core::arch::asm!("cld", options(nostack, preserves_flags)) };
    if (stack_frame.code_segment & 3) == 3 {
        unsafe { core::arch::asm!("swapgs", options(nomem, nostack)); }
        crate::println!("USER DIVIDE BY ZERO (#DE): rip={:#x}", stack_frame.instruction_pointer);
        crate::tasks::exit_signal(8);
    }
    panic!("EXCEPTION: DIVIDE BY ZERO\n{:#?}", stack_frame);
}

// ── NMI hang dump ────────────────────────────────────────────────────────────
// ponytail: hang observability (per-thread last-syscall). Trigger is
// Ctrl+Alt+F10 via input_push → lapic_self_nmi (QMP `send-key` reaches it
// even with userspace dead; QEMU 11 inject-nmi is accepted but never
// delivered, so don't rely on it). Prints every CPU current + runqueue +
// wait queues as pid/tid, current-or-parked syscall, and park reason.
// try_lock + direct COM1 port writes only: a wedged holder shows as
// <busy>, never deadlocks the dump itself (safe mid-anything, including
// mid-print — nested NMIs bail via the guard).
static IN_NMI_DUMP: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

const NMI_COM1_DATA: u16 = 0x3F8;
const NMI_COM1_LSR: u16 = 0x3FD;
const NMI_LSR_EMPTY: u8 = 0x20;

fn nmi_putc(b: u8) {
    // Bounded LSR poll: never hang the NMI on a wedged UART.
    for _ in 0..1_000_000 {
        let lsr = unsafe { inb(NMI_COM1_LSR) };
        if lsr & NMI_LSR_EMPTY != 0 {
            break;
        }
        core::hint::spin_loop();
    }
    unsafe { outb(NMI_COM1_DATA, b) };
}

struct NmiOut {
    buf: [u8; 224],
    len: usize,
}

impl NmiOut {
    const fn new() -> Self {
        Self { buf: [0; 224], len: 0 }
    }
    fn push(&mut self, b: u8) {
        if self.len >= self.buf.len() {
            self.flush();
        }
        if self.len < self.buf.len() {
            self.buf[self.len] = b;
            self.len += 1;
        }
    }
    fn flush(&mut self) {
        for i in 0..self.len {
            nmi_putc(self.buf[i]);
        }
        self.len = 0;
    }
}

impl core::fmt::Write for NmiOut {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        for b in s.bytes() {
            if b == b'\n' {
                self.push(b'\r');
            }
            self.push(b);
        }
        Ok(())
    }
}

fn nmi_emit(args: core::fmt::Arguments) {
    use core::fmt::Write;
    let mut o = NmiOut::new();
    let _ = o.write_fmt(args);
    o.flush();
}

fn nmi_block_tag(pb: &Option<crate::tasks::PendingBlock>) -> &'static str {
    match pb {
        None => "run",
        Some(crate::tasks::PendingBlock::Keyboard) => "key",
        Some(crate::tasks::PendingBlock::ChildWait) => "child",
        Some(crate::tasks::PendingBlock::VforkWait) => "vfork",
        Some(crate::tasks::PendingBlock::PipeWait) => "pipe",
        Some(crate::tasks::PendingBlock::Futex { .. }) => "futex",
        Some(crate::tasks::PendingBlock::EpollWait { .. }) => "epoll",
        Some(crate::tasks::PendingBlock::PipeWaitDeadline { .. }) => "pipedl",
        Some(crate::tasks::PendingBlock::Input { .. }) => "input",
        Some(crate::tasks::PendingBlock::Sleep { .. }) => "sleep",
        Some(crate::tasks::PendingBlock::Syncobj { .. }) => "syncobj",
        Some(crate::tasks::PendingBlock::VirtgpuFence { .. }) => "vgfence",
        Some(crate::tasks::PendingBlock::JobControl) => "jobctl",
        Some(crate::tasks::PendingBlock::IoWait { .. }) => "iowait",
        Some(crate::tasks::PendingBlock::SocketWait { .. }) => "sockwait",
    }
}

fn nmi_thread(kind: &str, idx: usize, t: &crate::tasks::ThreadHandle) {
    let g = t.lock();
    let pid = g.process.try_lock().map(|p| p.pid as i64).unwrap_or(-1);
    let user_rip = if g.stack_ptr != 0 {
        unsafe { (*(g.stack_ptr as *const crate::tasks::CpuContext)).rip }
    } else {
        0
    };
    let extra = match &g.pending_block {
        Some(crate::tasks::PendingBlock::Futex { uaddr, expected, deadline, pid: fpid, .. }) => {
            alloc::format!(" uaddr={:#x} exp={} dl={} fpid={}", uaddr, expected, deadline, fpid)
        }
        _ => alloc::string::String::new(),
    };
    nmi_emit(format_args!(
        "[nmi] {}:{} tid={} pid={} nr={} rip={:#x} blk={}{}\n",
        kind,
        idx,
        g.id,
        pid,
        g.last_syscall_nr,
        user_rip,
        nmi_block_tag(&g.pending_block),
        extra
    ));
}

fn nmi_threads<'a>(
    tag: &str,
    it: impl Iterator<Item = &'a crate::tasks::ThreadHandle>,
    total: usize,
) {
    let mut n = 0usize;
    for t in it {
        if n >= 12 {
            break;
        }
        nmi_thread(tag, n, t);
        n += 1;
    }
    if total > n {
        nmi_emit(format_args!("[nmi] {}: ...+{} more\n", tag, total - n));
    }
}

extern "x86-interrupt" fn nmi_handler(stack_frame: InterruptStackFrame) {
    // DF=0 kernel invariant: handler Rust may run string ops; the
    // interrupted context may carry DF=1 from compiler-rt memcpy's
    // std window. cld here; iretq restores the frame DF on return.
    unsafe { core::arch::asm!("cld", options(nostack, preserves_flags)) };
    use core::sync::atomic::Ordering;
    if IN_NMI_DUMP.swap(true, Ordering::SeqCst) {
        return; // nested NMI: never re-enter the dump
    }
    // x86-interrupt ABI doesn't swapgs (see page_fault_handler); balance it.
    let from_user = (stack_frame.code_segment & 3) == 3;
    if from_user {
        unsafe { core::arch::asm!("swapgs", options(nostack, preserves_flags)) };
    }
    nmi_emit(format_args!("[nmi] task dump\n"));
    // CPU currents.
    for (k, slot) in crate::smp::CPUS.iter().enumerate() {
        match slot.try_lock() {
            Some(g) => match g.as_ref().and_then(|c| c.current.as_ref()) {
                Some(t) => nmi_thread("cpu", k, t),
                None => nmi_emit(format_args!("[nmi] cpu{}: idle\n", k)),
            },
            None => nmi_emit(format_args!("[nmi] cpu{}: <busy>\n", k)),
        }
    }
    // Runqueue (CFS heap, arbitrary order — diagnostic only).
    match crate::tasks::SCHEDULER.try_lock() {
        Some(q) => nmi_threads("run", q.iter_threads(), q.len()),
        None => nmi_emit(format_args!("[nmi] run: <busy>\n")),
    }
    // Wait queues.
    match crate::tasks::KEYBOARD_WAIT_QUEUE.try_lock() {
        Some(q) => nmi_threads("keybd", q.iter(), q.len()),
        None => nmi_emit(format_args!("[nmi] keybd: <busy>\n")),
    }
    match crate::tasks::CHILD_WAIT_QUEUE.try_lock() {
        Some(q) => nmi_threads("child", q.iter(), q.len()),
        None => nmi_emit(format_args!("[nmi] child: <busy>\n")),
    }
    match crate::tasks::PIPE_WAIT_QUEUE.try_lock() {
        Some(q) => nmi_threads("pipe", q.iter(), q.len()),
        None => nmi_emit(format_args!("[nmi] pipe: <busy>\n")),
    }
    match crate::tasks::FUTEX_WAIT_QUEUE.try_lock() {
        Some(q) => nmi_threads("futex", q.iter(), q.len()),
        None => nmi_emit(format_args!("[nmi] futex: <busy>\n")),
    }
    match crate::tasks::INPUT_WAIT_QUEUE.try_lock() {
        Some(q) => nmi_threads("input", q.iter(), q.len()),
        None => nmi_emit(format_args!("[nmi] input: <busy>\n")),
    }
    if from_user {
        unsafe { core::arch::asm!("swapgs", options(nostack, preserves_flags)) };
    }
    IN_NMI_DUMP.store(false, Ordering::SeqCst);
}

/// Virtio-net RX interrupt (level-triggered INTx via IOAPIC): reading
/// the ISR config byte acks the device; the actual RX harvest happens
/// in the idle-loop service (net::poll), never in IRQ context.
extern "x86-interrupt" fn virtio_net_rx_handler(stack_frame: InterruptStackFrame) {
    // DF=0 kernel invariant: handler Rust may run string ops; the
    // interrupted context may carry DF=1 from compiler-rt memcpy's
    // std window. cld here; iretq restores the frame DF on return.
    unsafe { core::arch::asm!("cld", options(nostack, preserves_flags)) };
    let from_user = (stack_frame.code_segment & 3) == 3;
    if from_user {
        unsafe { core::arch::asm!("swapgs", options(nostack, preserves_flags)) };
    }
    let isr_base = crate::net::NET_ISR_BASE.load(core::sync::atomic::Ordering::Relaxed);
    if isr_base != 0 {
        // SAFETY: isr_base is the device's ISR config BAR mapping set at
        // probe time; reading it clears the device interrupt.
        let _isr = unsafe { core::ptr::read_volatile(isr_base as *const u8) };
    }
    crate::net::NET_RX_DIRTY.store(true, core::sync::atomic::Ordering::Relaxed);
    crate::arch::x86_64::apic::lapic_eoi();
    if from_user {
        unsafe { core::arch::asm!("swapgs", options(nostack, preserves_flags)) };
    }
}

/// Virtio-blk INTx completion (level-triggered via IOAPIC, vector
/// 0x61): reading the ISR config byte acks the device. The parked
/// `io()` thread holds `BLK_DEV` while sleeping, so the completion
/// check is the lock-free atomic peek in blk.rs (never `BLK_DEV`),
/// and only a peeked head-0 completion calls wake_io_waiters -- a
/// shared-GSI interrupt from another device falls through silently.
/// Direct wake in IRQ context follows the keyboard-handler precedent
/// (SCHEDULER-taking wakes there); the COM1 deferred-wake discipline
/// would need an idle-service hook outside this change's files.
/// No PIC notify: this vector is IOAPIC-delivered only, mirroring
/// virtio_net_rx_handler above.
extern "x86-interrupt" fn virtio_blk_handler(stack_frame: InterruptStackFrame) {
    // DF=0 kernel invariant: handler Rust may run string ops; the
    // interrupted context may carry DF=1 from compiler-rt memcpy's
    // std window. cld here; iretq restores the frame DF on return.
    unsafe { core::arch::asm!("cld", options(nostack, preserves_flags)) };
    let from_user = (stack_frame.code_segment & 3) == 3;
    if from_user {
        unsafe { core::arch::asm!("swapgs", options(nostack, preserves_flags)) };
    }
    let isr_base = crate::drivers::virtio::blk::BLK_ISR_BASE.load(core::sync::atomic::Ordering::Relaxed);
    if isr_base != 0 {
        // SAFETY: isr_base is the device's ISR config BAR mapping set at
        // probe time; reading it clears the device interrupt.
        let _isr = unsafe { core::ptr::read_volatile(isr_base as *const u8) };
    }
    if crate::drivers::virtio::blk::blk_completion_peek() {
        crate::tasks::wake_io_waiters(crate::drivers::virtio::blk::BLK_IOWAIT_KEY);
    }
    crate::arch::x86_64::apic::lapic_eoi();
    if from_user {
        unsafe { core::arch::asm!("swapgs", options(nostack, preserves_flags)) };
    }
}

// ── TLB shootdown IPI handler ──────────────────────────────────────────────
// Handles cross-core TLB invalidation IPIs sent by `flush_tlb_page` /
// `flush_tlb_all_cores` in smp.rs. Can fire from user mode, so swapgs must
// be balanced on entry/exit (AGENTS.md §4b).
extern "x86-interrupt" fn tlb_shootdown_handler(stack_frame: InterruptStackFrame) {
    // DF=0 kernel invariant: handler Rust may run string ops; the
    // interrupted context may carry DF=1 from compiler-rt memcpy's
    // std window. cld here; iretq restores the frame DF on return.
    unsafe { core::arch::asm!("cld", options(nostack, preserves_flags)) };
    let from_user = (stack_frame.code_segment & 3) == 3;
    if from_user {
        unsafe { core::arch::asm!("swapgs", options(nostack, preserves_flags)) };
    }

    let addr = crate::smp::TLB_SHOOTDOWN_ADDR.load(core::sync::atomic::Ordering::Relaxed);
    let flush_all =
        crate::smp::TLB_SHOOTDOWN_ALL.load(core::sync::atomic::Ordering::Relaxed);
    // Ferrite-style lazy flush: only act if this CPU runs the target Mm
    // (SD_PML4 == 0 is the legacy all-CPU flush). Either way we ack below.
    let pml4 = crate::smp::TLB_SD_PML4.load(core::sync::atomic::Ordering::Relaxed);
    let pcid = crate::smp::TLB_SD_PCID.load(core::sync::atomic::Ordering::Relaxed);
    let tgen = crate::smp::TLB_SD_GEN.load(core::sync::atomic::Ordering::Relaxed);
    let send = crate::smp::TLB_SD_END.load(core::sync::atomic::Ordering::Relaxed);
    crate::smp::with_cpu_state(|st| {
        if pml4 == 0 || st.active_mm_cr3 == pml4 {
            let cur = crate::arch::x86_64::cpu::read_cr3().0;
            let flush_reload = flush_all || send <= addr || (send - addr) > 32 * 4096;
            if flush_reload {
                // SAFETY: reloading the current (masked) CR3 phys flushes
                // all non-global entries for the current PCID context.
                unsafe {
                    crate::arch::x86_64::cpu::write_cr3(shared::memory::address::PhysAddr(cur));
                }
            } else {
                let mut a = addr;
                while a < send {
                    // SAFETY: invlpg on a user address is always valid.
                    unsafe {
                        core::arch::asm!("invlpg [{}]", in(reg) a, options(nostack, preserves_flags));
                    }
                    a += 4096;
                }
            }
            if pcid != 0 {
                st.pcid_gen[(pcid as usize) & 63] =
                    ((pcid as u64) << 48) | (tgen & 0x0000_ffff_ffff_ffff);
            }
        }
    });

    crate::arch::x86_64::apic::lapic_eoi();
    crate::smp::TLB_SHOOTDOWN_ACKS.fetch_add(1, core::sync::atomic::Ordering::Release);
    // Sticky per-CPU ack bit (see TLB_SHOOTDOWN_ACK_BITS): completion
    // is counted from bits, so resends never wipe a slow target's ack.
    crate::smp::TLB_SHOOTDOWN_ACK_BITS.fetch_or(
        1u64 << (crate::smp::current_cpu_id() as usize),
        core::sync::atomic::Ordering::Release,
    );

    if from_user {
        unsafe { core::arch::asm!("swapgs", options(nostack, preserves_flags)) };
    }
}

// Note: Page faults push an extra 'error_code' to the stack.
static PF_IDX: [core::sync::atomic::AtomicUsize; 8] = [const { core::sync::atomic::AtomicUsize::new(0) }; 8];
static PF_REC: [[[core::sync::atomic::AtomicU64; 4]; 4]; 8] =
    [const { [const { [const { core::sync::atomic::AtomicU64::new(0) }; 4] }; 4] }; 8];

extern "x86-interrupt" fn page_fault_handler(mut stack_frame: InterruptStackFrame, error_code: u64) {
    // DF=0 kernel invariant (see FMASK note in syscalls/mod.rs): a
    // fault taken inside compiler-rt memcpy's std window reaches
    // this Rust handler with DF=1; string ops below must not run
    // backward. The interrupted context's DF is preserved in its
    // saved rflags slot and restored by iretq on return.
    unsafe { core::arch::asm!("cld", options(nostack, preserves_flags)) };
    // ponytail: x86-interrupt ABI doesn't swapgs; we must do it ourselves on
    // user-mode entry/exit, else KERNEL_GS_BASE gets clobbered on the next syscall.
    let from_user = (stack_frame.code_segment & 3) == 3;
    if from_user {
        unsafe { core::arch::asm!("swapgs", options(nostack, preserves_flags)) };
    }
    // prof: zero-cost no-op unless --features prof.
    let _prof_span = crate::prof::span(crate::prof::P::PageFault);

    let cr2: u64;
    unsafe {
        core::arch::asm!("mov {}, cr2", out(reg) cr2, options(nomem, nostack, preserves_flags));
    }
    let pf_cpu = (crate::smp::current_cpu_id() as usize).min(7);
    let pf_slot = PF_IDX[pf_cpu].fetch_add(1, core::sync::atomic::Ordering::Relaxed) & 3;
    PF_REC[pf_cpu][pf_slot][0].store(cr2, core::sync::atomic::Ordering::Relaxed);
    PF_REC[pf_cpu][pf_slot][1].store(stack_frame.instruction_pointer, core::sync::atomic::Ordering::Relaxed);
    PF_REC[pf_cpu][pf_slot][2].store(error_code, core::sync::atomic::Ordering::Relaxed);
    PF_REC[pf_cpu][pf_slot][3].store(stack_frame.stack_pointer, core::sync::atomic::Ordering::Relaxed);
    // ponytail: no per-fault trace (22K+ debugcon writes/boot); unresolvable faults dump below.

    // TEMP-DIAG (framealloc reentry witness): a *kernel* fault while
    // this CPU holds FRAME_ALLOCATOR is the same-CPU reentry class
    // (demand dispatch below re-acquires it and spins forever,
    // presenting as a peer CPU's RAW SPIN DEADLOCK with a Running
    // holder). Log loudly once per boot so a recurrence names it.
    if !from_user && crate::memory::FRAME_ALLOCATOR.is_locked_by_current_cpu() {
        static N: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
        if N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 8 {
            crate::dprintln!(
                "[pf-frame-reentry] cpu={} cr2={:#x} rip={:#x} err={:#x}",
                pf_cpu, cr2, stack_frame.instruction_pointer, error_code
            );
        }
    }
    // Capture the faulting process ONCE for the whole handling
    // (Ferrite Mm::fault shape): helpers re-resolving it via the
    // per-CPU stash can observe a different process if this handler
    // is preempted while waiting on the mm lock (the wait enables
    // interrupts), which previously misrouted file faults to the
    // anonymous zero-page path.
    let fault_proc = crate::tasks::fault_capture_proc();
    let fault_mm = crate::tasks::fault_mm_arc();
    let mut file_failed = false;

    // Uaccess nofault fixup FIRST (Ferrite shape): a kernel fault
    // inside a nofault copy stub must never invoke demand paging
    // (callers may hold mm/PT locks). Redirect RIP to the fixup
    // stub, which returns the fault flag to the wrapper.
    if !from_user {
        if let Some(fix) = crate::memory::uaccess::fixup_nofault(stack_frame.instruction_pointer) {
            stack_frame.instruction_pointer = fix;
            return;
        }
    }

    // Check for Not Present (bit 0 is 0)
    if (error_code & 1) == 0 {
        let is_write = (error_code & (1 << 1)) != 0;
        // COW clear-window sentinel: cow_write_fault's copy branch
        // clears PRESENT (addr+COW kept) before its TLB flush, then
        // installs the private copy. A sibling fault in that window
        // must NOT take demand dispatch below (it would install the
        // canonical cache/zero frame over the sentinel and fail the
        // breaker -- spurious SIGSEGV, observed [cowfail] loser).
        // Route writes to cow_write_fault (its copy branch handles
        // the sentinel); reads retry until the install lands
        // (bounded: the breaker holds mm-read across the window, so
        // teardown cannot strand the sentinel).
        // Copy-form sentinel (globdat-loss residual): a breaker that
        // entered via the FILE_CACHE copy branch clears only
        // PRESENT, keeping the cache addr + FILE_CACHE bit and no
        // COW bit (space.rs cow_write_fault clear(PRESENT) phase).
        // The predicate below mirrors space.rs's demand-installer
        // sentinel classification (!present && (COW || (addr!=0 &&
        // !DEMAND_PAGING))), narrowed with FILE_CACHE on the
        // copy-form arm: cow_write_fault itself rejects !present
        // entries carrying neither COW nor FILE_CACHE, so those
        // are not breaker sentinels and fall through to demand
        // dispatch. Bits are the PageTableFlags constants
        // (COW=1<<9, DEMAND_PAGING=1<<10, FILE_CACHE=1<<11 in
        // shared::memory::flags), never literals. Writes route to
        // the breaker exactly like the COW form; reads do NOT
        // break COW (private-before-write reads see the cache
        // frame contents, the correct pre-write data) and take
        // the same retry-return as COW-form reads below -- the
        // instruction re-faults until the breaker installs.
        {
            use shared::memory::flags::PageTableFlags;
            let sentinel = crate::memory::space::leaf_entry_current(
                shared::memory::address::VirtAddr(cr2),
                HHDM_BASE.0,
            )
            .map_or(false, |e| {
                !e.is_present()
                    && (e.flags().contains(PageTableFlags::COW)
                        || (e.address().as_u64() != 0
                            && e.flags().contains(PageTableFlags::FILE_CACHE)
                            && !e.flags().contains(PageTableFlags::DEMAND_PAGING)))
            });
            if sentinel {
                if is_write {
                    let _pf_cow = crate::prof::span(crate::prof::P::FaultCow);
                    let outcome = crate::memory::space::cow_write_fault(cr2, HHDM_BASE.0, stack_frame.instruction_pointer);
                    drop(_pf_cow);
                    if !matches!(outcome, crate::memory::space::CowOutcome::Failed) {
                        match &fault_proc {
                            Some(p) => crate::smp::flush_tlb_page_mm(p, cr2),
                            None => crate::smp::flush_tlb_page(cr2),
                        }
                        if from_user {
                            unsafe { core::arch::asm!("swapgs", options(nostack, preserves_flags)) };
                        }
                        return;
                    }
                    // Lost the install race: fall through to demand
                    // dispatch for a fresh retry decision.
                } else {
                    if from_user {
                        unsafe { core::arch::asm!("swapgs", options(nostack, preserves_flags)) };
                    }
                    return;
                }
            }
        }
        // Lazy vmalloc (kernel-only): a not-present fault in the
        // vmalloc window on a registered range demand-installs a
        // zeroed frame. Checked before file/anon dispatch: kernel
        // VAs have no VMA, and the anon path must never install a
        // USER page over a kernel demand placeholder. Guarded
        // !from_user — a user-mode touch of the kernel window must
        // never take this path (it would still fault as protection
        // on retry, but never claim the page as user-owned work).
        if !from_user && crate::memory::vmalloc::is_vmalloc(cr2) {
            if crate::memory::vmalloc::vmalloc_fault(cr2, HHDM_BASE.0) {
                return;
            }
        }
        // Try file-backed demand paging first (mmap of a regular file).
        let _pf_file = crate::prof::span(crate::prof::P::FaultFileRead);
        let dispatch_res = crate::memory::filemmap::dispatch_demand_fault(fault_mm.as_ref(), cr2, is_write);
        drop(_pf_file);
        match dispatch_res {
            crate::memory::filemmap::DispatchRes::Handled => {
                // No cross-core flush: a not-present -> present install
                // cannot leave stale writable translations elsewhere
                // (TLBs never cache not-present entries). The COW and
                // spurious paths below DO flush (protection changes).
                if from_user {
                    unsafe { core::arch::asm!("swapgs", options(nostack, preserves_flags)) };
                }
                return;
            }
            // A file VMA was found but handling failed: do NOT fall
            // through to stack/anon paths (that zero-installed over
            // file data). Deliver SIGSEGV below.
            crate::memory::filemmap::DispatchRes::Failed => {
                file_failed = true;
            }
            crate::memory::filemmap::DispatchRes::NotFile => {}
        }
        if !file_failed {
            let _pf_anon = crate::prof::span(crate::prof::P::FaultAnon);
            let stack_ok = crate::memory::space::stack_demand_fault(fault_mm.as_ref(), cr2, HHDM_BASE.0);
            drop(_pf_anon);
            if stack_ok {
                if from_user {
                    unsafe { core::arch::asm!("swapgs", options(nostack, preserves_flags)) };
                }
                return; // Dynamically allocated new stack page
            }
            // NOTE: do not lock FRAME_ALLOCATOR here. demand_paging_fault_ext
            // acquires the mm-lock read (whose wait loop enables interrupts,
            // so the timer can preempt this CPU onto another thread); holding
            // FRAME_ALLOCATOR across that wait makes the preempting thread's
            // own FRAME_ALLOCATOR.lock() a same-CPU reentry panic. The ext
            // path locks FRAME_ALLOCATOR itself, after the mm-read.
            let _pf_anon2 = crate::prof::span(crate::prof::P::FaultAnon);
            let demand_ok = crate::memory::space::demand_paging_fault_ext(fault_mm.as_ref(), cr2, is_write, HHDM_BASE.0);
            drop(_pf_anon2);
            if demand_ok {
                if from_user {
                    unsafe { core::arch::asm!("swapgs", options(nostack, preserves_flags)) };
                }
                return; // Added the demanded page
            }
        }
    }

    // Write fault (error bit 1) to a present page? Try COW first.
    if !file_failed && (error_code & (1 << 1)) != 0 {
        let _pf_cow = crate::prof::span(crate::prof::P::FaultCow);
        let cow_outcome = cow_write_fault(cr2, HHDM_BASE.0, stack_frame.instruction_pointer);
        drop(_pf_cow);
        let cow_ok = !matches!(cow_outcome, crate::memory::space::CowOutcome::Failed);
        if cow_ok {
            match &fault_proc {
                Some(p) => crate::smp::flush_tlb_page_mm(p, cr2),
                None => crate::smp::flush_tlb_page(cr2),
            }
            if from_user {
                unsafe { core::arch::asm!("swapgs", options(nostack, preserves_flags)) };
            }
            return;
        }
    }

    // Spurious / stale TLB fault: if the page is present, writable, and user-accessible
    // in the current page table, flush the TLB entry for this address and resume.
    // On SMP systems or demand paging, another core or step may have populated/marked
    // the page writable without an immediate cross-core TLB shootdown.
    if from_user {
        let cur_phys = crate::arch::x86_64::cpu::read_cr3();
        if let Some((flags_bits, _phys)) = crate::memory::space::probe_leaf_pte(cur_phys, cr2) {
            let is_p = (flags_bits & 1) != 0;
            let is_w = (flags_bits & 2) != 0;
            let is_u = (flags_bits & 4) != 0;
            let is_write_fault = (error_code & (1 << 1)) != 0;
            if is_p && is_u && (!is_write_fault || is_w) {
                match &fault_proc {
                    Some(p) => crate::smp::flush_tlb_page_mm(p, cr2),
                    None => crate::smp::flush_tlb_page(cr2),
                }
                unsafe { core::arch::asm!("swapgs", options(nostack, preserves_flags)) };
                return;
            }
        }
    }

    // Unresolvable fault - deliver SIGSEGV to user mode
    if from_user {
        let (vmas_dump, cur_cr3, pid, sigactions, sigmask) = crate::tasks::fault_process().map(|p| {
            let proc = p.lock();
            // Try to get thread's sigmask via CPUS try_lock
            let sigmask = crate::smp::CPUS[crate::smp::current_cpu_id() as usize].try_lock()
                .and_then(|slot| slot.as_ref()?.current.as_ref().map(|t| t.lock().sigmask))
                .unwrap_or(0);
            (
                proc.mm.vmas.lock().vmas.clone(),
                proc.cr3,
                proc.pid,
                proc.sigactions,
                sigmask,
            )
        }).unwrap_or((alloc::vec::Vec::new(), shared::memory::address::PhysAddr(0), 0, [crate::arch::x86_64::abi::SigAction::default(); 32], 0));
        // For non-sh null derefs (e.g., ls), don't spam verbose VMA dump; just exit quietly
        if cr2 == 0x0 {
            let rsp = stack_frame.stack_pointer;
            let tid = crate::tasks::fault_process().map(|_| 0u64).unwrap_or(0);
            let _ = tid;
            let ret0 = if rsp >= 0x1000 && rsp < 0x7fff_ffff_f000 && (rsp & 7) == 0 {
                unsafe { *(rsp as *const u64) }
            } else {
                0
            };
            crate::println!("[NULL-DEREF] pid={} rip={:#x} rsp={:#x} [rsp]={:#x} -> SIGSEGV", pid, stack_frame.instruction_pointer, rsp, ret0);
            for (i, v) in vmas_dump.iter().enumerate() {
                crate::dprintln!("  vma{} {:#x}-{:#x} prot={} kind={:?}", i, v.start, v.end, v.prot, v.kind);
            }
            // Exec-purged sibling faulting in the dying AS dies
            // thread-only (its group leader continues as the new
            // image); a group SIGSEGV here would kill the exec.
            if crate::tasks::current_thread()
                .map_or(false, |t| t.lock().purge_killed)
            {
                crate::tasks::exit_current_thread(128 + 9);
            }
            crate::tasks::exit_signal(11);
        }
        crate::println!(
            "UNRESOLVABLE USER PAGE FAULT: pid={} cr2={:#x}, rip={:#x}, err={:b}, cr3={:#x}, sigmask={:#x}",
            pid, cr2, stack_frame.instruction_pointer, error_code, cur_cr3.0, sigmask
        );
        // TEMP-DIAG: PTE + covering-VMA state for the SIGSEGV (the
        // dprintln! dump below goes to debugcon only, lost on kill).
        if cr2 >= 0x7000_0000_0000 {
            let cpu_cr3 = crate::arch::x86_64::cpu::read_cr3();
            match crate::memory::space::probe_leaf_pte(cpu_cr3, cr2) {
                Some((fb, phys)) => crate::println!("[ffsegvdiag] pid={} cr2={:#x} pte_flags={:#x} frame={:#x}\n", pid, cr2, fb, phys),
                None => crate::println!("[ffsegvdiag] pid={} cr2={:#x} no-leaf\n", pid, cr2),
            }
            if let Some(mm) = fault_mm.as_ref() {
                let g = mm.vmas.lock();
                for v in g.vmas.iter().filter(|v| v.start <= cr2 && cr2 < v.end) {
                    crate::println!("[ffsegvdiag]  vma {:#x}-{:#x} prot={} flags={:#x}\n", v.start, v.end, v.prot, v.flags);
                }
            }
        }
        for (i, a) in sigactions.iter().enumerate() {
            if a.sa_handler != 0 && a.sa_handler != 1 {
                crate::dprintln!("  sigaction[{}] handler={:#x} restorer={:#x}", i + 1, a.sa_handler, a.sa_restorer);
            }
        }
        crate::dprintln!(
            "  FAULT err={:#x} (NP={} WR={} US={}) cr2={:#x} rip={:#x} pid={}",
            error_code,
            error_code & 1,
            (error_code >> 1) & 1,
            (error_code >> 2) & 1,
            cr2,
            stack_frame.instruction_pointer,
            pid
        );
        // Everything below reads the page tables through `cur_cr3`, which comes
        // from the *process record*, not from the CPU. Under SMP those can
        // differ (the fault may have been taken on an AP partway through a
        // dispatch), in which case every PTE, VMA and walk printed here
        // describes a different address space than the one that actually
        // faulted -- and would look perfectly healthy while explaining nothing.
        // So compare them explicitly.
        {
            let cpu_cr3 = crate::arch::x86_64::cpu::read_cr3();
            crate::dprintln!(
                "  cr3: cpu={:#x} proc={:#x} {}",
                cpu_cr3.0,
                cur_cr3.0,
                if cpu_cr3 == cur_cr3 {
                    "MATCH"
                } else {
                    "*** MISMATCH: dump below describes the WRONG address space ***"
                }
            );
        }
        // Raw PTE at cr2. The error code alone cannot distinguish "not present"
        // from "present but not writable" (bit0==1 means the latter), and the
        // two demand completely different fixes. Read the leaf and print every
        // flag bit that is set.
        if let Some((f, phys)) = crate::memory::space::probe_leaf_pte(cur_cr3, cr2) {
            crate::dprintln!(
                "  pte[{:#x}] = {:#x}  P={} W={} U={} NX={} COW={} DEMAND={} FILECACHE={} MMIO={} HUGE={} phys={:#x}",
                cr2 & !0xfff,
                f,
                f & 1 != 0,
                f & 2 != 0,
                f & 4 != 0,
                f & (1 << 63) != 0,
                f & (1 << 9) != 0,
                f & (1 << 10) != 0,
                f & (1 << 11) != 0,
                f & (1 << 52) != 0,
                f & (1 << 7) != 0,
                phys
            );
        } else {
            crate::dprintln!("  pte[{:#x}] = <no leaf: walk failed>", cr2 & !0xfff);
        }
        for v in &vmas_dump {
            if cr2 >= v.start && cr2 < v.end {
                crate::dprintln!(
                    "  covering vma: {:#x}..{:#x} prot={:#x} flags={:#x} kind={:?}  (prot bits R={} W={})",
                    v.start, v.end, v.prot, v.flags, v.kind,
                    v.prot & 1 != 0,
                    v.prot & 2 != 0
                );
            }
        }
        // Is cr2 a *hole punched inside* an otherwise-mapped range, or a page
        // that was never mapped at all? The neighbours decide: if cr2-4K and
        // cr2+4K both translate while cr2 does not, something unmapped exactly
        // this page after mmap. If the neighbours are missing too, the range
        // was never populated (or was unmapped wholesale).
        {
            let m = crate::memory::space::mapper_for(cur_cr3);
            for (label, a) in [
                ("cr2-8K", cr2.wrapping_sub(0x2000)),
                ("cr2-4K", cr2.wrapping_sub(0x1000)),
                ("cr2    ", cr2),
                ("cr2+4K", cr2.wrapping_add(0x1000)),
                ("cr2+8K", cr2.wrapping_add(0x2000)),
            ] {
                match m.translate(shared::memory::address::VirtAddr(a & !0xfffu64)) {
                    Some(p) => crate::dprintln!(
                        "  walk {} {:#x} -> phys {:#x}",
                        label,
                        a & !0xfffu64,
                        p.as_u64()
                    ),
                    None => crate::dprintln!("  walk {} {:#x} -> ABSENT", label, a & !0xfffu64),
                }
            }
        }
        for v in &vmas_dump {
            crate::dprintln!("  vma: {:#x}..{:#x} prot={:#x} flags={:#x} kind={:?}", v.start, v.end, v.prot, v.flags, v.kind);
        }
        let dump = |addr: u64| unsafe {
            if !crate::memory::space::user_pages_mapped(addr, 24, false) {
                crate::dprintln!("  mem[{:#x}] = <unmapped>", addr);
                return;
            }
            let mut b = [0u8; 24];
            for i in 0..24 { b[i] = *((addr + i as u64) as *const u8); }
            crate::dprintln!("  mem[{:#x}] = {:02x?}", addr, b);
        };
        dump(stack_frame.instruction_pointer & !0xfu64);
        dump(cr2 & !0xfu64);
        let base = 0x5555_5555_4000u64;
        if crate::memory::space::user_pages_mapped(base + 0x3d8fc0, 0x300, false) {
            for off in [0x3d8fd0, 0x3d9000, 0x3da6c0, 0x3da6d0] {
                crate::dprintln!("  data[{:#x}] = {:#x}", base + off, unsafe { *((base + off) as *const u64) });
            }
        }
        let usp = stack_frame.stack_pointer;
        crate::dprintln!("  user rsp={:#x}", usp);
        if crate::memory::space::user_pages_mapped(usp, 128, false) {
            unsafe {
                let mut b = [0u8; 128];
                for i in 0..128 { b[i] = *((usp + i as u64) as *const u8); }
                for (i, chunk) in b.chunks(8).enumerate() {
                    crate::dprintln!("    [{:#x}] = {:#x}", usp + (i * 8) as u64, u64::from_le_bytes(chunk.try_into().unwrap()));
                }
            }
        }
        // GPR dump from the CpuContext frame on the kernel stack (layout: rax..r15 then iret frame)
        let _kframe = crate::smp::with_cpu_state(|st| st.kernel_stack);
        // The interrupt frame is at the top of the kernel stack; walk back to find the
        // saved GPRs pushed by the PF handler's caller is unreliable — instead read the
        // iret frame via stack_frame and print what we can.
        crate::dprintln!(
            "  iret: rip={:#x} cs={:#x} rflags={:#x} rsp={:#x} ss={:#x}",
            stack_frame.instruction_pointer, stack_frame.code_segment,
            stack_frame.cpu_flags, stack_frame.stack_pointer, stack_frame.stack_segment
        );
        // exit_current_thread -> switch_to_stack_and_iretq does its own swapgs,
        // so we must NOT swapgs here. KERNEL_GS_BASE state will be left as it
        // was on entry (user's gs in KERNEL_GS_BASE, kernel's in active) — wait,
        // we already did swapgs at entry, so active=kernel gs, KERNEL=user gs.
        // switch_to_stack_and_iretq sees user CS on its own frame and swapgs's
        // again, restoring the correct state for return to user.
        // COM1 copy (one line): debugcon tail is lost on QEMU kill.
        crate::print!(
            "[ffsegv] pid={} cr2={:#x} rip={:#x} err={:#x}\n",
            crate::tasks::get_current_pid(),
            cr2,
            stack_frame.instruction_pointer,
            error_code
        );
        // Exec-purged sibling in the dying AS: thread-only death
        // (see the NULL-DEREF site above).
        if crate::tasks::current_thread()
            .map_or(false, |t| t.lock().purge_killed)
        {
            crate::tasks::exit_current_thread(128 + 9);
        }
        crate::tasks::exit_signal(11);
    }

    // Demand-variant uaccess fixup: demand handling above already
    // failed for this fault (bad user pointer). Redirect to the
    // fixup stub so the copy returns EFAULT instead of panicking.
    if !from_user {
        if let Some(fix) = crate::memory::uaccess::fixup_for(stack_frame.instruction_pointer) {
            stack_frame.instruction_pointer = fix;
            return;
        }
    }

    // Mirror the fault to debugcon (locked) so SMP-interleaved serial output
    // and post-panic resets can't hide the faulting CPU/thread/RIP. try_lock:
    // a kernel fault under CPUS-hold must not re-entry-panic here and mask
    // the fault it was meant to diagnose.
    let cpu = crate::smp::current_cpu_id();
    let diag_t = match crate::smp::CPUS[cpu as usize].try_lock() {
        Some(slot) => match slot.as_ref() {
            Some(c) => match c.current.as_ref() {
                // try_lock: a fault taken while this CPU holds the
                // thread lock (tick save path) must not reentry-panic
                // here and mask the fault being diagnosed.
                Some(t) => match t.try_lock() {
                    Some(g) => {
                        let proc = g.process.clone();
                        match proc.try_lock() {
                            Some(pg) => Some((g.id, pg.pid, g.stack_ptr)),
                            None => Some((g.id, u64::MAX, g.stack_ptr)),
                        }
                    }
                    None => Some((u64::MAX, u64::MAX, u64::MAX)),
                },
                None => None,
            },
            None => None,
        },
        None => Some((u64::MAX, u64::MAX, u64::MAX)),
    };
    // TEMP-DIAG: GS slots at fault time (handler entered from kernel CS=8
    // does not swapgs, so active = the faulting base).
    // SAFETY: MSR reads are side-effect-free.
    let (fault_gsact, fault_gskgs) = unsafe {
        (
            crate::arch::x86_64::msr::rdmsr(crate::arch::x86_64::msr::IA32_GS_BASE),
            crate::arch::x86_64::msr::rdmsr(crate::arch::x86_64::msr::IA32_KERNEL_GS_BASE),
        )
    };
    let expect_state = crate::smp::with_cpu_state(|st| st as *mut _ as u64);
    crate::dprintln!(
        "PF-DIAG cpu={} thr={:?} cr2={:#x} err={:b} rip={:#x} cs={:#x} rsp={:#x} gsact={:#x} gskgs={:#x} expect={:#x}",
        cpu, diag_t, cr2, error_code,
        stack_frame.instruction_pointer, stack_frame.code_segment,
        stack_frame.stack_pointer, fault_gsact, fault_gskgs, expect_state
    );
    // TEMP-DIAG (framezero hunt): when the fault is a kernel-mode
    // iretq to rip=0 (forged/zeroed saved frame), dump the full
    // 20-word frame at rsp-0xA0 plus the victim stack's PageMeta
    // words. Discriminates tick-saved (real GPRs) vs manufactured
    // (zeros/parent regs) frames and freed-while-live stacks.
    // Read-only, panic path only.
    if stack_frame.code_segment == 8
        && stack_frame.instruction_pointer == 0
        && stack_frame.stack_pointer >= 0xffff_8000_0000_0000 + 0xA0
    {
        // Dump 32 words from rsp-0xC0: covers BOTH alignments --
        // 20-word user frame (base rsp-0xA0, rip@+0x78) and the
        // tick-handler pop sequence (iretq lands rip at rsp-0x78
        // relative to the PF frame's stack_pointer... base is
        // rsp-0x90+0x18; the triplet pattern in the dump names it).
        let fb = stack_frame.stack_pointer - 0xC0;
        for i in 0..32u64 {
            let v = unsafe { ((fb + i * 8) as *const u64).read_volatile() };
            crate::dprintln!("  PF-FRAME [{:#x}] = {:#x}", fb + i * 8, v);
        }
        let fb = stack_frame.stack_pointer - 0xA0;
        if let Some((tid, _pid, _sp)) = diag_t {
            if tid != u64::MAX {
                if let Some(slot) = crate::smp::CPUS[cpu as usize].try_lock() {
                    // diag thread already locked above; skip re-lock
                    let _ = slot;
                }
                // Victim stack top from the fault thread handle is
                // not reachable without its lock (diag_t cloned only
                // ids); dump meta for the frame's own pages instead.
                let base_pfn = ((fb - 0xffff_8000_0000_0000) >> 12) as usize;
                for d in 0..4usize {
                    match crate::memory::frame::page_meta_diag_words(base_pfn + d) {
                        Some((st, rc, pcp, fl)) => crate::dprintln!(
                            "  PF-FRAME meta pg{} state={} rc={} in_pcp={} flags={:#x}",
                            d, st, rc, pcp, fl
                        ),
                        None => crate::dprintln!("  PF-FRAME meta pg{} <no meta>", d),
                    }
                }
            }
        }
    }
    // TEMP-DIAG call-chain dump (iret-to-garbage hunt): 16 words below the
    // pre-fault RSP hold the return-address chain naming the faulting caller.
    // Read-only, panic path only.
    {
        let base = stack_frame.stack_pointer.wrapping_sub(64);
        for i in 0..16u64 {
            let a = base + i * 8;
            let v = unsafe { (a as *const u64).read_volatile() };
            crate::dprintln!("  PF-STK [{:#x}] = {:#x}", a, v);
        }
    }
    // TEMP-DIAG ownership snapshot (iret-to-SCHEDULER hunt): list every
    // core's current thread + tid inventory of all queues. A tid appearing
    // twice (two currents, or current+queued) is double ownership.
    // try_lock only: never blocks, never deadlocks the fault path.
    for (k, slot) in crate::smp::CPUS.iter().enumerate() {
        if let Some(s) = slot.try_lock() {
            match s.as_ref() {
                Some(c) => {
                    // TEMP-DIAG TSS check: ring3 IRQs land on TSS.rsp0. If it
                    // disagrees with the installed thread's kernel_stack_top,
                    // IRQs build frames on the wrong stack (forged frames).
                    let rsp0 = c.tss.previlege_stack_table[0];
                    match c.current.as_ref() {
                        Some(t) => { let g = t.lock(); crate::dprintln!("  OWN cpu{}: tid={} sp={:#x} rsp0={:#x} kstack={:#x}",
                            k, g.id, g.stack_ptr, rsp0, g.kernel_stack_top) }
                        None => crate::dprintln!("  OWN cpu{}: idle rsp0={:#x}", k, rsp0),
                    }
                }
                None => crate::dprintln!("  OWN cpu{}: <uninit>", k),
            }
        } else {
            crate::dprintln!("  OWN cpu{}: <busy>", k);
        }
    }
    {
        use crate::tasks::{
            CHILD_WAIT_QUEUE, FUTEX_WAIT_QUEUE, INPUT_WAIT_QUEUE,
            KEYBOARD_WAIT_QUEUE, PIPE_WAIT_QUEUE, SCHEDULER,
        };
        // TEMP-DIAG duplicate-tid hunt: collect every live tid across all
        // cores and queues; any tid seen twice is double ownership.
        let mut seen: [(u64, u8); 128] = [(u64::MAX, 0); 128];
        let mut seen_n = 0usize;
        let mut note = |tid: u64, where_: u8| {
            for i in 0..seen_n {
                if seen[i].0 == tid {
                    seen[i].1 += 1;
                    if seen[i].1 == 2 {
                        crate::dprintln!("  DUP tid={} also at {}", tid, where_);
                    }
                    return;
                }
            }
            if seen_n < seen.len() {
                seen[seen_n] = (tid, 1);
                seen_n += 1;
            }
        };
        for (k, slot) in crate::smp::CPUS.iter().enumerate() {
            if let Some(s) = slot.try_lock() {
                if let Some(c) = s.as_ref().and_then(|c| c.current.as_ref()) {
                    note(c.lock().id, 10 + k as u8);
                }
            }
        }
        if let Some(g) = SCHEDULER.try_lock() {
            let v = g.to_vec();
            let mut s = alloc::string::String::new();
            
            for t in v.iter().take(10) {
                let _ = core::fmt::write(&mut s, format_args!("{} ", t.lock().id));
            }
            crate::dprintln!("  OWNQ SCHED: len={} [{}]", v.len(), s);
            for t in v.iter() {
                note(t.lock().id, 20);
            }
        } else {
            crate::dprintln!("  OWNQ SCHED: <busy>");
        }
        let mut dump = |name: &str, code: u8, q: &crate::arch::sync::spinlock::SpinLock<alloc::collections::VecDeque<crate::tasks::ThreadHandle>>| {
            if let Some(g) = q.try_lock() {
                let mut s = alloc::string::String::new();
                
                for t in g.iter().take(10) {
                    let _ = core::fmt::write(&mut s, format_args!("{} ", t.lock().id));
                }
                crate::dprintln!("  OWNQ {}: len={} [{}]", name, g.len(), s);
                for t in g.iter() {
                    note(t.lock().id, code);
                }
            } else {
                crate::dprintln!("  OWNQ {}: <busy>", name);
            }
        };
        dump("KEYBD", 21, &KEYBOARD_WAIT_QUEUE);
        dump("CHILD", 22, &CHILD_WAIT_QUEUE);
        dump("PIPE", 23, &PIPE_WAIT_QUEUE);
        dump("FUTEX", 24, &FUTEX_WAIT_QUEUE);
        dump("INPUT", 25, &INPUT_WAIT_QUEUE);
    }
    // TEMP-DIAG dispatch journal dump (iret-to-SCHEDULER hunt): what the
    // switch path was last handed on the faulting CPU. try_lock only.
    if (cpu as usize) < crate::smp::MAX_CPUS {
        if let Some(g) = crate::tasks::DISPATCH_J[cpu as usize].try_lock() {
            for (i, e) in g.iter().enumerate() {
                if e.tid != u64::MAX {
                    crate::dprintln!("  DJ[{}]: tid={} sp={:#x} rip={:#x} top={:#x} in_range={}",
                        i, e.tid, e.sp, e.rip, e.top, e.in_range as u8);
                }
            }
        } else {
            crate::dprintln!("  DJ: <busy>");
        }
    }
    if cr2 == 0 && !from_user && stack_frame.instruction_pointer == 0 {
        let stack_phys = stack_frame.stack_pointer.saturating_sub(0xffff800000000000);
        let stack_pfn = (stack_phys >> 12) as usize;
        if let Some(m) = crate::memory::frame::meta_of(stack_pfn) {
            crate::println!(
                "  [FRAMEZERO-META] pfn={:#x} state={} ref={} in_pcp={} flags={:#x}",
                stack_pfn,
                m.state.load(core::sync::atomic::Ordering::Relaxed),
                m.refcount.load(core::sync::atomic::Ordering::Relaxed),
                m.in_pcp.load(core::sync::atomic::Ordering::Relaxed),
                m.flags.load(core::sync::atomic::Ordering::Relaxed),
            );
        }
    }
    for s in 0..4 {
        let idx = (pf_slot.wrapping_sub(s)) & 3;
        crate::println!(
            "  [PF-REC cpu={} slot={}] cr2={:#x} rip={:#x} err={:#x} rsp={:#x}",
            pf_cpu,
            idx,
            PF_REC[pf_cpu][idx][0].load(core::sync::atomic::Ordering::Relaxed),
            PF_REC[pf_cpu][idx][1].load(core::sync::atomic::Ordering::Relaxed),
            PF_REC[pf_cpu][idx][2].load(core::sync::atomic::Ordering::Relaxed),
            PF_REC[pf_cpu][idx][3].load(core::sync::atomic::Ordering::Relaxed),
        );
    }
    panic!(
        "EXCEPTION: PAGE FAULT\nAccessed Address: {:#x}\nError Code: {:b}\n{:#?}",
        cr2, error_code, stack_frame
    );
}

extern "x86-interrupt" fn machine_check_handler(
    stack_frame: InterruptStackFrame,
) -> ! {
    // DF=0 kernel invariant: handler Rust may run string ops; the
    // interrupted context may carry DF=1 from compiler-rt memcpy's
    // std window. cld here; iretq restores the frame DF on return.
    unsafe { core::arch::asm!("cld", options(nostack, preserves_flags)) };
    panic!(
        "EXCEPTION: MACHINE CHECK\n{:#?}",
        stack_frame
    );
}

extern "x86-interrupt" fn double_fault_handler(
    stack_frame: crate::arch::x86_64::idt::InterruptStackFrame,
    _error_code: u64,
) -> ! {
    // DF=0 kernel invariant: handler Rust may run string ops; the
    // interrupted context may carry DF=1 from compiler-rt memcpy's
    // std window. cld here; iretq restores the frame DF on return.
    unsafe { core::arch::asm!("cld", options(nostack, preserves_flags)) };
    let cr2: u64;
    unsafe {
        core::arch::asm!("mov {}, cr2", out(reg) cr2, options(nomem, nostack, preserves_flags));
    }
    panic!(
        "EXCEPTION: DOUBLE FAULT\nCR2 = {:#x}\n{:#?}",
        cr2, stack_frame
    );
}

extern "x86-interrupt" fn keyboard_interrupt_handler(stack_frame: InterruptStackFrame) {
    // DF=0 kernel invariant: handler Rust may run string ops; the
    // interrupted context may carry DF=1 from compiler-rt memcpy's
    // std window. cld here; iretq restores the frame DF on return.
    unsafe { core::arch::asm!("cld", options(nostack, preserves_flags)) };
    let from_user = (stack_frame.code_segment & 3) == 3;
    if from_user {
        unsafe { core::arch::asm!("swapgs", options(nostack, preserves_flags)) };
    }

    let scancode: u8 = unsafe { inb(0x60) };
    crate::dprintln!("[irq1-ps2k] inb={:#02x}", scancode);
    crate::drivers::keyboard::PS2K_IRQ.fetch_add(1, core::sync::atomic::Ordering::Relaxed);

    let mut keyboard = KEYBOARD.lock();
    if let Some(character) = keyboard.process_scancode(scancode) {
        // Route through the line discipline, into the *active* VT's own input
        // queue. This replaces pushing into the single global STDIN_BUFFER:
        // with per-VT queues, VT 2 keeps its half-typed line while VT 1 is
        // displayed, and the discipline does echo, canonical editing and
        // signal characters.
        //
        // Lock order: the tty lock is a leaf here. It is taken, released, and
        // only then is SCHEDULER taken -- the producer pattern the park branch
        // in smp.rs depends on. Any signal the discipline asks for is
        // dispatched after every lock is dropped.
        let action = crate::tty::input_active(character as u8);
        let vt = crate::graphics::vt::active_vt_number();

        {
            let mut sched = crate::tasks::SCHEDULER.lock();
            let mut wait_queue = crate::tasks::KEYBOARD_WAIT_QUEUE.lock();
            while let Some(t) = wait_queue.pop_front() {
                // Claim-gated wake (see tasks::wait::wake_pipe_waiters):
                // only enqueue if still parked (pending_block Some).
                let claimed = {
                    let mut g = t.lock();
                    let c = g.pending_block.is_some();
                    if c {
                        g.pending_block = None;
                    }
                    c
                };
                if claimed {
                    sched.enqueue_with_boost(t, 4);
                }
            }
            drop(wait_queue);
            drop(sched);
            crate::tasks::wake_pipe_waiters();
        }
        // All locks are dropped; only now may a signal reach PROCESS_TABLE.
        crate::tty::dispatch(action, vt);
    }

    unsafe {
        PICS.lock().notify_end_of_interrupt(KEYBOARD_INTERRUPT_ID);
    }
    crate::arch::x86_64::apic::lapic_eoi();

    if from_user {
        unsafe { core::arch::asm!("swapgs", options(nostack, preserves_flags)) };
    }
}

extern "x86-interrupt" fn mouse_interrupt_handler(stack_frame: InterruptStackFrame) {
    // DF=0 kernel invariant: handler Rust may run string ops; the
    // interrupted context may carry DF=1 from compiler-rt memcpy's
    // std window. cld here; iretq restores the frame DF on return.
    unsafe { core::arch::asm!("cld", options(nostack, preserves_flags)) };
    let from_user = (stack_frame.code_segment & 3) == 3;
    if from_user {
        unsafe { core::arch::asm!("swapgs", options(nostack, preserves_flags)) };
    }

    let _got_packet = crate::drivers::ps2_mouse::handle_irq();

    unsafe {
        PICS.lock().notify_end_of_interrupt(MOUSE_INTERRUPT_ID);
    }
    crate::arch::x86_64::apic::lapic_eoi();

    if from_user {
        unsafe { core::arch::asm!("swapgs", options(nostack, preserves_flags)) };
    }
}

extern "x86-interrupt" fn xhci_interrupt_handler(stack_frame: InterruptStackFrame) {
    // DF=0 kernel invariant: handler Rust may run string ops; the
    // interrupted context may carry DF=1 from compiler-rt memcpy's
    // std window. cld here; iretq restores the frame DF on return.
    unsafe { core::arch::asm!("cld", options(nostack, preserves_flags)) };
    let from_user = (stack_frame.code_segment & 3) == 3;
    if from_user {
        unsafe { core::arch::asm!("swapgs", options(nostack, preserves_flags)) };
    }

    crate::drivers::usb::xhci::handle_interrupt();

    crate::arch::x86_64::apic::lapic_eoi();

    if from_user {
        unsafe { core::arch::asm!("swapgs", options(nostack, preserves_flags)) };
    }
}

/// Deferred COM1 wake/dispatch (keyboard idle-service pattern):
/// the IRQ handler only drains the UART FIFO into the line
/// discipline and flags this; `service_com1_wakeups` (idle loop,
/// process context, no locks held) runs the SCHEDULER-acquiring
/// wakes and signal dispatches. Holding SCHEDULER in the handler
/// across prints/drain loops caused the SPIN DEADLOCK class
/// (handler holder vs idle-loop/wake-path SCHEDULER waiters).
pub static COM1_WAKE_DIRTY: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
static COM1_ACTIONS: SpinLock<VecDeque<crate::tty::Action>> =
    SpinLock::new(VecDeque::new());

/// Idle-service half of the COM1 IRQ (see COM1_WAKE_DIRTY).
pub fn service_com1_wakeups() {
    if !COM1_WAKE_DIRTY.swap(false, core::sync::atomic::Ordering::AcqRel) {
        return;
    }
    crate::tasks::wake_keyboard_waiters();
    crate::tasks::wake_pipe_waiters();
    let actions: VecDeque<crate::tty::Action> =
        core::mem::take(&mut *COM1_ACTIONS.lock());
    for a in actions {
        crate::tty::dispatch(a, 1);
    }
}

extern "x86-interrupt" fn com1_interrupt_handler(stack_frame: InterruptStackFrame) {
    // DF=0 kernel invariant: handler Rust may run string ops; the
    // interrupted context may carry DF=1 from compiler-rt memcpy's
    // std window. cld here; iretq restores the frame DF on return.
    unsafe { core::arch::asm!("cld", options(nostack, preserves_flags)) };
    let from_user = (stack_frame.code_segment & 3) == 3;
    if from_user {
        unsafe { core::arch::asm!("swapgs", options(nostack, preserves_flags)) };
    }

    // Drain the UART FIFO into the line discipline only. No
    // SCHEDULER, no wake drains, no signal dispatch in IRQ context
    // (see COM1_WAKE_DIRTY): input_byte returns the requested
    // Action instead of performing it precisely so the signalling
    // (PROCESS_TABLE+SCHEDULER via sys_kill_pgrp) can defer to the
    // idle service above.
    while (unsafe { inb(0x3F8 + 5) } & 1) != 0 {
        let mut byte: u8 = unsafe { inb(0x3F8) };
        if byte == b'\r' {
            byte = b'\n';
        }

        // Through the line discipline like the keyboard, so serial input
        // behaves identically (echo, canonical editing, ^C). COM1 is VT 1 on
        // this configuration -- the serial console is the first virtual
        // terminal, matching the kernel console's own numbering.
        let action = crate::tty::input_byte(1, byte);
        if action != crate::tty::Action::None {
            COM1_ACTIONS.lock().push_back(action);
        }
        COM1_WAKE_DIRTY.store(true, core::sync::atomic::Ordering::Release);
    }

    unsafe {
        PICS.lock().notify_end_of_interrupt(COM1_INTERRUPT_ID);
    }
    crate::arch::x86_64::apic::lapic_eoi();

    if from_user {
        unsafe { core::arch::asm!("swapgs", options(nostack, preserves_flags)) };
    }
}

extern "x86-interrupt" fn gpf_handler(
    stack_frame: crate::arch::x86_64::idt::InterruptStackFrame,
    error_code: u64,
) {
    // DF=0 kernel invariant: handler Rust may run string ops; the
    // interrupted context may carry DF=1 from compiler-rt memcpy's
    // std window. cld here; iretq restores the frame DF on return.
    unsafe { core::arch::asm!("cld", options(nostack, preserves_flags)) };
    let from_user = (stack_frame.code_segment & 3) == 3;
    if from_user {
        unsafe { core::arch::asm!("swapgs", options(nostack, preserves_flags)) };
        let mut code_bytes = [0u8; 16];
        let rip = stack_frame.instruction_pointer;
        for i in 0..16 {
            code_bytes[i] = unsafe { core::ptr::read_volatile((rip + i as u64) as *const u8) };
        }
        let cpu = crate::smp::current_cpu_id();
        let pid = match crate::smp::CPUS[cpu as usize].try_lock() {
            Some(slot) => match slot.as_ref().and_then(|c| c.current.as_ref()) {
                Some(t) => {
                    let proc = t.lock().process.clone();
                    proc.lock().pid
                }
                None => 0,
            },
            None => 0,
        };
        crate::println!(
            "USER GPF [pid {}]: rip={:#x}, cs={:#x}, rflags={:#x}, rsp={:#x}, ss={:#x}, err={:#x}, bytes={:02x?}",
            pid, stack_frame.instruction_pointer, stack_frame.code_segment, stack_frame.cpu_flags,
            stack_frame.stack_pointer, stack_frame.stack_segment, error_code, code_bytes
        );
        // Exec-purged sibling: thread-only death (see PF handler).
        if crate::tasks::current_thread()
            .map_or(false, |t| t.lock().purge_killed)
        {
            crate::tasks::exit_current_thread(128 + 9);
        }
        crate::tasks::exit_signal(11);
    }
    // ponytail: never current_thread() here — CPUS[cpu] may already be held
    // (e.g. GPF inside timer_tick_on_core); that re-entry-panics and masks
    // the real fault. try_lock degrades to pid=0 instead of dying.
    let cpu = crate::smp::current_cpu_id();
    let pid = match crate::smp::CPUS[cpu as usize].try_lock() {
        Some(slot) => {
            let pid_opt = match slot.as_ref() {
                Some(c) => match c.current.as_ref() {
                    Some(t) => { let proc = t.lock().process.clone(); Some(proc.lock().pid) }
                    None => None,
                },
                None => None,
            };
            pid_opt.unwrap_or(0)
        }
        None => 0,
    };
    let cr3 = crate::arch::x86_64::cpu::read_cr3();
    crate::dprintln!(
        "EXCEPTION: GENERAL PROTECTION FAULT cpu={} pid={} cr3={:#x}\nError Code: {:#x}\n{:#?}",
        cpu, pid, cr3.0, error_code, stack_frame
    );
    panic!("GPF halted");
}

extern "x86-interrupt" fn invalid_opcode_handler(
    stack_frame: crate::arch::x86_64::idt::InterruptStackFrame,
) {
    // DF=0 kernel invariant: handler Rust may run string ops; the
    // interrupted context may carry DF=1 from compiler-rt memcpy's
    // std window. cld here; iretq restores the frame DF on return.
    unsafe { core::arch::asm!("cld", options(nostack, preserves_flags)) };
    let from_user = (stack_frame.code_segment & 3) == 3;
    if from_user {
        unsafe { core::arch::asm!("swapgs", options(nostack, preserves_flags)) };
        let pid = crate::smp::CPUS[crate::smp::current_cpu_id() as usize]
            .try_lock()
            .and_then(|slot| {
                slot.as_ref()
                    .and_then(|c| c.current.as_ref())
                    .map(|t| { let proc = t.lock().process.clone(); proc.try_lock().map(|p| p.pid).unwrap_or(0) })
            })
            .unwrap_or(0);
        crate::println!(
            "[INVALID-OPCODE] user pid={} rip={:#x} -> SIGILL",
            pid,
            stack_frame.instruction_pointer,
        );
        crate::tasks::exit_signal(4);
    } else {
        panic!("EXCEPTION: INVALID OPCODE\n{:#?}", stack_frame);
    }
}

/// Called from the PS/2 keyboard driver when Ctrl+C is pressed. Sets SIGINT
/// pending on the current thread's process so it is delivered when the thread
/// next returns to user mode.
pub fn signal_ctrl_c() {
    let t = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return,
    };
    t.lock().pending |= 1u64 << (2 - 1); // SIGINT = signal 2

    // Wake the thread if it is blocked reading the keyboard, so the signal can
    // be delivered rather than waiting indefinitely on input.
    crate::tasks::wake_keyboard_waiters();
}

pub fn signal_ctrl_c_from_isr() {
    // This ISR may be called with CPUS[cpu] already held (e.g., timer tick).
    // Must never call current_thread() here, as it would re-lock CPUS[cpu] and deadlock.
    // Instead, take the local slot without re-locking.
    let cpu_id = crate::smp::current_cpu_id() as usize;
    let slot = &crate::smp::CPUS[cpu_id];
    let mut slot_guard = slot.lock();
    if let Some(cpu_local) = slot_guard.as_mut() {
        if let Some(current) = cpu_local.current.as_mut() {
            current.lock().pending |= 1u64 << (2 - 1);
            let h = current.clone();
            drop(slot_guard);
            crate::tasks::set_current_thread(Some(h));
            let slot_guard = slot.lock();
            drop(slot_guard);
            // Wake the thread if it is blocked reading the keyboard
            crate::tasks::wake_keyboard_waiters();
        }
    }
}
