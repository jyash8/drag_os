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
    // `read_flags` is pushfq/pop; bit 9 is RFLAGS.IF.
    let rflags = crate::arch::x86_64::cpu::read_flags();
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
    idt.entries[14].set_handler(crate::arch::x86_64::paging::page_fault_entry as *const () as u64, cs);
    idt.entries[0].set_handler(divide_by_zero_handler as *const () as u64, cs);
    idt.entries[1].set_handler(debug_watchpoint_handler as *const () as u64, cs);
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
    crate::arch::x86_64::cpu::cld();
    let from_user = (stack_frame.code_segment & 3) == 3;
    if from_user {
        // x86-interrupt ABI doesn't swapgs; balance it on user-mode entry.
        unsafe { crate::arch::x86_64::cpu::swapgs() };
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

/// TEMP-DIAG framezero watchpoint (#DB data breakpoint): armed by
/// the tick csum-mismatch detector on a victim saved frame's rip/cs
/// slots (DR0/DR1). Names the writer RIP, then disarms everywhere.
/// Delete after the FF frame-corruption audit.
extern "x86-interrupt" fn debug_watchpoint_handler(stack_frame: InterruptStackFrame) {
    crate::arch::x86_64::cpu::cld();
    let from_user = (stack_frame.code_segment & 3) == 3;
    if from_user {
        unsafe { crate::arch::x86_64::cpu::swapgs() };
    }
    let dr6 = crate::arch::x86_64::debug::read_dr6();
    crate::dprintln!(
        "[wp-hit] dr6={:#x} rip={:#x} cs={:#x} rsp={:#x} cpu={} tid={}",
        dr6,
        stack_frame.instruction_pointer,
        stack_frame.code_segment,
        stack_frame.stack_pointer,
        crate::smp::current_cpu_id(),
        crate::tasks::fault_tid()
    );
    crate::smp::wp_disarm();
    // SAFETY: the TEMP-DIAG watchpoint code owns this CPU's debug registers.
    unsafe {
        crate::arch::x86_64::debug::disarm_hw_breakpoints();
    }
    if from_user {
        unsafe { crate::arch::x86_64::cpu::swapgs() };
    }
}

extern "x86-interrupt" fn divide_by_zero_handler(stack_frame: InterruptStackFrame) {
    // DF=0 kernel invariant: handler Rust may run string ops; the
    // interrupted context may carry DF=1 from compiler-rt memcpy's
    // std window. cld here; iretq restores the frame DF on return.
    crate::arch::x86_64::cpu::cld();
    if (stack_frame.code_segment & 3) == 3 {
        unsafe { crate::arch::x86_64::cpu::swapgs() };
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
        Some(crate::tasks::PendingBlock::KpiMutex { .. }) => "kpimtx",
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
    crate::arch::x86_64::cpu::cld();
    use core::sync::atomic::Ordering;
    if IN_NMI_DUMP.swap(true, Ordering::SeqCst) {
        return; // nested NMI: never re-enter the dump
    }
    // x86-interrupt ABI doesn't swapgs (see page_fault_handler); balance it.
    let from_user = (stack_frame.code_segment & 3) == 3;
    if from_user {
        unsafe { crate::arch::x86_64::cpu::swapgs() };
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
    // Runqueues (per-CPU RQ trees, arbitrary order — diagnostic only).
    for cpu in 0..crate::smp::MAX_CPUS {
        match crate::sched::RQS[cpu].try_lock() {
            Some(rq) => {
                let v = rq.snapshot_handles();
                nmi_threads(&alloc::format!("rq{}", cpu), v.iter(), v.len());
            }
            None => nmi_emit(format_args!("[nmi] rq{}: <busy>\n", cpu)),
        }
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
        unsafe { crate::arch::x86_64::cpu::swapgs() };
    }
    IN_NMI_DUMP.store(false, Ordering::SeqCst);
}

/// Shared NET_RX interrupt (level-triggered INTx via IOAPIC) for
/// virtio-net and Intel PRO/1000: reading the virtio ISR config byte or
/// the e1000 ICR acks the device; the actual RX harvest happens in the
/// idle-loop service (net::poll), never in IRQ context.
extern "x86-interrupt" fn virtio_net_rx_handler(stack_frame: InterruptStackFrame) {
    // DF=0 kernel invariant: handler Rust may run string ops; the
    // interrupted context may carry DF=1 from compiler-rt memcpy's
    // std window. cld here; iretq restores the frame DF on return.
    crate::arch::x86_64::cpu::cld();
    let from_user = (stack_frame.code_segment & 3) == 3;
    if from_user {
        unsafe { crate::arch::x86_64::cpu::swapgs() };
    }
    let isr_base = crate::net::NET_ISR_BASE.load(core::sync::atomic::Ordering::Relaxed);
    if isr_base != 0 {
        // SAFETY: isr_base is the device's ISR config BAR mapping set at
        // probe time; reading it clears the device interrupt.
        let _isr = unsafe { core::ptr::read_volatile(isr_base as *const u8) };
    }
    // Intel PRO/1000 shares this vector: reading ICR deasserts its
    // level-triggered INTx. Lock-free MMIO read, safe in IRQ context;
    // no-op when the e1000 driver did not probe.
    crate::drivers::e1000::ack_irq();
    // Intel I225 shares the same vector: same lock-free ICR read ack,
    // no-op until the igc driver probes.
    crate::drivers::igc::ack_irq();
    crate::net::NET_RX_DIRTY.store(true, core::sync::atomic::Ordering::Relaxed);
    crate::arch::x86_64::apic::lapic_eoi();
    if from_user {
        unsafe { crate::arch::x86_64::cpu::swapgs() };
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
    crate::arch::x86_64::cpu::cld();
    let from_user = (stack_frame.code_segment & 3) == 3;
    if from_user {
        unsafe { crate::arch::x86_64::cpu::swapgs() };
    }
    let isr_base = crate::drivers::virtio::blk::BLK_ISR_BASE.load(core::sync::atomic::Ordering::Relaxed);
    if isr_base != 0 {
        // SAFETY: isr_base is the device's ISR config BAR mapping set at
        // probe time; reading it clears the device interrupt.
        let _isr = unsafe { core::ptr::read_volatile(isr_base as *const u8) };
    }
    let peeked = crate::drivers::virtio::blk::blk_completion_peek();
    // Drain orphaned completions before waking: an unconsumed used
    // entry keeps the level-triggered line asserted and re-fires
    // this handler forever (v103 CPU0 pin at handler entry).
    crate::drivers::virtio::blk::blk_drain_orphans();
    if peeked {
        crate::tasks::wake_io_waiters(crate::drivers::virtio::blk::BLK_IOWAIT_KEY);
    }
    crate::arch::x86_64::apic::lapic_eoi();
    if from_user {
        unsafe { crate::arch::x86_64::cpu::swapgs() };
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
    crate::arch::x86_64::cpu::cld();
    let from_user = (stack_frame.code_segment & 3) == 3;
    if from_user {
        unsafe { crate::arch::x86_64::cpu::swapgs() };
    }

    // One consistent snapshot: the payload is seqlock-published per round
    // (TLB_SD_SEQ), so addr/end/pml4/pcid/gen all belong to the same round
    // and the round id names it. Pairing one round's range with another
    // round's generation was the F2/F7 laundering.
    let sd = crate::smp::sd_read_round();
    let cpu = crate::smp::current_cpu_id() as usize;
    if let Some(sd) = sd {
        crate::smp::with_cpu_state(|st| {
            if sd.pml4 == 0 || st.active_mm_cr3 == sd.pml4 {
                let flush_reload = sd.all || sd.end <= sd.addr || (sd.end - sd.addr) > 32 * 4096;
                if flush_reload {
                    // Reload CR3 with its CURRENT PCID tag (bit 63 clear): with
                    // CR4.PCIDE a MOV to CR3 invalidates exactly the PCID in the
                    // new CR3 (SDM 4.10.4.1), which is the running context's.
                    // The former masked read_cr3() reload wrote PCID 0, flushing
                    // only that context and leaving the tagged entries live --
                    // while pcid_gen below was marked clean, so the next NOFLUSH
                    // switch to this PCID could reuse them after the frames were
                    // freed and reallocated (audit H1).
                    // SAFETY: reloads the running CR3 with its own PCID tag,
                    // which the CPU treats as a flush of that context only.
                    unsafe {
                        crate::arch::x86_64::cpu::flush_current_context();
                    }
                } else {
                    let mut a = sd.addr;
                    while a < sd.end {
                        // SAFETY: invlpg on a user address is always valid.
                        unsafe {
                            crate::arch::x86_64::paging::invlpg(a);
                        }
                        a += 4096;
                    }
                }
                // Only the round whose range was actually flushed may refresh
                // the slot, and only when no earlier targeting round is still
                // owed a flush on this CPU (TLB_SD_DIRTY): a late IPI from a
                // timed-out round must not launder the missed range into a
                // clean slot at a later generation.
                if sd.pcid != 0 && !crate::smp::sd_dirty_test(cpu, sd.pcid) {
                    // Observability (artifacts/ffsym/PCID-COUNTERS.md): the
                    // slot claims "sd.pcid clean at sd.generation". If the
                    // context just flushed is not sd.pml4, this CPU never
                    // invalidated that mm's entries (active_mm_cr3 lags the
                    // kernel-CR3 load: the F11 park window, or a late IPI
                    // against a later round: F2), so the clean mark is
                    // unearned. Relaxed counter, measurement only.
                    if crate::arch::x86_64::cpu::read_cr3().0 != sd.pml4 {
                        crate::smp::note_pcid_clean_no_flush(cpu);
                    }
                    st.pcid_gen[(sd.pcid as usize) & 63] =
                        ((sd.pcid as u64) << 48) | (sd.generation & 0x0000_ffff_ffff_ffff);
                }
            }
        });
    } else {
        // Writer died mid-publish (bounded retry): the payload cannot be
        // attributed to a round. Flushing the running context is a safe
        // superset; mark no slot clean and ack nothing (below) so the
        // initiator's timeout path flags the PCID dirty.
        // SAFETY: reload of the running CR3 with its own PCID tag.
        unsafe {
            crate::arch::x86_64::cpu::flush_current_context();
        }
    }

    crate::arch::x86_64::apic::lapic_eoi();
    crate::smp::TLB_SHOOTDOWN_ACKS.fetch_add(1, core::sync::atomic::Ordering::Release);
    if let Some(sd) = sd {
        // Round-tagged sticky ack (see TLB_SHOOTDOWN_ACK_BITS): set this CPU's
        // bit only if the word still carries the round this handler flushed.
        // A late handler from a timed-out round (payload replaced) or one whose
        // round already completed must not contribute to a later round.
        let ack_bit = 1u64 << cpu;
        let mut w = crate::smp::TLB_SHOOTDOWN_ACK_BITS
            .load(core::sync::atomic::Ordering::Acquire);
        loop {
            if (w >> 32) != (sd.round & 0xffff_ffff) {
                // Late ack (PCID-COUNTERS.md): the word is tagged for a
                // different round, so this handler serviced an older
                // payload after its round completed/timed out. Drop the
                // ack (never credit a later round) and count it.
                crate::smp::note_late_ack();
                break;
            }
            match crate::smp::TLB_SHOOTDOWN_ACK_BITS.compare_exchange_weak(
                w,
                w | ack_bit,
                core::sync::atomic::Ordering::AcqRel,
                core::sync::atomic::Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(cur) => w = cur,
            }
        }
    }

    if from_user {
        unsafe { crate::arch::x86_64::cpu::swapgs() };
    }
}

// Note: Page faults push an extra 'error_code' to the stack.
static PF_IDX: [core::sync::atomic::AtomicUsize; 8] = [const { core::sync::atomic::AtomicUsize::new(0) }; 8];
static PF_REC: [[[core::sync::atomic::AtomicU64; 4]; 4]; 8] =
    [const { [const { [const { core::sync::atomic::AtomicU64::new(0) }; 4] }; 4] }; 8];

/// TEMP-DIAG (GOAL s3): most recent page-fault record for `cpu`
/// (cr2, rip, err, rsp). Read-only, used by the FAULT-NOLOCK dump in
/// `tasks::fault_process` to name the fault that could not resolve an mm.
/// Delete with the rest of the GOAL s3 traces.
pub fn pf_recent(cpu: usize) -> (u64, u64, u64, u64) {
    if cpu >= 8 {
        return (0, 0, 0, 0);
    }
    let idx = PF_IDX[cpu].load(core::sync::atomic::Ordering::Relaxed).wrapping_sub(1) & 3;
    (
        PF_REC[cpu][idx][0].load(core::sync::atomic::Ordering::Relaxed),
        PF_REC[cpu][idx][1].load(core::sync::atomic::Ordering::Relaxed),
        PF_REC[cpu][idx][2].load(core::sync::atomic::Ordering::Relaxed),
        PF_REC[cpu][idx][3].load(core::sync::atomic::Ordering::Relaxed),
    )
}

// Fault-time source registers, captured BEFORE the handler prologue can
// clobber them. A plain `x86-interrupt` entry gives no GPR access at all, so
// the IDT points at this 5-instruction naked stub: it stores the registers
// the wild-pointer crashes are built from, then jumps into the existing
// handler with the stack exactly as the CPU left it (error code + iret
// frame). Last-writer-wins across CPUs - fine for a diagnostic.
pub static PF_CAP_RDX: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub static PF_CAP_RAX: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub static PF_CAP_RDI: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub static PF_CAP_RSI: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

// The naked page-fault entry stub moved to `arch::x86_64::paging`
// (ARCH SEAM M0); it captures the fault-time source registers above
// and jumps into `page_fault_handler`.

pub(crate) extern "x86-interrupt" fn page_fault_handler(mut stack_frame: InterruptStackFrame, error_code: u64) {
    // DF=0 kernel invariant (see FMASK note in syscalls/mod.rs): a
    // fault taken inside compiler-rt memcpy's std window reaches
    // this Rust handler with DF=1; string ops below must not run
    // backward. The interrupted context's DF is preserved in its
    // saved rflags slot and restored by iretq on return.
    crate::arch::x86_64::cpu::cld();
    // ponytail: x86-interrupt ABI doesn't swapgs; we must do it ourselves on
    // user-mode entry/exit, else KERNEL_GS_BASE gets clobbered on the next syscall.
    let from_user = (stack_frame.code_segment & 3) == 3;
    if from_user {
        unsafe { crate::arch::x86_64::cpu::swapgs() };
    }
    // prof: zero-cost no-op unless --features prof.
    let _prof_span = crate::prof::span(crate::prof::P::PageFault);

    let cr2 = crate::arch::x86_64::paging::read_cr2();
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
                        let _ = match &fault_proc {
                            Some(p) => crate::smp::flush_tlb_page_mm(p, cr2),
                            None => crate::smp::flush_tlb_page(cr2),
                        };
                        if from_user {
                            unsafe { crate::arch::x86_64::cpu::swapgs() };
                        }
                        return;
                    }
                    // Lost the install race: fall through to demand
                    // dispatch for a fresh retry decision.
                } else {
                    if from_user {
                        unsafe { crate::arch::x86_64::cpu::swapgs() };
                    }
                    return;
                }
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
                    unsafe { crate::arch::x86_64::cpu::swapgs() };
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
                    unsafe { crate::arch::x86_64::cpu::swapgs() };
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
                    unsafe { crate::arch::x86_64::cpu::swapgs() };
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
            let _ = match &fault_proc {
                Some(p) => crate::smp::flush_tlb_page_mm(p, cr2),
                None => crate::smp::flush_tlb_page(cr2),
            };
            if from_user {
                unsafe { crate::arch::x86_64::cpu::swapgs() };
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
                let _ = match &fault_proc {
                    Some(p) => crate::smp::flush_tlb_page_mm(p, cr2),
                    None => crate::smp::flush_tlb_page(cr2),
                };
                unsafe { crate::arch::x86_64::cpu::swapgs() };
                return;
            }
        }
    }

    // Unresolvable fault - deliver SIGSEGV to user mode
    if from_user {
        // TEMP-DIAG (GOAL s3): classify which user-fault path killed the
        // process. This line precedes the cr2==0 NULL-DEREF fast branch and
        // the verbose dump, so it is present for every fatal user fault.
        // Delete after the FF SIGSEGV classification.
        {
            static NU: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
            if NU.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 16 {
                // RIP's bytes are usually mapped (it is being executed), but
                // an INSTRUCTION-FETCH fault (err bit 4) is exactly the case
                // where they are not -- reading them blindly would fault in
                // the kernel. Read only bytes whose page is present+user.
                let mut code_bytes = [0u8; 16];
                for i in 0..16 {
                    let a = stack_frame.instruction_pointer + i as u64;
                    if !crate::memory::space::user_pages_mapped(a, 1, false) {
                        break;
                    }
                    code_bytes[i] = unsafe { core::ptr::read_volatile(a as *const u8) };
                }
                crate::dprintln!(
                    "[pf-user-fail] pid={} cr2={:#x} rip={:#x} cs={:#x} rsp={:#x} err={:#x} bytes={:02x?}",
                    crate::tasks::get_current_pid(),
                    cr2,
                    stack_frame.instruction_pointer,
                    stack_frame.code_segment,
                    stack_frame.stack_pointer,
                    error_code,
                    code_bytes
                );
            }
        }
        let (vmas_dump, cur_cr3, pid, sigactions, sigmask, heap_brk) = crate::tasks::fault_process().map(|p| {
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
                proc.heap_brk.0,
            )
        }).unwrap_or((alloc::vec::Vec::new(), shared::memory::address::PhysAddr(0), 0, [crate::arch::x86_64::abi::SigAction::default(); crate::tasks::NSIG_SLOTS], 0, 0));
        // For non-sh null derefs (e.g., ls), don't spam verbose VMA dump; just exit quietly
        if cr2 == 0x0 {
            let rsp = stack_frame.stack_pointer;
            let tid = crate::tasks::fault_process().map(|_| 0u64).unwrap_or(0);
            let _ = tid;
            let ret0 = if rsp >= 0x1000
                && rsp < 0x7fff_ffff_f000
                && (rsp & 7) == 0
                && crate::memory::space::user_pages_mapped(rsp, 8, false)
            {
                unsafe { *(rsp as *const u64) }
            } else {
                0
            };
            crate::println!("[NULL-DEREF] pid={} rip={:#x} rsp={:#x} [rsp]={:#x} -> SIGSEGV", pid, stack_frame.instruction_pointer, rsp, ret0);
            crate::dprintln!("[pf-path] null-deref branch pid={} rip={:#x}", pid, stack_frame.instruction_pointer);
            for (i, v) in vmas_dump.iter().enumerate() {
                // Name file-backed mappings: a bare rip in the NULL-DEREF line
                // above is otherwise unattributable (which library is it?).
                let path = match &v.kind {
                    crate::memory::vma::VmaKind::File { file, .. } => file.lock().path.clone(),
                    _ => alloc::string::String::new(),
                };
                crate::dprintln!(
                    "  vma{} {:#x}-{:#x} prot={} kind={:?} path={}",
                    i, v.start, v.end, v.prot, v.kind, path
                );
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
        // TEMP-DIAG (E4 gotdiag): bounded evidence for the libc
        // memset-IFUNC resolver crash (artifacts/firefox-crash/
        // EXPERIMENTS.md E4). cr2 < 0x10000 is the resolver's NULL
        // _rtld_global_ro base (`mov 0x1c4(%rdx),%ecx` with rdx=0). For a
        // DSO mapping containing rip, dumps the faulting leaf PTE and,
        // for libc's GOT slot 0x218e20, the value reached through the
        // PTE frame vs the DSO-cache frame of the same file page.
        // Read-only; first 8 hits per boot; every lock is try_lock.
        {
            static GOTDIAG_N: core::sync::atomic::AtomicU32 =
                core::sync::atomic::AtomicU32::new(0);
            const GOT_SLOT: u64 = 0x218e20; // libc GOT slot of _rtld_global_ro
            if cr2 < 0x10000
                && GOTDIAG_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 8
            {
                use crate::memory::vma::VmaKind;
                let rip = stack_frame.instruction_pointer;
                let cpu_cr3 = crate::arch::x86_64::cpu::read_cr3();
                // Faulting VA leaf (the NULL-base field read).
                let (fflags, ffr) = crate::memory::space::probe_leaf_pte(cpu_cr3, cr2)
                    .unwrap_or((0, 0));
                // DSO containing rip: base = start - vma_offset (offset is
                // the file offset at start; exact when the executing
                // segment has p_vaddr == p_offset, as libc's text does),
                // plus the DSO-cache id used for the slot's file page.
                let rip_vma = vmas_dump.iter().find(|v| v.start <= rip && rip < v.end);
                let mut base = 0u64;
                let mut inode = 0u64;
                let mut file_off = 0u64;
                if let Some(v) = rip_vma {
                    match &v.kind {
                        VmaKind::File { file, offset } => {
                            base = v.start.wrapping_sub(*offset);
                            inode = file.try_lock()
                                .and_then(|f| crate::fs::vfs::vnode_cache_id(&f.vnode))
                                .unwrap_or(0);
                        }
                        VmaKind::MappedFile { inode: i, offset } => {
                            base = v.start.wrapping_sub(*offset);
                            inode = *i;
                        }
                        _ => {}
                    }
                    // Refine: an ELF's header page maps file offset 0 exactly
                    // at the load base, so a same-DSO VMA with offset 0 pins
                    // it; start - offset is exact only when the rip segment
                    // has p_vaddr == p_offset.
                    for w in vmas_dump.iter() {
                        let same = match (&w.kind, &v.kind) {
                            (VmaKind::File { file: a, .. }, VmaKind::File { file: b, .. }) => alloc::sync::Arc::ptr_eq(a, b),
                            (VmaKind::MappedFile { inode: a, .. }, VmaKind::MappedFile { inode: b, .. }) => a == b,
                            _ => false,
                        };
                        if !same {
                            continue;
                        }
                        let off = match &w.kind {
                            VmaKind::File { offset, .. } | VmaKind::MappedFile { offset, .. } => *offset,
                            _ => continue,
                        };
                        if off == 0 {
                            base = w.start;
                            break;
                        }
                    }
                }
                // File page backing the runtime GOT slot: derive it from the
                // covering VMA (segment p_vaddr may differ from p_offset, so
                // the file offset is computed, never assumed).
                let slot_va = base.wrapping_add(GOT_SLOT);
                if let Some(v) = vmas_dump.iter().find(|v| v.start <= slot_va && slot_va < v.end) {
                    let voff = match &v.kind {
                        VmaKind::File { offset, .. } => *offset,
                        VmaKind::MappedFile { offset, .. } => *offset,
                        _ => 0,
                    };
                    file_off = voff.wrapping_add(slot_va - v.start);
                }
                let file_page = file_off & !0xfff;
                // GOT page through the faulting CR3.
                let (gflags, gfr) = if file_off != 0 {
                    crate::memory::space::probe_leaf_pte(cpu_cr3, slot_va & !0xfff)
                        .unwrap_or((0, 0))
                } else {
                    (0, 0)
                };
                let gfr = gfr & !0xfff;
                // SAFETY: a present GOT leaf names a real RAM frame (the
                // HHDM maps all RAM, AGENTS.md 16.5) and MMIO leaves are
                // skipped. One u64 diagnostic read.
                let slot = if (gflags & 1) != 0 && (gflags & (1 << 52)) == 0 {
                    unsafe { *((HHDM_BASE.0 + gfr + (slot_va & 0xfff)) as *const u64) }
                } else {
                    0
                };
                // The same file page as the DSO cache holds it: frame, meta,
                // dirty/shared and the cached slot value. All try_lock.
                let mut cached = false;
                let mut cfr = 0u64;
                let mut cref = 0u32;
                let mut cdirty = false;
                let mut cshared = false;
                let mut cslot = 0u64;
                if inode != 0 && file_off != 0 {
                    if let Some(cache) = crate::memory::dsocache::DSO_CACHE.try_lock() {
                        if let Some(c) = cache.get(&(inode, file_page)) {
                            cached = true;
                            cfr = c.frame.0 & !0xfff;
                            cref = crate::memory::frame::page_refcount(cfr >> 12);
                            cdirty = c.dirty;
                            cshared = c.shared;
                            // SAFETY: cache frames are live allocations
                            // covered by the HHDM (AGENTS.md 16.5).
                            cslot = unsafe {
                                *((HHDM_BASE.0 + cfr + (slot_va & 0xfff)) as *const u64)
                            };
                        }
                    }
                }
                // Direct VMA facts: the derived base above assumes
                // p_vaddr == p_offset for the executing segment; these pin
                // the DSO without that assumption.
                let (vstart, vend, voff) = match rip_vma {
                    Some(v) => (
                        v.start,
                        v.end,
                        match &v.kind {
                            VmaKind::File { offset, .. } => *offset,
                            VmaKind::MappedFile { offset, .. } => *offset,
                            _ => 0,
                        },
                    ),
                    None => (0, 0, 0),
                };
                crate::println!(
                    "[gotdiag] pid={} cr2={:#x} rip={:#x} fflags={:#x} fP={} fpriv={} ffc={} ffr={:#x} base={:#x} ino={} fp={:#x} gflags={:#x} gP={} gFC={} gCOW={} gfr={:#x} slot={:#x} ce={} cfr={:#x} cref={} cdirty={} cshared={} cslot={:#x} vstart={:#x} vend={:#x} voff={:#x}\n",
                    pid, cr2, rip, fflags,
                    (fflags & 1) != 0, (fflags & (1 << 11)) == 0, (fflags & (1 << 11)) != 0, ffr,
                    base, inode, file_page, gflags,
                    (gflags & 1) != 0, (gflags & (1 << 11)) != 0, (gflags & (1 << 9)) != 0, gfr,
                    slot, cached, cfr, cref, cdirty, cshared, cslot,
                    vstart, vend, voff
                );
            }
        }
        crate::println!(
            "UNRESOLVABLE USER PAGE FAULT: pid={} cr2={:#x}, rip={:#x}, err={:b}, cr3={:#x}, sigmask={:#x}",
            pid, cr2, stack_frame.instruction_pointer, error_code, cur_cr3.0, sigmask
        );
        // TEMP-DIAG: PTE + covering-VMA state for the SIGSEGV (the
        // dprintln! dump below goes to debugcon only, lost on kill).
        if cr2 >= 0x1000 {
            // User addresses too (mywima heap fault): a missing VMA vs a
            // present-but-bad leaf PTE distinguishes an mmap gap from a
            // paging bug. Window keeps the serial dump bounded.
            let cpu_cr3 = crate::arch::x86_64::cpu::read_cr3();
            match crate::memory::space::probe_leaf_pte(cpu_cr3, cr2) {
                Some((fb, phys)) => crate::println!("[ffsegvdiag] pid={} cr2={:#x} pte_flags={:#x} frame={:#x}\n", pid, cr2, fb, phys),
                None => crate::println!("[ffsegvdiag] pid={} cr2={:#x} no-leaf\n", pid, cr2),
            }
            // brk vs heap VMA end: equal means the shrink came from the
            // break itself (glibc's view is the truth); a brk ABOVE the VMA
            // end means the VMA list lost a live range (kernel bug).
            let heap_end = vmas_dump.iter().filter(|v| matches!(v.kind, crate::memory::vma::VmaKind::Heap)).map(|v| v.end).max().unwrap_or(0);
            crate::println!("[ffsegvdiag] brk={:#x} heap_vma_end={:#x} cr2-brk={}\n", heap_brk, heap_end, (cr2 as i64).wrapping_sub(heap_brk as i64));
            let (l4, l3, l2, nz) = crate::memory::space::probe_levels(cur_cr3, cr2);
            crate::println!("[ffsegvdiag] levels pml4={} pdpt={} pd={} pt_leaves={}\n", l4, l3, l2, nz);
            // Cross-process attribution: with ASLR disabled every process
            // shares the 0x5555... layout, so a pointer valid in ANOTHER
            // address space faults here as "never mapped". try_lock only --
            // this runs in the fault handler and must never wait.
            if let Some(table) = crate::tasks::PROCESS_TABLE.try_lock() {
                for (opid, op) in table.iter() {
                    if *opid == pid {
                        continue;
                    }
                    if let Some(op) = op.try_lock() {
                        if let Some(vg) = op.mm.vmas.try_lock() {
                            if let Some(v) = vg.vmas.iter().find(|v| v.start <= cr2 && cr2 < v.end) {
                                crate::println!(
                                    "[ffsegvdiag]  cr2 COVERED in pid={} by {:#x}-{:#x} prot={} kind={:?}\n",
                                    opid, v.start, v.end, v.prot, v.kind
                                );
                            }
                        }
                    }
                }
            }
            let lo = cr2.saturating_sub(0x10000);
            let hi = cr2.saturating_add(0x10000);
            let mut n = 0;
            for v in vmas_dump.iter().filter(|v| v.end > lo && v.start < hi) {
                if n >= 12 { break; }
                n += 1;
                crate::println!("[ffsegvdiag]  vma {:#x}-{:#x} prot={} kind={:?} flags={:#x}\n", v.start, v.end, v.prot, v.kind, v.flags);
            }
            if n == 0 {
                crate::println!("[ffsegvdiag]  no vma within 64K of cr2\n");
                // Full layout (bounded): shows whether the address ever had
                // a mapping (heap/mmap region) or is a wild pointer.
                let mut m = 0;
                for v in vmas_dump.iter() {
                    if m >= 120 {
                        break;
                    }
                    m += 1;
                    crate::println!(
                        "[ffsegvdiag]  all {:#x}-{:#x} prot={} kind={:?}\n",
                        v.start, v.end, v.prot, v.kind
                    );
                }
            }
            // Where does the faulting instruction live? Its VMA start gives
            // the load base to correlate rip with the staged ELFs on the host.
            // Also dump the instruction bytes: the addressing mode tells a
            // base+offset read (corrupted base) from an absolute constant.
            let rip = stack_frame.instruction_pointer;
            if crate::memory::space::user_pages_mapped(rip, 16, false) {
                let mut code = [0u8; 16];
                for (i, b) in code.iter_mut().enumerate() {
                    // SAFETY: user_pages_mapped above proved the 16-byte
                    // range present+user; transient diagnostic read.
                    *b = unsafe { core::ptr::read_volatile((rip as usize + i) as *const u8) };
                }
                crate::println!("[ffsegvdiag]  code@rip {:02x?}\n", code);
            {
                use core::sync::atomic::Ordering::Relaxed;
                let (crdx, crax, crdi, crsi) = (
                    PF_CAP_RDX.load(Relaxed),
                    PF_CAP_RAX.load(Relaxed),
                    PF_CAP_RDI.load(Relaxed),
                    PF_CAP_RSI.load(Relaxed),
                );
                let classify = |val: u64| -> &'static str {
                    if vmas_dump.iter().any(|v| v.start <= val && val < v.end) {
                        "in-vma"
                    } else {
                        "wild"
                    }
                };
                crate::println!(
                    "[ffsegvdiag]  gpr rdx={:#x}({}) rax={:#x}({}) rdi={:#x}({}) rsi={:#x}({})\n",
                    crdx, classify(crdx), crax, classify(crax),
                    crdi, classify(crdi), crsi, classify(crsi)
                );
            }
            }
            match vmas_dump.iter().find(|v| v.start <= rip && rip < v.end) {
                Some(v) => crate::println!(
                    "[ffsegvdiag]  rip {:#x} in vma {:#x}-{:#x} prot={} kind={:?}\n",
                    rip, v.start, v.end, v.prot, v.kind
                ),
                None => crate::println!("[ffsegvdiag]  rip {:#x} in no vma\n", rip),
            }
            for v in vmas_dump.iter().filter(|v| v.start >= 0x7000_0000_0000).take(120) {
                crate::println!(
                    "[ffsegvdiag]  lib {:#x}-{:#x} prot={} kind={:?}\n",
                    v.start, v.end, v.prot, v.kind
                );
            }
            // User stack words: return addresses into the libs, so the
            // wild-jump call chain can be symbolized offline. Each qword is
            // guarded; stop at the first unmapped page.
            let rsp = stack_frame.stack_pointer;
            for i in 0..24u64 {
                let a = rsp + i * 8;
                if !crate::memory::space::user_pages_mapped(a, 8, false) {
                    break;
                }
                // SAFETY: user_pages_mapped just checked this 8-byte range is
                // present+user in the current page tables; diagnostic read.
                let v = unsafe { core::ptr::read_volatile(a as *const u64) };
                crate::println!("[ffsegvdiag]  stk+{:#x} = {:#x}\n", i * 8, v);
            }
        }
        // Only the NSIG real slots: index i is signal i+1 (signo-1 layout);
        // the padding slot at NSIG is never a signal.
        for (i, a) in sigactions.iter().enumerate().take(crate::tasks::NSIG as usize) {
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
            KEYBOARD_WAIT_QUEUE, PIPE_WAIT_QUEUE,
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
        for k in 0..crate::smp::MAX_CPUS {
            // Scoped snapshot (AGENTS §16.12): print/note run after the RQ
            // guard drops; note() takes only the Thread lock.
            let snap = match crate::sched::RQS[k].try_lock() {
                Some(rq) => Some(rq.snapshot_handles()),
                None => None,
            };
            match snap {
                Some(v) => {
                    crate::dprintln!("  OWNQ RQ{}: len={}", k, v.len());
                    for t in v.iter() {
                        note(t.lock().id, 30 + k as u8);
                    }
                }
                None => crate::dprintln!("  OWNQ RQ{}: <busy>", k),
            }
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
    crate::arch::x86_64::cpu::cld();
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
    crate::arch::x86_64::cpu::cld();
    let cr2 = crate::arch::x86_64::paging::read_cr2();
    panic!(
        "EXCEPTION: DOUBLE FAULT\nCR2 = {:#x}\n{:#?}",
        cr2, stack_frame
    );
}

extern "x86-interrupt" fn keyboard_interrupt_handler(stack_frame: InterruptStackFrame) {
    // DF=0 kernel invariant: handler Rust may run string ops; the
    // interrupted context may carry DF=1 from compiler-rt memcpy's
    // std window. cld here; iretq restores the frame DF on return.
    crate::arch::x86_64::cpu::cld();
    let from_user = (stack_frame.code_segment & 3) == 3;
    if from_user {
        unsafe { crate::arch::x86_64::cpu::swapgs() };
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
            let _sched = crate::tasks::SCHEDULER.lock();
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
                    crate::sched::wake_to_local(&t, 4);
                }
            }
            drop(wait_queue);
            drop(_sched);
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
        unsafe { crate::arch::x86_64::cpu::swapgs() };
    }
}

extern "x86-interrupt" fn mouse_interrupt_handler(stack_frame: InterruptStackFrame) {
    // DF=0 kernel invariant: handler Rust may run string ops; the
    // interrupted context may carry DF=1 from compiler-rt memcpy's
    // std window. cld here; iretq restores the frame DF on return.
    crate::arch::x86_64::cpu::cld();
    let from_user = (stack_frame.code_segment & 3) == 3;
    if from_user {
        unsafe { crate::arch::x86_64::cpu::swapgs() };
    }

    let _got_packet = crate::drivers::ps2_mouse::handle_irq();

    unsafe {
        PICS.lock().notify_end_of_interrupt(MOUSE_INTERRUPT_ID);
    }
    crate::arch::x86_64::apic::lapic_eoi();

    if from_user {
        unsafe { crate::arch::x86_64::cpu::swapgs() };
    }
}

extern "x86-interrupt" fn xhci_interrupt_handler(stack_frame: InterruptStackFrame) {
    // DF=0 kernel invariant: handler Rust may run string ops; the
    // interrupted context may carry DF=1 from compiler-rt memcpy's
    // std window. cld here; iretq restores the frame DF on return.
    crate::arch::x86_64::cpu::cld();
    let from_user = (stack_frame.code_segment & 3) == 3;
    if from_user {
        unsafe { crate::arch::x86_64::cpu::swapgs() };
    }

    crate::drivers::usb::xhci::handle_interrupt();

    crate::arch::x86_64::apic::lapic_eoi();

    if from_user {
        unsafe { crate::arch::x86_64::cpu::swapgs() };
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
    crate::arch::x86_64::cpu::cld();
    let from_user = (stack_frame.code_segment & 3) == 3;
    if from_user {
        unsafe { crate::arch::x86_64::cpu::swapgs() };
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
        unsafe { crate::arch::x86_64::cpu::swapgs() };
    }
}

extern "x86-interrupt" fn gpf_handler(
    stack_frame: crate::arch::x86_64::idt::InterruptStackFrame,
    error_code: u64,
) {
    // DF=0 kernel invariant: handler Rust may run string ops; the
    // interrupted context may carry DF=1 from compiler-rt memcpy's
    // std window. cld here; iretq restores the frame DF on return.
    crate::arch::x86_64::cpu::cld();
    let from_user = (stack_frame.code_segment & 3) == 3;
    if from_user {
        unsafe { crate::arch::x86_64::cpu::swapgs() };
        let mut code_bytes = [0u8; 16];
        let rip = stack_frame.instruction_pointer;
        for i in 0..16 {
            code_bytes[i] = unsafe { core::ptr::read_volatile((rip + i as u64) as *const u8) };
        }
        let cpu = crate::smp::current_cpu_id();
        // TEMP-DIAG (GOAL s3): also report the VMA covering the faulting
        // rip -- a stack/anonymous VMA there means a wild branch, not a
        // legitimate code fetch. Delete after classification.
        let (pid, tid, rip_vma) = match crate::smp::CPUS[cpu as usize].try_lock() {
            Some(slot) => match slot.as_ref().and_then(|c| c.current.as_ref()) {
                Some(t) => {
                    let (tid, proc) = {
                        let g = t.lock();
                        (g.id, g.process.clone())
                    };
                    let p = proc.lock();
                    let vma = p.mm.vmas.lock().vmas.iter()
                        .find(|v| v.start <= rip && rip < v.end)
                        .map(|v| (v.start, v.end, v.kind.clone()));
                    (p.pid, tid, vma)
                }
                None => (0, 0, None),
            },
            None => (0, 0, None),
        };
        crate::println!(
            "USER GPF [pid {}]: rip={:#x}, cs={:#x}, rflags={:#x}, rsp={:#x}, ss={:#x}, err={:#x}, bytes={:02x?}",
            pid, stack_frame.instruction_pointer, stack_frame.code_segment, stack_frame.cpu_flags,
            stack_frame.stack_pointer, stack_frame.stack_segment, error_code, code_bytes
        );
        // TEMP-DIAG (GOAL s3): PTE of the faulting rip and user stack words,
        // to name the caller chain. Guarded by translation probes so a bad
        // address cannot double-fault the handler. Delete after classification.
        {
            let cr3 = crate::arch::x86_64::cpu::read_cr3();
            match crate::memory::space::probe_leaf_pte(cr3, rip) {
                Some((f, ph)) => crate::dprintln!("  gpf-rip {:#x}: pte_flags={:#x} phys={:#x}", rip & !0xfff, f, ph),
                None => crate::dprintln!("  gpf-rip {:#x}: <no leaf>", rip & !0xfff),
            }
            let usp = stack_frame.stack_pointer;
            if crate::memory::space::user_pages_mapped(usp, 128, false) {
                for i in 0..16u64 {
                    let w = unsafe { *((usp + i * 8) as *const u64) };
                    crate::dprintln!("  gpf-stk[{:#x}] = {:#x}", i * 8, w);
                }
            } else {
                crate::dprintln!("  gpf-stk {:#x}: <unmapped>", usp);
            }
        }
        // TEMP-DIAG (GOAL s3): debugcon copy (serial is lost on QEMU kill).
        // Delete after the FF SIGSEGV classification.
        {
            static NG: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
            if NG.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 16 {
                crate::dprintln!(
                    "[gpf-user] pid={} tid={} rip={:#x} cs={:#x} rsp={:#x} err={:#x} bytes={:02x?}",
                    pid, tid, stack_frame.instruction_pointer, stack_frame.code_segment,
                    stack_frame.stack_pointer, error_code, code_bytes
                );
                // TEMP-DIAG: GPRs at the last user iretq on this CPU --
                // garbage here = kernel frame corruption, sane here = the
                // wild pointer was computed in user mode.
                crate::tasks::dump_user_ret_snapshot(tid);
            }
        }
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
    crate::arch::x86_64::cpu::cld();
    let from_user = (stack_frame.code_segment & 3) == 3;
    if from_user {
        unsafe { crate::arch::x86_64::cpu::swapgs() };
        let pid = crate::smp::CPUS[crate::smp::current_cpu_id() as usize]
            .try_lock()
            .and_then(|slot| {
                slot.as_ref()
                    .and_then(|c| c.current.as_ref())
                    .map(|t| { let proc = t.lock().process.clone(); proc.try_lock().map(|p| p.pid).unwrap_or(0) })
            })
            .unwrap_or(0);
        // TEMP-DIAG: dump faulting bytes (loader-copy vs wild-jump
        // discriminator; cf. GPF handler above).
        let rip = stack_frame.instruction_pointer;
        let mut code_bytes = [0u8; 16];
        for i in 0..16 {
            code_bytes[i] = unsafe { core::ptr::read_volatile((rip + i as u64) as *const u8) };
        }
        crate::println!(
            "[INVALID-OPCODE] user pid={} rip={:#x} rsp={:#x} bytes={:02x?} -> SIGILL",
            pid,
            rip,
            stack_frame.stack_pointer,
            code_bytes,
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
    // Deliberately NO signalfd deposit here: this runs in IRQ context
    // with CPUS[cpu] held/IF masked, and `signalfd_deposit` allocates
    // and takes process/fd locks plus SCHEDULER wakes — the AGENTS.md
    // §1 COM1 deferred-wake discipline forbids that in IRQ context.
    // The tty ^C path (COM1/VT line discipline) already deposits via
    // sys_kill_pgrp -> sys_kill; only this PS/2 shortcut is exempt.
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
