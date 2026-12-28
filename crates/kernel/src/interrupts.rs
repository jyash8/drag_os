use alloc::collections::VecDeque;
use shared::boot::boot_info::HHDM_BASE;

use crate::{
    arch::{
        Arch, Current,
        x86_64::{
            cpu::{cli, sti},
            gdt,
            idt::{Idt, InterruptStackFrame},
            pic::PICS,
            tss,
        },
    },
    sync::{lazy::Lazy, spinlock::SpinLock},
    drivers::keyboard::Keyboard,
    memory::space::cow_write_fault,
};

#[inline]
pub fn interrupts_enabled() -> bool {
    Current::irq_enabled()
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
/// Virtio-blk INTx preference (shared-IRQ pool): the line is only this
/// vector when no other device claimed the pool first -- a GSI has one
/// IOAPIC redirection entry, so devices sharing a GSI share a vector
/// (`ioapic::ioapic_request_shared_irq`).
pub const BLK_INTERRUPT_ID: u8 = 0x61;

// ── Shared-IRQ vector pool ───────────────────────────────────────────────────
// The contiguous vector range whose IDT entries are chain dispatchers
// (`shared_irq_dispatch`). A GSI routed through `ioapic_request_shared_irq`
// always lands on one of these, so every device on the line has a chain slot
// to register in. The pool deliberately excludes the LinuxKPI device pool
// (0x50..=0x57), the xHCI MSI-X vector (0x40), the yield/shootdown vectors
// (0x81/0xFE), the PIC range (0x20..=0x2F) and the diag shootdown vector
// (0xDF).
pub const SHARED_IRQ_VECTOR_FIRST: u8 = 0x60;
pub const SHARED_IRQ_VECTOR_COUNT: u8 = 8;
pub const SHARED_IRQ_VECTOR_LAST: u8 = SHARED_IRQ_VECTOR_FIRST + SHARED_IRQ_VECTOR_COUNT - 1;

// Pool/reservation exclusions are compile-time facts, not comments: a future
// vector move that overlapped another owner fails the build here.
const _: () = assert!(
    SHARED_IRQ_VECTOR_FIRST as u32
        >= crate::linuxkpi::irq::KPI_IRQ_VECTOR_FIRST + crate::linuxkpi::irq::KPI_IRQ_VECTOR_COUNT,
    "shared-IRQ pool overlaps the LinuxKPI device-vector pool"
);
#[cfg(feature = "diag")]
const _: () = assert!(
    V2SHOOT_DIAG_VECTOR < SHARED_IRQ_VECTOR_FIRST || V2SHOOT_DIAG_VECTOR > SHARED_IRQ_VECTOR_LAST,
    "diag shootdown vector 0xDF overlaps the shared-IRQ pool"
);
/// Diag-only hardware-IRQ vector used by the V2 in-place shootdown
/// acceptance probe (`/proc/v2shoot_diag`). Reserved outside the static
/// IDT map and the LinuxKPI vector pool (`0x50..=0x57`).
#[cfg(feature = "diag")]
pub const V2SHOOT_DIAG_VECTOR: u8 = 0xDF;

// ── IF0-WEDGE evidence: per-CPU interrupt / IPI delivery ─────────────────────
// A pending TLB-shootdown IPI (vector 0xFE) can only be *blocked* by IF=0:
// the IDT entry is an interrupt gate (idt.rs set_handler, type_attr 0x8E),
// TPR is 0 on every CPU (apic.rs init_lapic is the only writer), the SVR is
// enabled, and a fixed-delivery IPI at 0xFE outranks every in-service vector
// (nothing is higher but the 0xFF spurious vector), so it preempts nested
// handlers as soon as IF=1. Once the handler is entered it is bounded and
// lock-free (sd_read_round is retry-bounded; with_cpu_state is lock-free;
// the flush loop is <=32 pages or one CR3 reload; EOI and the ack CAS are
// atomics), so an unacked target means the IPI was never TAKEN -- not that
// the ack was lost. These counters make that distinction visible in a
// timeout dump: `sd_taken` not advancing while `sd_last_round` stays behind
// the timing-out round proves delivery was blocked, i.e. the target sat in
// an IF=0 section (or halted) for the whole wait.
//
// `last_vec`/`irqs` name the most recent IDT vector taken per CPU -- for a
// CPU that never returned, the handler it is stuck in. Relaxed: evidence
// only, they never synchronize anything.
pub static SD_IPI_TAKEN: [core::sync::atomic::AtomicU32; crate::smp::MAX_CPUS] =
    [const { core::sync::atomic::AtomicU32::new(0) }; crate::smp::MAX_CPUS];
/// Last shootdown round whose payload this CPU's 0xFE handler serviced.
pub static SD_LAST_ROUND: [core::sync::atomic::AtomicU64; crate::smp::MAX_CPUS] =
    [const { core::sync::atomic::AtomicU64::new(0) }; crate::smp::MAX_CPUS];
/// The RIP the CPU was executing when it took its last shootdown IPI:
/// if the handler returned into an IF=0 context that then wedged, this
/// names that context in the timeout dump.
pub static LAST_SD_RIP: [core::sync::atomic::AtomicU64; crate::smp::MAX_CPUS] =
    [const { core::sync::atomic::AtomicU64::new(0) }; crate::smp::MAX_CPUS];
/// Last IDT vector taken on this CPU (0 = none since boot).
pub static LAST_VECTOR: [core::sync::atomic::AtomicU8; crate::smp::MAX_CPUS] =
    [const { core::sync::atomic::AtomicU8::new(0) }; crate::smp::MAX_CPUS];
/// Interrupts taken on this CPU (pairs with LAST_VECTOR; a frozen pair on a
/// frozen-heartbeat CPU is the IF=0 witness).
pub static IRQ_COUNT: [core::sync::atomic::AtomicU64; crate::smp::MAX_CPUS] =
    [const { core::sync::atomic::AtomicU64::new(0) }; crate::smp::MAX_CPUS];

/// Record "CPU `cpu` took IDT vector `vec`". Relaxed: evidence only.
#[inline]
pub fn note_vector(cpu: usize, vec: u8) {
    if cpu < crate::smp::MAX_CPUS {
        LAST_VECTOR[cpu].store(vec, core::sync::atomic::Ordering::Relaxed);
        IRQ_COUNT[cpu].fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    }
}

/// `note_vector` for handlers that do not already know their CPU id.
/// `current_cpu_id` reads the LAPIC id (a VM exit under KVM), so this is
/// compiled only into `diag` builds. The shootdown handler records
/// unconditionally: it computes its CPU id anyway.
#[inline]
fn note_irq(vec: u8) {
    #[cfg(feature = "diag")]
    note_vector(crate::smp::current_cpu_id() as usize, vec);
    #[cfg(not(feature = "diag"))]
    let _ = vec;
}

/// Emit one line of per-CPU delivery evidence through `emit` (any sink:
/// `nmi_emit` in NMI context, `dprintln` elsewhere). See the block comment
/// above for how to read it.
pub fn ipi_evidence_lines(mut emit: impl FnMut(core::fmt::Arguments)) {
    for cpu in 0..crate::smp::MAX_CPUS {
        emit(format_args!(
            "[ipi-ev] cpu{} sd_taken={} sd_last_round={} sd_served={} last_vec={:#x} irqs={}",
            cpu,
            SD_IPI_TAKEN[cpu].load(core::sync::atomic::Ordering::Relaxed),
            SD_LAST_ROUND[cpu].load(core::sync::atomic::Ordering::Relaxed),
            crate::smp::sd_served_round(cpu),
            LAST_VECTOR[cpu].load(core::sync::atomic::Ordering::Relaxed),
            IRQ_COUNT[cpu].load(core::sync::atomic::Ordering::Relaxed),
        ));
    }
}

/// `ipi_evidence_lines` to debugcon. Call from the TLB-shootdown timeout
/// dump (smp.rs, beside `dump_shootdown_targets`) or any hang report.
pub fn dump_ipi_evidence() {
    ipi_evidence_lines(|a| crate::dprintln!("{}", a));
}

pub static IDT: Lazy<Idt> = Lazy::new(|| {
    let mut idt = Idt::new();
    let cs = gdt::KERNEL_CODE_SELECTOR;

    idt.entries[3].set_user_handler(breakpoint_handler as *const () as u64, cs);
    idt.entries[6].set_handler(invalid_opcode_handler as *const () as u64, cs);
    idt.entries[13].set_handler(gpf_entry as *const () as u64, cs);
    idt.entries[14].set_handler(crate::arch::x86_64::paging::page_fault_entry as *const () as u64, cs);
    idt.entries[0].set_handler(divide_by_zero_handler as *const () as u64, cs);
    idt.entries[1].set_handler(debug_watchpoint_handler as *const () as u64, cs);
    // #DB runs on its own IST stack: the handler's own pushes/writes can
    // never touch a saved frame it is inspecting (a hardware-watchpoint hit
    // on a live saved-frame slot otherwise resolves to the handler itself).
    // IST changes only the stack; the handler's swapgs pairing (§4b) is
    // unchanged -- `from_user` still comes from the pushed CS.
    // #DB IST reverted for bisection: single-step regressed after it landed.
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
    // Shared-IRQ pool: one chain dispatcher per vector, installed once in
    // the global IDT (AGENTS.md §16.9). Which devices run for a vector is
    // decided at dispatch time by its handler chain; drivers join the chain
    // with `register_shared_irq_handler` and never own the IDT entry.
    install_shared_irq_entries(&mut idt, cs);

    // LinuxKPI device vectors (pool 0x50..=0x57): generic
    // request_irq trampolines (linuxkpi/irq.rs; anchor in
    // oracle/TRANSPORT.md). Installed at IDT build time - the
    // global IDT is loaded once (AGENTS.md section 16.9).
    crate::linuxkpi::irq::install_kpi_irq_hooks(&mut idt, cs);

    // Diag-only V2 shootdown acceptance IRQ vector (0xDF). Assert it is
    // unallocated before installing so any future static/dynamic collision
    // fails loudly at boot.
    #[cfg(feature = "diag")]
    {
        assert!(
            !idt.entries[V2SHOOT_DIAG_VECTOR as usize].is_present(),
            "V2SHOOT_DIAG_VECTOR (0xDF) already allocated in IDT"
        );
        idt.entries[V2SHOOT_DIAG_VECTOR as usize]
            .set_handler(v2shoot_diag_irq_handler as *const () as u64, cs);
    }

    idt
});

// Global thread-safe Keyboard state
pub static KEYBOARD: Lazy<SpinLock<Keyboard>> = Lazy::new(|| SpinLock::new(Keyboard::new()));

pub fn init() {
    // Static chain members of the reserved legacy vectors are registered
    // before the IDT is loaded: the entries exist from boot, so their
    // handlers must too. Dynamic members (e.g. virtio-blk joining a shared
    // GSI) register later, before their IOAPIC pin is unmasked.
    register_shared_irq_handler(NET_RX_INTERRUPT_ID, virtio_net_irq);
    register_shared_irq_handler(BLK_INTERRUPT_ID, virtio_blk_irq);
    unsafe { IDT.load() }
}

/// Diag-only hardware-IRQ handler for `V2SHOOT_DIAG_VECTOR` (0xDF).
/// Runs the bounded IF=0 spin loop (`smp::v2shoot_diag_run_in_irq`) with
/// `ISR[0xDF]=1` and `IF=0`, modeling the hardest target context for the
/// V2 in-place 0xFE shootdown service.
#[cfg(feature = "diag")]
extern "x86-interrupt" fn v2shoot_diag_irq_handler(stack_frame: InterruptStackFrame) {
    // DF=0 kernel invariant: handler Rust may run string ops; the
    // interrupted context may carry DF=1. cld here; iretq restores DF.
    crate::arch::x86_64::cpu::cld();
    let from_user = (stack_frame.code_segment & 3) == 3;
    if from_user {
        // SAFETY: x86-interrupt ABI does not swapgs; balance GS base when
        // entered from ring 3 (AGENTS.md §4b).
        unsafe { crate::arch::x86_64::cpu::swapgs() };
    }
    note_irq(V2SHOOT_DIAG_VECTOR);
    crate::smp::v2shoot_diag_run_in_irq();
    Current::irq_eoi(V2SHOOT_DIAG_VECTOR);
    if from_user {
        // SAFETY: restores user GS base paired with the entry swapgs above.
        unsafe { crate::arch::x86_64::cpu::swapgs() };
    }
}

extern "x86-interrupt" fn breakpoint_handler(stack_frame: InterruptStackFrame) {
    // DF=0 kernel invariant: handler Rust may run string ops; the
    // interrupted context may carry DF=1 from compiler-rt memcpy's
    // std window. cld here; iretq restores the frame DF on return.
    crate::arch::x86_64::cpu::cld();
    note_irq(3);
    let from_user = (stack_frame.code_segment & 3) == 3;
    if from_user {
        // x86-interrupt ABI doesn't swapgs; balance it on user-mode entry.
        unsafe { crate::arch::x86_64::cpu::swapgs() };
        crate::println!(
            "USER BREAKPOINT (INT3): rip={:#x}, cs={:#x}, rflags={:#x}, rsp={:#x}",
            stack_frame.instruction_pointer, stack_frame.code_segment, stack_frame.cpu_flags,
            stack_frame.stack_pointer
        );
        {
            let rsp = stack_frame.stack_pointer;
            let mut shown = 0;
            let mut off = 0u64;
            while off < 2048 && shown < 40 {
                let v = unsafe { core::ptr::read_volatile((rsp + off) as *const u64) };
                if (0x5555_5555_4000..0x5555_8000_0000).contains(&v) {
                    crate::println!("[ustack] rsp+{:#x} = {:#x}", off, v);
                    shown += 1;
                }
                off += 8;
            }
        }
        // Linux delivers SIGTRAP (5) for a user-space #BP; the default action
        // terminates the process. Exit with 128+SIGTRAP, mirroring how other
        // fatal user exceptions (GPF, PF) are handled. (Previously INT3 was a
        // DPL=0 gate, so a user INT3 raised #GP → SIGSEGV instead.)
        crate::tasks::exit_signal_ctx(5, true);
    }
    // Kernel-mode breakpoint is a kernel bug.
    crate::dprintln!("BREAKPOINT in kernel mode:\n{:#?}", stack_frame);
    panic!("kernel breakpoint");
}

/// RFLAGS.TF (Intel SDM Vol 1 section 3.4.3): trap flag, single-step.
/// The ABI module does not define it; the #DB handler and the
/// `PTRACE_SINGLESTEP` arm (`syscalls/misc.rs`) must agree on the bit.
pub(crate) const X86_EFLAGS_TF: u64 = 1 << 8;
/// DR6.BS (Intel SDM Vol 3 section 18.2.1): the single-step trap raised
/// by RFLAGS.TF. Other DR6 bits name hardware breakpoint hits.
const DR6_BS: u64 = 1 << 14;

/// Clear RFLAGS.TF in the CPU-pushed interrupt frame described by
/// `stack_frame`.
///
/// `InterruptStackFrame` is a by-value argument, but the x86-interrupt ABI
/// passes it in the CPU-pushed frame slot itself: `&stack_frame` aliases the
/// saved frame at the top of this thread's kernel stack, and `cpu_flags` is
/// the saved RFLAGS word (offset 16 for both the 5-word user frame and the
/// 3-word kernel frame, AGENTS section 4). A plain field store is dead
/// across the handler's `iretq` and can be eliminated, so write it back
/// with `write_volatile` through a raw pointer.
fn clear_saved_tf(stack_frame: &InterruptStackFrame) {
    let slot = &stack_frame.cpu_flags as *const u64 as *mut u64;
    // SAFETY: `slot` names the saved RFLAGS word of the live interrupt
    // frame (see above); the volatile read-modify-write only clears TF.
    unsafe {
        slot.write_volatile(slot.read_volatile() & !X86_EFLAGS_TF);
    }
}

/// Redirect the CPU-pushed saved RIP in the interrupt frame so `iretq`
/// resumes at `rip`. Uses `write_volatile` for the same reason as
/// `clear_saved_tf` above: a plain store to the by-value argument is dead
/// to LLVM and can be eliminated.
fn set_saved_rip(stack_frame: &InterruptStackFrame, rip: u64) {
    let slot = &stack_frame.instruction_pointer as *const u64 as *mut u64;
    // SAFETY: `slot` names the saved RIP word of the live interrupt frame.
    unsafe {
        slot.write_volatile(rip);
    }
}

/// Mark `target` stopped for a ptrace stop on `sig` and wake its tracer.
///
/// The canonical stop protocol. It lives here so the #DB handler can use
/// it -- `misc` is a private module and `syscalls::misc::ptrace_stop` is
/// not nameable from this module; `ptrace_stop` delegates here so there is
/// one implementation. No locks are held on entry or exit.
pub(crate) fn ptrace_stop_process(
    target: &alloc::sync::Arc<SpinLock<crate::tasks::Process>>,
    sig: i32,
) {
    ptrace_stop_common(target, sig, true);
}

/// #DB variant of [`ptrace_stop_process`]: no synthetic trap marker.
///
/// The exception itself is the stop reason and the tracee has not crossed a
/// delivery boundary, so a queued SIGTRAP marker would still be pending
/// when the tracer resumes: `ptrace_resume` only consumes markers for
/// event stops, and the tracee would re-stop on it immediately after the
/// tracer's plain `PTRACE_CONT`. The stop state alone is what wait4
/// reports.
///
/// Returns false when the target has no tracer (detached concurrently):
/// the stop would strand the tracee with nobody to resume it, so the
/// caller should fall back to a normal SIGTRAP instead.
pub(crate) fn ptrace_stop_from_irq(
    target: &alloc::sync::Arc<SpinLock<crate::tasks::Process>>,
    sig: i32,
) -> bool {
    ptrace_stop_common(target, sig, false)
}

fn ptrace_stop_common(
    target: &alloc::sync::Arc<SpinLock<crate::tasks::Process>>,
    sig: i32,
    queue_trap: bool,
) -> bool {
    let tracer = {
        let mut p = target.lock();
        if p.tracer_pid == 0 {
            return false;
        }
        if p.status != crate::tasks::ProcessStatus::Stopped {
            p.status = crate::tasks::ProcessStatus::Stopped;
            p.stopped.store(true, core::sync::atomic::Ordering::Release);
        }
        p.stop_signal = sig;
        p.ptrace_sig = sig;
        if queue_trap {
            // Trap signals are 1..=NSIG by construction; guard the shift so
            // an out-of-range caller can never shift a u64 by 64.
            if (1..=crate::tasks::NSIG).contains(&sig) {
                p.pending |= 1u64 << (sig - 1);
            }
            p.sigqueue.retain(|i| i.signo != sig);
            let tracer_pid = p.tracer_pid;
            p.sigqueue.push_back(crate::tasks::SigInfo {
                signo: sig,
                code: crate::tasks::SI_USER,
                pid: tracer_pid,
                value: 0,
            });
        }
        p.ptrace_thread = Some(crate::tasks::current_thread().expect("ptrace_stop thread"));
        p.tracer_pid
    };
    if tracer != 0 {
        crate::tasks::wake_parked_for_pid(tracer);
    }
    true
}

/// Deliver a single-step #DB (`RFLAGS.TF`) through the normal trap
/// protocol.
///
/// Traced process: stop it with SIGTRAP (wait4 reports Stopped/SIGTRAP)
/// so the tracer's `PTRACE_SINGLESTEP` can inspect it. Untraced: queue
/// SIGTRAP on the process; the next user-return boundary applies its
/// disposition (handler runs, or SIG_DFL terminates).
///
/// Lock safety: a user-mode #DB interrupts user code, which holds no
/// kernel lock. A kernel-mode #DB can only come from a TF armed on a
/// parked frame; the park-return path holds no lock, but to be safe the
/// stop is skipped when this CPU already holds one of the locks the stop
/// path takes (a missed stop is recoverable, a self-deadlock is not).
///
/// Returns true iff a ptrace stop was actually recorded (the caller may
/// then park the tracee on it). False means untraced/tracer gone/lock-held:
/// the handler must just return.
fn report_single_step(from_user: bool, trap_rip: u64) -> bool {
    if !from_user {
        let cpu = crate::smp::current_cpu_id() as usize;
        // The stop path below takes SCHEDULER (wake), CPUS (current_thread
        // inside the stop) and the process lock; a #DB that interrupted
        // code already holding one of them on this CPU would self-deadlock.
        // Refuse the stop in that window: a missed stop is recoverable, a
        // wedged CPU is not.
        if crate::tasks::SCHEDULER.is_locked_by_current_cpu()
            || crate::smp::CPUS[cpu].is_locked_by_current_cpu()
        {
            crate::dprintln!("[db-step] TF trap in kernel with SCHEDULER/CPUS held; TF cleared, stop skipped");
            return false;
        }
    }
    let Some(t) = crate::tasks::current_thread() else {
        return false;
    };
    // SAFETY: the process field is set once at Thread::new and never
    // mutated (exec morphs in place on the same Process Arc). Going through
    // data_ptr takes no Thread lock, so an interrupted frame holding it
    // cannot self-deadlock.
    let proc = unsafe { (*t.data_ptr()).process.clone() };
    if !from_user && proc.is_locked_by_current_cpu() {
        crate::dprintln!("[db-step] TF trap in kernel with process lock held; TF cleared, stop skipped");
        return false;
    }
    let traced = {
        let p = proc.lock();
        p.tracer_pid != 0
    };
    if traced && ptrace_stop_from_irq(&proc, crate::arch::x86_64::abi::SIGTRAP) {
        return true;
    }
    // Untraced, or the tracer detached concurrently: queue SIGTRAP so the
    // next user-return boundary applies its disposition.
    {
        // Name the trap: an untraced SIGTRAP is either a stray TF or an
        // executed int3 - the rip decides which (and where).
        crate::dprintln!(
            "[db-untraced] SIGTRAP queued rip={:#x} from_user={} dr6={:#x} pid={}",
            trap_rip, from_user,
            crate::arch::x86_64::debug::read_dr6(),
            proc.lock().pid
        );
        let mut p = proc.lock();
        p.pending |= 1u64 << (crate::arch::x86_64::abi::SIGTRAP - 1);
        p.sigqueue.push_back(crate::tasks::SigInfo {
            signo: crate::arch::x86_64::abi::SIGTRAP,
            code: crate::tasks::SI_USER,
            pid: 0,
            value: 0,
        });
    }
    false
}

/// #DB (vector 1) handler: single-step traps and TEMP-DIAG hardware
/// watchpoints.
extern "x86-interrupt" fn debug_watchpoint_handler(stack_frame: InterruptStackFrame) {
    crate::arch::x86_64::cpu::cld();
    note_irq(1);
    let from_user = (stack_frame.code_segment & 3) == 3;
    if from_user {
        // x86-interrupt ABI doesn't swapgs; balance it on user-mode entry
        // (AGENTS section 4b).
        unsafe { crate::arch::x86_64::cpu::swapgs() };
    }
    let dr6 = crate::arch::x86_64::debug::read_dr6();
    if dr6 & DR6_BS != 0 {
        // Single-step trap. The CPU clears TF in the live RFLAGS on #DB
        // entry, but the SAVED frame still carries it and iretq restores
        // that -- without clearing it here the next instruction re-enters
        // #DB forever (hang).
        clear_saved_tf(&stack_frame);
        let stop_taken = report_single_step(from_user, stack_frame.instruction_pointer);
        // DR6 status bits are sticky until written; clear them so the
        // next #DB is classified by its own cause. BEFORE the park below:
        // the re-armed step's trap must see its own DR6.BS, and another
        // thread on this CPU may use the debug registers while we sleep.
        // SAFETY: DR6 is per-CPU debug state owned by this handler.
        unsafe {
            core::arch::asm!("mov dr6, {}", in(reg) 0u64, options(nostack));
        }
        // Make the ptrace stop synchronous (artifacts/singlestep-rca2/
        // RCA.md). Without parking, the tracee keeps running after the
        // stop is recorded: the tracer's next PTRACE_SINGLESTEP would race
        // a running thread, and the deferred flag is consumed at some
        // later boundary -- or dies with the thread. The park is the same
        // one the signal path uses (tasks/signal.rs), and is safe here
        // because a user-mode #DB interrupts user code, which holds no
        // kernel lock; the park takes its own locks one at a time.
        if stop_taken && from_user {
            let proc = crate::tasks::current_thread().map(|t| t.lock().process.clone());
            crate::tasks::park_until_stopped_cleared(|| match &proc {
                Some(p) => !p.lock().stopped.load(core::sync::atomic::Ordering::Acquire),
                None => true,
            });
            // Resumed by the tracer. PTRACE_SINGLESTEP sets the flag
            // BEFORE ptrace_resume clears `stopped`, so this consume is
            // race-free; PTRACE_CONT/DETACH clear it first instead. Re-arm
            // TF in THIS frame -- the exact word clear_saved_tf edited --
            // so exactly one more user instruction runs (Linux one-shot
            // shape: clear at trap, re-arm at resume).
            if let Some(t) = crate::tasks::current_thread() {
                let arm = {
                    let mut g = t.lock();
                    let a = g.ptrace_single_step;
                    g.ptrace_single_step = false;
                    a
                };
                if arm {
                    let slot = &stack_frame.cpu_flags as *const u64 as *mut u64;
                    // SAFETY: same slot clear_saved_tf proved is the live
                    // frame's saved RFLAGS; the volatile RMW only sets TF.
                    unsafe {
                        slot.write_volatile(slot.read_volatile() | X86_EFLAGS_TF);
                    }
                }
            }
        }
        if from_user {
            unsafe { crate::arch::x86_64::cpu::swapgs() };
        }
        return;
    }
    // ── TEMP-DIAG hardware watchpoint hit (DR0..DR3) ─────────────────────
    // Armed by the tick csum-mismatch detector on a victim saved frame's
    // rip/cs slots (DR0/DR1). Names the writer RIP, then disarms
    // everywhere. Delete after the FF frame-corruption audit.
    {
        let (d0, d1, d2, d3, d7) = crate::arch::x86_64::debug::read_hw_breakpoints();
        let b = dr6 & 0xf;
        crate::dprintln!(
            "[wp-hit] b_bits={:#x} single={} dr6={:#x} rip={:#x} cs={:#x} rsp={:#x} cpu={} tid={}",
            b,
            b.count_ones() == 1,
            dr6,
            stack_frame.instruction_pointer,
            stack_frame.code_segment,
            stack_frame.stack_pointer,
            crate::smp::current_cpu_id(),
            crate::tasks::fault_tid()
        );
        crate::dprintln!(
            "[wp-hit] watched dr0={:#x} dr1={:#x} dr2={:#x} dr3={:#x} dr7={:#x}",
            d0, d1, d2, d3, d7
        );
    }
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
    note_irq(0);
    if (stack_frame.code_segment & 3) == 3 {
        unsafe { crate::arch::x86_64::cpu::swapgs() };
        crate::println!("USER DIVIDE BY ZERO (#DE): rip={:#x}", stack_frame.instruction_pointer);
        crate::tasks::exit_signal_ctx(8, true);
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
        let lsr = unsafe { Current::inb(NMI_COM1_LSR) };
        if lsr & NMI_LSR_EMPTY != 0 {
            break;
        }
        core::hint::spin_loop();
    }
    unsafe { Current::outb(NMI_COM1_DATA, b) };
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
    let sp = g.stack_ptr;
    // F6: shape-gate the deref (non-zero, 8-aligned, inside this thread's
    // kernel stack). A corrupted stack_ptr must degrade the NMI dump to
    // rip=0 instead of faulting inside already-broken NMI context.
    let user_rip = if crate::tasks::saved_frame_ptr_ok(sp, g.kernel_stack_top) {
        // SAFETY: saved_frame_ptr_ok requires sp to be a non-zero,
        // 8-aligned kernel address inside this thread's kernel stack.
        unsafe { (*(sp as *const crate::tasks::CpuContext)).rip }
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
    note_irq(2);
    use core::sync::atomic::Ordering;
    // x86-interrupt ABI doesn't swapgs (see page_fault_handler); balance it.
    // NMI is unmaskable, so it can land in the syscall-entry window where CS
    // is already kernel but GS is still the user's - CS cannot decide this.
    // Read IA32_GS_BASE instead: the active GS base is a high canonical
    // kernel address iff swapgs has already run.
    // SAFETY: rdmsr of IA32_GS_BASE is a plain register read.
    let gs_base = unsafe { crate::arch::x86_64::msr::rdmsr(0xC0000101) };
    let from_user = gs_base < 0xffff_0000_0000_0000;
    if from_user {
        unsafe { crate::arch::x86_64::cpu::swapgs() };
    }
    // TLB-shootdown recovery (IF0-WEDGE-RCA H3): the shootdown timeout
    // path hands unacked targets to NMI because IF=0 cannot block it.
    // Lock-free and print-free by construction (see
    // smp::nmi_shootdown_recover). Runs BEFORE the dump guard: the guard
    // is global, so a recovery NMI on this CPU must not be swallowed
    // just because another CPU is dumping.
    let _nmi_guard = crate::smp::enter_nmi_active(crate::smp::current_cpu_id() as usize);
    let recovered = crate::smp::nmi_shootdown_recover(
        stack_frame.instruction_pointer,
        stack_frame.cpu_flags,
    );
    if recovered || IN_NMI_DUMP.swap(true, Ordering::SeqCst) {
        // Skip the (slow, COM1-bound) dump: this NMI already did its
        // bounded recovery job, or another NMI handler is running /
        // this is a nested NMI that must never re-enter the dump.
        if from_user {
            unsafe { crate::arch::x86_64::cpu::swapgs() };
        }
        return;
    }
    nmi_emit(format_args!("[nmi] task dump\n"));
    // Where the NMI interrupted THIS CPU: the IF0-WEDGE-RCA target context.
    // rflags.IF=0 with a frozen heartbeat names an IF=0 section directly, and
    // rip/cs say which handler or lock spin it is. Safe here: pure reads of
    // the pushed frame (no locks).
    nmi_emit(format_args!(
        "[nmi] self: cpu={} rip={:#x} cs={:#x} rflags={:#x} if={} rsp={:#x}\n",
        crate::smp::current_cpu_id(),
        stack_frame.instruction_pointer,
        stack_frame.code_segment,
        stack_frame.cpu_flags,
        (stack_frame.cpu_flags >> 9) & 1,
        stack_frame.stack_pointer,
    ));
    // IF0-WEDGE evidence: per-CPU delivery counters (see SD_IPI_TAKEN).
    // Direct COM1 writes only, like the rest of this dump.
    ipi_evidence_lines(nmi_emit);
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

// ── Shared-IRQ line dispatch ────────────────────────────────────────────────
//
// One GSI has one IOAPIC redirection entry and therefore one IDT vector, but
// several PCI functions can be wired to that GSI (QEMU puts virtio-net and
// virtio-blk on GSI 11). The pool entries below are chain dispatchers instead
// of device handlers: each runs every registered member in order, then EOIs
// the LAPIC exactly once. A member reads its own device's ISR (which acks it)
// and reports whether the interrupt was its own -- the Linux
// `IRQ_HANDLED`/`IRQ_NONE` contract.
//
// Registration is lock-free (CAS into fixed slots) because the dispatcher
// runs in interrupt gate context with IF=0: a spinlock held by a probe could
// be held by the very context this interrupt preempted, and the handler
// would spin on it forever.

/// Max members of one shared line. Fixed slots keep the chains static and
/// dispatch allocation-free.
const SHARED_IRQ_MAX_HANDLERS: usize = 8;

/// One shared-line handler: reads/acks its device, returns true when it
/// handled the interrupt (`IRQ_HANDLED`), false otherwise (`IRQ_NONE`).
pub type SharedIrqHandler = fn() -> bool;

struct SharedIrqChain {
    slots: [core::sync::atomic::AtomicU64; SHARED_IRQ_MAX_HANDLERS],
}

impl SharedIrqChain {
    const EMPTY: Self = Self {
        slots: [const { core::sync::atomic::AtomicU64::new(0) }; SHARED_IRQ_MAX_HANDLERS],
    };
}

/// Per-vector handler chains, indexed by `vector - SHARED_IRQ_VECTOR_FIRST`.
static SHARED_IRQ_CHAINS: [SharedIrqChain; SHARED_IRQ_VECTOR_COUNT as usize] =
    [const { SharedIrqChain::EMPTY }; SHARED_IRQ_VECTOR_COUNT as usize];

/// Unhandled interrupts seen per vector since the last handled one
/// (approximate across CPUs; diagnostics and storm containment only).
static SHARED_IRQ_UNHANDLED: [core::sync::atomic::AtomicU32; SHARED_IRQ_VECTOR_COUNT as usize] =
    [const { core::sync::atomic::AtomicU32::new(0) }; SHARED_IRQ_VECTOR_COUNT as usize];

/// After this many unhandled interrupts in a row the vector's GSI(s) are
/// masked (Linux `note_interrupt` shape): a level line nobody claims would
/// otherwise storm a CPU forever. A masked line is a poll fallback, not a
/// lost device: net polls on ticks and blk parks bounded Sleep slices.
const SHARED_IRQ_UNHANDLED_LIMIT: u32 = 100_000;

/// True when `vector` is one of the pool vectors with a chain dispatcher.
pub fn shared_irq_vector_valid(vector: u8) -> bool {
    vector >= SHARED_IRQ_VECTOR_FIRST && vector <= SHARED_IRQ_VECTOR_LAST
}

fn shared_irq_index(vector: u8) -> Option<usize> {
    shared_irq_vector_valid(vector).then(|| (vector - SHARED_IRQ_VECTOR_FIRST) as usize)
}

/// Append `handler` to `vector`'s chain. Idempotent: registering the same
/// handler twice is a no-op success. False when `vector` is outside the pool
/// or the chain is full.
pub fn register_shared_irq_handler(vector: u8, handler: SharedIrqHandler) -> bool {
    let Some(idx) = shared_irq_index(vector) else {
        return false;
    };
    let raw = handler as usize as u64;
    for slot in &SHARED_IRQ_CHAINS[idx].slots {
        let mut cur = slot.load(core::sync::atomic::Ordering::Acquire);
        loop {
            if cur == raw {
                return true;
            }
            if cur != 0 {
                break;
            }
            match slot.compare_exchange(
                0,
                raw,
                core::sync::atomic::Ordering::AcqRel,
                core::sync::atomic::Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(now) => cur = now,
            }
        }
    }
    false
}

/// Body of every pool IDT entry: run the chain, EOI once.
fn shared_irq_dispatch(vector: u8, code_segment: u64) {
    // DF=0 kernel invariant: handler Rust may run string ops; the
    // interrupted context may carry DF=1 from compiler-rt memcpy's std
    // window. cld here; iretq restores the frame DF on return.
    crate::arch::x86_64::cpu::cld();
    note_irq(vector);
    let from_user = (code_segment & 3) == 3;
    if from_user {
        // SAFETY: the x86-interrupt ABI does not swapgs, but an interrupt
        // taken from ring 3 arrives with the user GS base. Swap on entry and
        // mirror it on the exit path (AGENTS.md §4b); the gate is an
        // interrupt gate, so this pairs exactly once per direction.
        unsafe { crate::arch::x86_64::cpu::swapgs() };
    }

    let mut handled = false;
    if let Some(idx) = shared_irq_index(vector) {
        for slot in &SHARED_IRQ_CHAINS[idx].slots {
            let raw = slot.load(core::sync::atomic::Ordering::Acquire);
            if raw == 0 {
                break;
            }
            // SAFETY: slots are only ever written by
            // `register_shared_irq_handler` with `handler as usize` of a live
            // `fn() -> bool` item, are never cleared, and the Acquire load
            // above orders that write's publication. Every such address is a
            // valid function pointer for the kernel's lifetime.
            let handler: SharedIrqHandler = unsafe { core::mem::transmute(raw) };
            handled |= handler();
        }
        if handled {
            SHARED_IRQ_UNHANDLED[idx].store(0, core::sync::atomic::Ordering::Relaxed);
        } else {
            let n = SHARED_IRQ_UNHANDLED[idx].fetch_add(1, core::sync::atomic::Ordering::Relaxed) + 1;
            if n == SHARED_IRQ_UNHANDLED_LIMIT {
                let masked = crate::arch::x86_64::ioapic::ioapic_mask_vector(vector);
                crate::dprintln!(
                    "[irq] shared vector {:#x}: {} unhandled interrupts; masked {} GSI entr(y/ies)",
                    vector,
                    SHARED_IRQ_UNHANDLED_LIMIT,
                    masked
                );
            }
        }
    }

    // Every device above has been acked (or was not the source); EOI once
    // per delivered interrupt -- never inside a chain member.
    Current::irq_eoi(vector);
    if from_user {
        // SAFETY: mirrors the entry swapgs above; returns to ring 3 with the
        // user GS base restored (AGENTS.md §4b).
        unsafe { crate::arch::x86_64::cpu::swapgs() };
    }
}

/// Generates one IDT dispatcher per pool vector. The vector is baked into
/// each function because the x86-interrupt ABI passes no vector number.
macro_rules! shared_irq_idt_entries {
    ($($name:ident => $vector:expr),+ $(,)?) => {
        $(
            extern "x86-interrupt" fn $name(stack_frame: InterruptStackFrame) {
                shared_irq_dispatch($vector, stack_frame.code_segment);
            }
        )+

        /// Install the pool's dispatchers into the global IDT. Runs once,
        /// from the IDT initializer (AGENTS.md §16.9: one global IDT).
        fn install_shared_irq_entries(idt: &mut Idt, cs: u16) {
            $(
                let vector = $vector as usize;
                assert!(
                    !idt.entries[vector].is_present(),
                    "shared-IRQ pool vector {:#x} already allocated in IDT",
                    vector
                );
                idt.entries[vector].set_handler($name as *const () as u64, cs);
            )+
        }
    };
}

shared_irq_idt_entries! {
    shared_irq_entry_60 => SHARED_IRQ_VECTOR_FIRST,
    shared_irq_entry_61 => SHARED_IRQ_VECTOR_FIRST + 1,
    shared_irq_entry_62 => SHARED_IRQ_VECTOR_FIRST + 2,
    shared_irq_entry_63 => SHARED_IRQ_VECTOR_FIRST + 3,
    shared_irq_entry_64 => SHARED_IRQ_VECTOR_FIRST + 4,
    shared_irq_entry_65 => SHARED_IRQ_VECTOR_FIRST + 5,
    shared_irq_entry_66 => SHARED_IRQ_VECTOR_FIRST + 6,
    shared_irq_entry_67 => SHARED_IRQ_VECTOR_FIRST + 7,
}

/// Chain member for the NET_RX line (vector 0x60 by legacy reservation):
/// acknowledge every NIC that can be wired to it and mark the net stack
/// dirty for the idle-loop poll. The data path itself (`net::poll`) never
/// runs in IRQ context.
pub(crate) fn virtio_net_irq() -> bool {
    let mut handled = false;
    let isr_base = crate::net::NET_ISR_BASE.load(core::sync::atomic::Ordering::Relaxed);
    if isr_base != 0 {
        // SAFETY: isr_base is the device's ISR config BAR mapping set at
        // probe time; reading it clears the device interrupt.
        let isr = unsafe { core::ptr::read_volatile(isr_base as *const u8) };
        handled |= isr != 0;
    }
    // Intel PRO/1000 and I225 share this vector: reading ICR deasserts
    // their level-triggered INTx. Lock-free MMIO reads, safe in IRQ
    // context; no-ops when the driver did not probe. `present()` stands in
    // for a status the ack does not return, so a real assertion is not
    // miscounted as spurious.
    let e1000 = crate::drivers::e1000::present();
    if e1000 {
        crate::drivers::e1000::ack_irq();
    }
    let igc = crate::drivers::igc::present();
    if igc {
        crate::drivers::igc::ack_irq();
    }
    handled |= e1000 || igc;
    if handled {
        crate::net::NET_RX_DIRTY.store(true, core::sync::atomic::Ordering::Relaxed);
    }
    handled
}

/// Chain member for the virtio-blk line: read the ISR config byte (the
/// read acks the device), then consume orphaned used entries and wake a
/// parked waiter. Returns true when the device asserted or the used ring
/// showed a completion.
///
/// The parked `io()` thread holds `BLK_DEV` while sleeping, so the
/// completion check is the lock-free atomic peek in blk.rs (never
/// `BLK_DEV`), and only a peeked completion calls `wake_io_waiters` --
/// the drain is `try_lock`-only for the same reason. Direct wake in IRQ
/// context follows the keyboard-handler precedent (SCHEDULER-taking wakes
/// there); the COM1 deferred-wake discipline would need an idle-service
/// hook outside this change's files. No EOI here: the shared dispatcher
/// EOIs once for the whole chain.
pub(crate) fn virtio_blk_irq() -> bool {
    let isr_base =
        crate::drivers::virtio::blk::BLK_ISR_BASE.load(core::sync::atomic::Ordering::Relaxed);
    let isr = if isr_base != 0 {
        // SAFETY: isr_base is the device's ISR config BAR mapping set at
        // probe time; reading it clears the device interrupt.
        unsafe { core::ptr::read_volatile(isr_base as *const u8) }
    } else {
        0
    };
    let peeked = crate::drivers::virtio::blk::blk_completion_peek();
    if isr == 0 && !peeked {
        return false;
    }
    // Drain orphaned completions before waking: an unconsumed used
    // entry keeps the level-triggered line asserted and re-fires
    // this handler forever (v103 CPU0 pin at handler entry).
    crate::drivers::virtio::blk::blk_drain_orphans();
    if peeked {
        crate::tasks::wake_io_waiters(crate::drivers::virtio::blk::BLK_IOWAIT_KEY);
    }
    true
}

// ── TLB shootdown IPI handler ──────────────────────────────────────────────
// Handles cross-core TLB invalidation IPIs sent by `flush_tlb_page` /
// `flush_tlb_all_cores` in smp.rs. Can fire from user mode, so swapgs must
// be balanced on entry/exit (AGENTS.md §4b).

// xAPIC ISR/IRR access for the handler's delivery classification (the
// register layout mirrors arch/x86_64/apic.rs; tasks/mm_lock.rs carries the
// same private constants for its in-place service).
const LAPIC_ISR_BASE: u64 = 0x100;
const LAPIC_IRR_BASE: u64 = 0x200;
const LAPIC_REG_STRIDE: u64 = 0x10;

/// Translate an 8-byte-aligned virtual address `va` using the active page
/// table root `cr3_phys`, returning its physical address if present and
/// non-crossing. Lock-free, allocation-free, and read-only.
#[cfg(feature = "diag")]
fn d1_translate_u64(cr3_phys: u64, va: u64) -> Option<u64> {
    use shared::boot::boot_info::HHDM_BASE;
    use shared::memory::flags::PageTableFlags;
    use shared::memory::page::PageTable;

    if cr3_phys == 0 || (cr3_phys & 0xfff) != 0 || (va & 7) != 0 || (va & 0xfff) > 0xff8 {
        return None;
    }
    // Canonical check (bits 63..47 must match).
    let top = va >> 47;
    if top != 0 && top != 0x1_ffff {
        return None;
    }
    let hhdm = HHDM_BASE.0;
    let pml4i = ((va >> 39) & 0x1ff) as usize;
    let pdpti = ((va >> 30) & 0x1ff) as usize;
    let pdi = ((va >> 21) & 0x1ff) as usize;
    let pti = ((va >> 12) & 0x1ff) as usize;

    // SAFETY: `cr3_phys` is the currently loaded 4 KiB-aligned PML4 mapped
    // through HHDM for the lifetime of the kernel. Every intermediate entry
    // is checked `is_present()` and 4 KiB-aligned before dereferencing.
    unsafe {
        let pml4 = &*((cr3_phys + hhdm) as *const PageTable);
        let pml4e = *pml4.entry(pml4i);
        if !pml4e.is_present() {
            return None;
        }
        let pdpt_pa = pml4e.address().as_u64();
        if pdpt_pa == 0 || (pdpt_pa & 0xfff) != 0 {
            return None;
        }
        let pdpt = &*((pdpt_pa + hhdm) as *const PageTable);
        let pdpte = *pdpt.entry(pdpti);
        if !pdpte.is_present() {
            return None;
        }
        if pdpte.flags().contains(PageTableFlags::HUGE_PAGE) {
            return Some((pdpte.address().as_u64() & !0x3fff_ffff) + (va & 0x3fff_ffff));
        }
        let pd_pa = pdpte.address().as_u64();
        if pd_pa == 0 || (pd_pa & 0xfff) != 0 {
            return None;
        }
        let pd = &*((pd_pa + hhdm) as *const PageTable);
        let pde = *pd.entry(pdi);
        if !pde.is_present() {
            return None;
        }
        if pde.flags().contains(PageTableFlags::HUGE_PAGE) {
            return Some((pde.address().as_u64() & !0x1f_ffff) + (va & 0x1f_ffff));
        }
        let pt_pa = pde.address().as_u64();
        if pt_pa == 0 || (pt_pa & 0xfff) != 0 {
            return None;
        }
        let pt = &*((pt_pa + hhdm) as *const PageTable);
        let pte = *pt.entry(pti);
        if !pte.is_present() {
            return None;
        }
        Some(pte.address().as_u64() + (va & 0xfff))
    }
}

/// D1 wild-kernel-RIP frame dump (`#[cfg(feature = "diag")]`).
/// Allocation-free, lock-free during print, and fault-safe (every word read
/// is gated by `d1_translate_u64`). Decodes any adjacent `(3, 8)` RIP/CS pair
/// as a `CpuContext` (15 GPRs followed by rip/cs/rflags/rsp/ss, AGENTS.md §4).
#[cfg(feature = "diag")]
fn dump_wild_krip_frame(
    rsp: u64,
    rip: u64,
    kt_start: u64,
    kt_end: u64,
    diag_t: Option<(u64, u64, u64)>,
) {
    use shared::boot::boot_info::HHDM_BASE;
    const GPR_NAMES: [&str; 15] = [
        "rax", "rbx", "rcx", "rdx", "rsi", "rdi", "rbp", "r8", "r9", "r10", "r11", "r12", "r13",
        "r14", "r15",
    ];
    let cr3_phys = Current::root().0;
    let hhdm = HHDM_BASE.0;
    // Snapshot current thread metadata once with try_lock only; drop all
    // guards before any dprintln! call.
    let cur_info: Option<(u64, u64, u64)> = crate::tasks::current_thread().and_then(|t| {
        let tg = t.try_lock()?;
        let tid = tg.id;
        let ktop = tg.kernel_stack_top;
        let pid = tg.process.try_lock().map(|p| p.pid).unwrap_or(0);
        Some((tid, pid, ktop))
    });

    crate::dprintln!(
        "  PF-FRAME [D1 wild-krip] rip={:#x} ktext={:#x}..{:#x} rsp={:#x} cr3={:#x}",
        rip,
        kt_start,
        kt_end,
        rsp,
        cr3_phys
    );
    let mut words = [0u64; 64];
    let mut word_phys = [0u64; 64];
    let mut count = 0usize;
    for i in 0..64usize {
        let va = match rsp.checked_add((i as u64) * 8) {
            Some(a) => a,
            None => {
                crate::dprintln!("  PF-FRAME [{}] <overflow>", i);
                break;
            }
        };
        let Some(pa) = d1_translate_u64(cr3_phys, va) else {
            crate::dprintln!("  PF-FRAME [{}] [{:#x}] <unmapped - stop>", i, va);
            break;
        };
        // SAFETY: `d1_translate_u64` verified `va` is mapped present to `pa`
        // (8-byte aligned, single page); HHDM maps all physical RAM.
        let v = unsafe { ((pa + hhdm) as *const u64).read_volatile() };
        words[i] = v;
        word_phys[i] = pa;
        count = i + 1;
        crate::dprintln!("  PF-FRAME [{}] [{:#x}] = {:#x}", i, va, v);
    }

    // Scan dumped words for adjacent (3, 8) RIP/CS pair (CpuContext layout:
    // 15 GPRs [0..15], rip [15], cs [16], rflags [17], rsp [18], ss [19]).
    let mut found = 0usize;
    for i in 0..count.saturating_sub(1) {
        if words[i] == 3 && words[i + 1] == 8 {
            found += 1;
            let frame_start_idx = i.checked_sub(15);
            let frame_va = match frame_start_idx {
                Some(si) => rsp.wrapping_add((si as u64) * 8),
                None => rsp.wrapping_sub(((15 - i) as u64) * 8),
            };
            let pfn = (word_phys[i] >> 12) as usize;
            let meta = crate::memory::frame::page_meta_diag_words(pfn);
            let (tid_str, pid_val, in_kstack) = match cur_info {
                Some((tid, pid, ktop)) => (
                    tid,
                    pid,
                    crate::tasks::saved_frame_ptr_ok(frame_va, ktop),
                ),
                None => match diag_t {
                    Some((tid, pid, _)) => (tid, pid, false),
                    None => (u64::MAX, 0, false),
                },
            };
            crate::dprintln!(
                "  PF-FRAME CAND#{} pair_idx={} start_idx={:?} frame_va={:#x} tid={} pid={} saved_frame_ptr_ok={}",
                found,
                i,
                frame_start_idx,
                frame_va,
                tid_str,
                pid_val,
                in_kstack
            );
            match meta {
                Some((st, rc, pcp, fl)) => crate::dprintln!(
                    "  PF-FRAME CAND#{} meta pfn={:#x} state={} rc={} in_pcp={} flags={:#x}",
                    found,
                    pfn,
                    st,
                    rc,
                    pcp,
                    fl
                ),
                None => crate::dprintln!("  PF-FRAME CAND#{} meta pfn={:#x} <no meta>", found, pfn),
            }
            if let Some(si) = frame_start_idx {
                if si + 20 <= count {
                    crate::dprintln!(
                        "  PF-FRAME CAND#{} iret: rip={:#x} cs={:#x} rflags={:#x} rsp={:#x} ss={:#x}",
                        found,
                        words[si + 15],
                        words[si + 16],
                        words[si + 17],
                        words[si + 18],
                        words[si + 19]
                    );
                    for g in 0..15 {
                        crate::dprintln!(
                            "  PF-FRAME CAND#{} {}={:#x}",
                            found,
                            GPR_NAMES[g],
                            words[si + g]
                        );
                    }
                } else {
                    crate::dprintln!(
                        "  PF-FRAME CAND#{} truncated tail (need {}..{}, have {})",
                        found,
                        si,
                        si + 20,
                        count
                    );
                }
            } else {
                crate::dprintln!(
                    "  PF-FRAME CAND#{} truncated head (pair_idx={} < 15)",
                    found,
                    i
                );
            }
        }
    }
    if found == 0 {
        crate::dprintln!("  PF-FRAME [D1] no adjacent (3, 8) pair found in {} words", count);
    }
}

/// Bit `vector` of the LAPIC ISR (`base = LAPIC_ISR_BASE`) or IRR
/// (`base = LAPIC_IRR_BASE`) register bank.
/// Prerequisite if x2APIC is ever enabled: route through an `apic::irr_pending(vector)`
/// helper reading MSR `0x820..0x827` instead of MMIO.
fn lapic_vector_bit(base: u64, vector: u8) -> bool {
    let off = base + (vector as u64 / 32) * LAPIC_REG_STRIDE;
    // SAFETY: the LAPIC MMIO window is mapped through HHDM for the life of
    // the kernel (apic.rs::lapic_base_virt); this is a volatile 32-bit read
    // at a documented xAPIC offset with no side effect on IF, the IDT, or
    // kernel memory.
    let word = unsafe {
        core::ptr::read_volatile(
            (crate::arch::x86_64::apic::lapic_base_virt().0 + off) as *const u32,
        )
    };
    word & (1u32 << (vector % 32)) != 0
}

extern "x86-interrupt" fn tlb_shootdown_handler(stack_frame: InterruptStackFrame) {
    // DF=0 kernel invariant: handler Rust may run string ops; the
    // interrupted context may carry DF=1 from compiler-rt memcpy's
    // std window. cld here; iretq restores the frame DF on return.
    crate::arch::x86_64::cpu::cld();
    let from_user = (stack_frame.code_segment & 3) == 3;
    if from_user {
        unsafe { crate::arch::x86_64::cpu::swapgs() };
    }

    let cpu = crate::smp::current_cpu_id() as usize;
    // IF0-WEDGE evidence: this hardware wrapper RAN on `cpu`. Kept in the
    // wrapper so `SD_IPI_TAKEN`/`SD_LAST_ROUND`/`LAST_SD_RIP` strictly
    // describe hardware IPI deliveries, never in-place software services.
    note_vector(cpu, TLB_SHOOTDOWN_IPI_ID);
    if cpu < crate::smp::MAX_CPUS {
        LAST_SD_RIP[cpu].store(
            stack_frame.instruction_pointer,
            core::sync::atomic::Ordering::Relaxed,
        );
        SD_IPI_TAKEN[cpu].fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    }

    // Reentrancy guard: if an in-place service is somehow already active on
    // this CPU, still issue EOI so ISR[0xFE] cannot wedge.
    match crate::smp::try_enter_sd_serve(cpu) {
        Some(_guard) => {
            serve_tlb_round(Some(stack_frame.instruction_pointer), /* eoi = */ true);
        }
        None => {
            Current::irq_eoi(TLB_SHOOTDOWN_IPI_ID);
        }
    }

    if from_user {
        unsafe { crate::arch::x86_64::cpu::swapgs() };
    }
}

/// Lock-free TLB-shootdown round body shared by the 0xFE IDT wrapper and
/// `smp::service_shootdown_inplace()`. When `eoi == false`, touches no
/// APIC EOI register and performs no `swapgs`.
pub fn serve_tlb_round(hw_rip: Option<u64>, eoi: bool) {
    let sd = crate::smp::sd_read_round();
    let cpu = crate::smp::current_cpu_id() as usize;
    if hw_rip.is_some() && cpu < crate::smp::MAX_CPUS {
        if let Some(sd) = sd {
            SD_LAST_ROUND[cpu].store(sd.round, core::sync::atomic::Ordering::Relaxed);
        }
    }
    if let Some(sd) = sd {
        if crate::smp::cpu_state_busy() {
            // Review R2: never nest with_cpu_state from an arbitrary spin -
            // a nested &mut CpuState is aliasing UB. The flush needs no
            // CpuState; only the PCID clean mark does, so take the
            // conservative path: full flush, no clean mark (redundant flush
            // is only slow; a wrong clean mark corrupts).
            Current::flush_all();
            crate::smp::note_pcid_clean_no_flush(cpu);
        } else {
        crate::smp::with_cpu_state(|st| {
            if sd.pml4 == 0 || st.active_mm_cr3 == sd.pml4 {
                let flush_reload = sd.all || sd.end <= sd.addr || (sd.end - sd.addr) > 32 * 4096;
                if flush_reload {
                    // Reload CR3 with its CURRENT PCID tag (bit 63 clear).
                    Current::flush_all();
                } else {
                    let mut a = sd.addr;
                    while a < sd.end {
                        Current::flush_page(shared::memory::address::VirtAddr(a));
                        a += 4096;
                    }
                }
                if sd.pcid != 0 && !crate::smp::sd_dirty_test(cpu, sd.pcid) {
                    // V2 decision #3: keep `note_pcid_clean_no_flush`, and
                    // defer clean-marking whenever `Current::root().0 != sd.pml4`
                    // (redundant flush is only slow; wrong clean mark corrupts).
                    if Current::root().0 != sd.pml4 {
                        crate::smp::note_pcid_clean_no_flush(cpu);
                    } else {
                        st.pcid_gen[(sd.pcid as usize) & 63] =
                            ((sd.pcid as u64) << 48) | (sd.generation & 0x0000_ffff_ffff_ffff);
                    }
                }
            }
        });
        }
    } else {
        Current::flush_all();
    }

    // ── Ack BEFORE EOI ────────────────────────────────────────────────────
    // V2 decision #2: completion is judged strictly from the round-tagged
    // `TLB_SHOOTDOWN_ACK_BITS` word; `TLB_SHOOTDOWN_ACKS` is bumped only on
    // a 0 -> 1 bit transition for this CPU inside the successful CAS.
    if let Some(sd) = sd {
        let ack_bit = 1u64 << cpu;
        let mut w = crate::smp::TLB_SHOOTDOWN_ACK_BITS
            .load(core::sync::atomic::Ordering::Acquire);
        loop {
            if (w >> 32) != (sd.round & 0xffff_ffff) {
                crate::smp::note_late_ack();
                if !lapic_vector_bit(LAPIC_ISR_BASE, TLB_SHOOTDOWN_IPI_ID)
                    && lapic_vector_bit(LAPIC_IRR_BASE, TLB_SHOOTDOWN_IPI_ID)
                {
                    crate::smp::note_pending_ipi_unacked();
                }
                break;
            }
            if (w & ack_bit) != 0 {
                // Already acked this round (e.g., in-place service followed by hw IPI).
                if cpu < crate::smp::MAX_CPUS {
                    crate::smp::sd_note_served(cpu, sd.round);
                }
                break;
            }
            match crate::smp::TLB_SHOOTDOWN_ACK_BITS.compare_exchange_weak(
                w,
                w | ack_bit,
                core::sync::atomic::Ordering::AcqRel,
                core::sync::atomic::Ordering::Acquire,
            ) {
                Ok(_) => {
                    crate::smp::TLB_SHOOTDOWN_ACKS
                        .fetch_add(1, core::sync::atomic::Ordering::Release);
                    if cpu < crate::smp::MAX_CPUS {
                        crate::smp::sd_note_served(cpu, sd.round);
                    }
                    break;
                }
                Err(cur) => w = cur,
            }
        }
    }
    if eoi {
        Current::irq_eoi(TLB_SHOOTDOWN_IPI_ID);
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
pub static PF_CAP_RBX: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub static PF_CAP_RCX: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub static PF_CAP_R14: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub static PF_CAP_R15: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
// PF entry snapshot (PF-SNAP), written by the naked stub (paging.rs) before
// any Rust runs: CR2 and the raw CPU frame, under a seqlock (odd while a
// stub is writing) so a concurrent #PF on another CPU is detectable. It
// splits "late CR2 read" from "live stack overwrite" on the next crash.
pub static PF_SNAP_SEQ: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub static PF_SNAP_CR2: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub static PF_SNAP_RSP: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub static PF_SNAP_W0: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub static PF_SNAP_W1: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub static PF_SNAP_W2: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub static PF_SNAP_W3: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub static PF_SNAP_W4: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub static PF_SNAP_W5: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

// The naked page-fault entry stub moved to `arch::x86_64::paging`
// (ARCH SEAM M0); it captures the fault-time source registers above
// and jumps into `page_fault_handler`.

pub(crate) extern "x86-interrupt" fn page_fault_handler(stack_frame: InterruptStackFrame, error_code: u64) {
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
    note_vector(pf_cpu, 14);
    let pf_slot = PF_IDX[pf_cpu].fetch_add(1, core::sync::atomic::Ordering::Relaxed) & 3;
    PF_REC[pf_cpu][pf_slot][0].store(cr2, core::sync::atomic::Ordering::Relaxed);
    PF_REC[pf_cpu][pf_slot][1].store(stack_frame.instruction_pointer, core::sync::atomic::Ordering::Relaxed);
    PF_REC[pf_cpu][pf_slot][2].store(error_code, core::sync::atomic::Ordering::Relaxed);
    PF_REC[pf_cpu][pf_slot][3].store(stack_frame.stack_pointer, core::sync::atomic::Ordering::Relaxed);
    // PF-SNAP (artifacts/frameq): per-CPU by construction - the handler's
    // own entry values are captured in locals, and the frame address is the
    // CPU-pushed InterruptStackFrame itself. At the fatal print we re-read
    // the same slots: a changed RIP proves a live stack overwrite, a changed
    // CR2 a late/clobbered read, and an entry window outside this thread's
    // own stack (or a stale TSS.rsp0) names the wrong-stack mechanisms.
    #[cfg(feature = "diag")]
    let pf_snap_entry: Option<(u64, u64, u64, u64)> = {
        let frame_addr = &stack_frame as *const crate::arch::x86_64::idt::InterruptStackFrame as u64;
        // try_lock ONLY: a fault taken while this CPU holds CPUS or a Thread
        // lock (tick, scheduler) must never re-enter it (AGENTS §16.12). A
        // busy slot just skips the diagnostic.
        let cpu_now = crate::smp::current_cpu_id() as usize;
        let mut slot_guard = crate::smp::CPUS.get(cpu_now).and_then(|l| l.try_lock());
        if let Some(slot) = slot_guard.as_ref() {
            if let Some(t) = slot.as_ref().and_then(|c| c.current.clone()) {
                if let Some(g) = t.try_lock() {
                    let (ktop, tid) = (g.kernel_stack_top, g.id);
                    drop(g);
                    let base = ktop.saturating_sub(
                        (crate::tasks::KERNEL_STACK_SIZE + crate::tasks::STACK_GUARD_SLACK)
                            as u64,
                    );
                    if frame_addr < base + crate::tasks::STACK_GUARD_SLACK as u64
                        || frame_addr >= ktop
                    {
                        crate::dprintln!(
                            "[pf-snap] FRAME OFF OWN STACK tid={} frame={:#x} base={:#x} top={:#x}",
                            tid, frame_addr, base, ktop
                        );
                    }
                    let rsp0 = slot
                        .as_ref()
                        .map(|cl| cl.tss.previlege_stack_table[0])
                        .unwrap_or(0);
                    if rsp0 != ktop {
                        crate::dprintln!(
                            "[pf-snap] TSS.RSP0 MISMATCH cpu={} rsp0={:#x} ktop={:#x}",
                            cpu_now, rsp0, ktop
                        );
                    }
                }
            }
        }
        drop(slot_guard.take());
        Some((cr2, stack_frame.instruction_pointer, error_code, frame_addr))
    };
    #[cfg(not(feature = "diag"))]
    let pf_snap_entry: Option<(u64, u64, u64, u64)> = None;
    let _ = pf_snap_entry;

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
            set_saved_rip(&stack_frame, fix);
            return;
        }
    }

    // Check for Not Present (bit 0 is 0)
    if (error_code & 1) == 0 {
        let is_write = (error_code & (1 << 1)) != 0;
        // Swap entry: non-present PTE carrying the SWAP marker and slot.
        // Fault it back in before any COW/demand dispatch can overwrite it.
        if crate::memory::space::leaf_entry_current(
            shared::memory::address::VirtAddr(cr2),
            HHDM_BASE.0,
        )
        .map_or(false, |e| {
            !e.is_present() && e.flags().contains(shared::memory::flags::PageTableFlags::SWAP)
        })
        {
            if crate::memory::swap::swap_in_fault(
                fault_proc.as_ref(),
                fault_mm.as_ref(),
                cr2 & !4095u64,
                is_write,
                HHDM_BASE.0,
            ) {
                if from_user {
                    unsafe { crate::arch::x86_64::cpu::swapgs() };
                }
                return;
            }
            // Do not fall through to anonymous demand dispatch over a
            // swap PTE that failed to fault in: deliver SIGSEGV below.
            file_failed = true;
        }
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
        // `dispatch_demand_fault` can acquire `BLK_DEV` (a `SleepMutex`), which
        // only parks when `IF == 1`. Because the #PF interrupt gate clears IF,
        // a contended `BLK_DEV` here otherwise spins forever with `IF == 0`,
        // freezing CPU0 `TICKS` and deadlocking the `blk-park` holder waiting
        // on `TICKS + 2` (seen live in mp12/mp18). Re-enable IRQs for the call
        // when the faulting context had `IF == 1`, then `cli()` immediately so
        // `swapgs` + `iretq` stays atomic (AGENTS.md §4b).
        let _pf_file = crate::prof::span(crate::prof::P::FaultFileRead);
        let reenable_irqs = (stack_frame.cpu_flags & 0x200) != 0;
        if reenable_irqs {
            crate::arch::x86_64::cpu::sti();
        }
        let dispatch_res = crate::memory::filemmap::dispatch_demand_fault(fault_mm.as_ref(), cr2, is_write);
        if reenable_irqs {
            crate::arch::x86_64::cpu::cli();
        }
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
        let cur_phys = Current::root();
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
            let vmas_dump = {
                let vg = proc.mm.vmas.lock();
                let mut out = alloc::vec::Vec::new();
                if out.try_reserve(vg.vmas.len()).is_ok() {
                    for v in &vg.vmas {
                        out.push(v.clone());
                    }
                }
                out
            };
            (
                vmas_dump,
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
            crate::dprintln!(
                "[NULL-DEREF-GPR] rbx={:#x} rcx={:#x} r14={:#x} r15={:#x}",
                PF_CAP_RBX.load(core::sync::atomic::Ordering::Relaxed),
                PF_CAP_RCX.load(core::sync::atomic::Ordering::Relaxed),
                PF_CAP_R14.load(core::sync::atomic::Ordering::Relaxed),
                PF_CAP_R15.load(core::sync::atomic::Ordering::Relaxed)
            );
            // Bounded user-stack window: the crashing thread's return
            // addresses (symbolized host-side) are the only backtrace a
            // userspace SIGSEGV leaves behind. Every word is gated on a
            // mapped user page, so this can never fault the kernel.
            {
                let rd = |off: u64| -> u64 {
                    let a = rsp.wrapping_add(off);
                    if a >= 0x1000
                        && a < 0x7fff_ffff_f000
                        && (a & 7) == 0
                        && crate::memory::space::user_pages_mapped(a, 8, false)
                    {
                        // SAFETY: page mapped user-readable in this AS.
                        unsafe { *(a as *const u64) }
                    } else {
                        0
                    }
                };
                crate::println!(
                    "[NULL-DEREF-STK] {:x} {:x} {:x} {:x} {:x} {:x} {:x} {:x}",
                    rd(0), rd(8), rd(16), rd(24), rd(32), rd(40), rd(48), rd(56)
                );
                crate::println!(
                    "[NULL-DEREF-STK2] {:x} {:x} {:x} {:x} {:x} {:x} {:x} {:x}",
                    rd(64), rd(72), rd(80), rd(88), rd(96), rd(104), rd(112), rd(120)
                );
            }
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
            // The exit calls below never return here, so this frame's Arc
            // locals must be dropped explicitly (AGENTS §10/§16.16; an
            // abandoned frame leaks one Process ref per fatal fault and
            // pins the victim's address space).
            drop(vmas_dump);
            drop(fault_proc);
            drop(fault_mm);
            // Exec-purged sibling faulting in the dying AS dies
            // thread-only (its group leader continues as the new
            // image); a group SIGSEGV here would kill the exec.
            if crate::tasks::current_thread()
                .map_or(false, |t| t.lock().purge_killed)
            {
                crate::tasks::exit_current_thread(128 + 9);
            }
            crate::tasks::exit_signal_ctx(11, true);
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
                let cpu_cr3 = Current::root();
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
            let cpu_cr3 = Current::root();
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
                // Stack-growth triage: Linux grows only the MAIN stack, within
            // a guard gap (256 pages = 1 MiB). A fault just below a
            // stack-like VMA would have been mapped by that rule; the
            // same shape below a thread stack is a guard-page overflow
            // that Linux also SIGSEGVs on. Anything further away is a
            // wild pointer.
            {
                let glo = cr2.saturating_sub(0x10_0000);
                let ghi = cr2.saturating_add(0x10_0000);
                let mut k = 0;
                for v in vmas_dump.iter().filter(|v| v.end > glo && v.start < ghi) {
                    if k >= 8 {
                        break;
                    }
                    k += 1;
                    let dist = if v.start >= cr2 { v.start - cr2 } else { cr2.saturating_sub(v.end) };
                    let stack_like = matches!(v.kind, crate::memory::vma::VmaKind::Stack);
                    crate::println!(
                        "[ffsegvdiag]  gap vma {:#x}-{:#x} prot={} stack_like={} dist={:#x}",
                        v.start, v.end, v.prot, stack_like, dist
                    );
                }
                if k == 0 {
                    crate::println!("[ffsegvdiag]  no vma within 1M (wild pointer)");
                }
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
            // Frame-state probe for a wild-pointer fault (wildptr-rca §6):
            // the faulting stack pages and the rdi machine page. On a
            // private page rc>1, st!=ALLOC or pcp!=0 confirms frame
            // aliasing; dsokey=Some on a stack page confirms VA aliasing.
            {
                let cpu_cr3 = crate::arch::Current::root();
                let sp = stack_frame.stack_pointer;
                let rdi = PF_CAP_RDI.load(core::sync::atomic::Ordering::Relaxed);
                let va0 = sp & !0xfff;
                let va1 = rdi & !0xfff;
                for va in [va0, va0 + 0x1000, va1] {
                    let Some((flags, phys)) = crate::memory::space::probe_leaf_pte(cpu_cr3, va)
                    else {
                        crate::println!("[ffsegvdiag]  fmeta va={:#x} no-leaf", va);
                        continue;
                    };
                    let pfn = (phys >> 12) as usize;
                    let (st, rc, pcp, fl) =
                        crate::memory::frame::page_meta_diag_words(pfn).unwrap_or((0, 0, 0, 0));
                    let dsokey = crate::memory::dsocache::FRAME_TO_KEY
                        .try_lock()
                        .and_then(|m| m.get(&(pfn as u64)).copied());
                    crate::println!(
                        "[ffsegvdiag]  fmeta va={:#x} pte={:#x} pfn={:#x} st={} rc={} pcp={} fl={:#x} dsokey={:?}",
                        va, flags, pfn, st, rc, pcp, fl, dsokey
                    );
                }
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
            let cpu_cr3 = Current::root();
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
        let _kframe = crate::smp::with_cpu_state_ref(|st| st.kernel_stack);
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
        // The exit calls below never return here, so this frame's Arc
        // locals must be dropped explicitly (same reason as the NULL-DEREF
        // site): otherwise every fatal user fault leaks a Process ref and
        // keeps the dead process's address space alive.
        drop(vmas_dump);
        drop(fault_proc);
        drop(fault_mm);
        // Exec-purged sibling in the dying AS: thread-only death
        // (see the NULL-DEREF site above).
        if crate::tasks::current_thread()
            .map_or(false, |t| t.lock().purge_killed)
        {
            crate::tasks::exit_current_thread(128 + 9);
        }
        crate::tasks::exit_signal_ctx(11, true);
    }

    // Demand-variant uaccess fixup: demand handling above already
    // failed for this fault (bad user pointer). Redirect to the
    // fixup stub so the copy returns EFAULT instead of panicking.
    if !from_user {
        if let Some(fix) = crate::memory::uaccess::fixup_for(stack_frame.instruction_pointer) {
            set_saved_rip(&stack_frame, fix);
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
    // TEMP-DIAG (foreign-stack-write watchdog): a kernel fault whose
    // executing stack is owned by a *different* thread than the one this
    // CPU is running is cross-CPU stack aliasing — one thread's kernel
    // stack being used by another (the probe8 same-stack mechanism).
    // Lock-free, try_lock-only: safe from the fault/panic path.
    #[cfg(feature = "diag")]
    if !from_user {
        if let Some((tid, _, _rsp)) = diag_t {
            if tid != u64::MAX {
                if let Some(owner) = crate::tasks::stack_owner_of(stack_frame.stack_pointer) {
                    if owner != tid {
                        crate::dprintln!(
                            "[foreign-stack] cpu={} running_tid={} stack_owner_tid={} rsp={:#x} rip={:#x}",
                            cpu, tid, owner, stack_frame.stack_pointer,
                            stack_frame.instruction_pointer
                        );
                    }
                }
            }
        }
    }

    // TEMP-DIAG: GS slots at fault time (handler entered from kernel CS=8
    // does not swapgs, so active = the faulting base).
    // SAFETY: MSR reads are side-effect-free.
    let (fault_gsact, fault_gskgs) = unsafe {
        (
            crate::arch::x86_64::msr::rdmsr(crate::arch::x86_64::msr::IA32_GS_BASE),
            crate::arch::x86_64::msr::rdmsr(crate::arch::x86_64::msr::IA32_KERNEL_GS_BASE),
        )
    };
    let expect_state = crate::smp::with_cpu_state_ref(|st| st as *const _ as u64);
    crate::dprintln!(
        "PF-DIAG cpu={} thr={:?} cr2={:#x} err={:b} rip={:#x} cs={:#x} rsp={:#x} gsact={:#x} gskgs={:#x} expect={:#x}",
        cpu, diag_t, cr2, error_code,
        stack_frame.instruction_pointer, stack_frame.code_segment,
        stack_frame.stack_pointer, fault_gsact, fault_gskgs, expect_state
    );
    // D1 kernel-fault frame dump (artifacts/rip3-rca/D1-DIAG.md):
    // When a kernel-mode fault (CS == 8) lands outside the linker-derived
    // kernel `.text` bounds (tasks::ktext_bounds(), AGENTS.md §16.3), dump
    // up to 64 words starting at the handler-entry RSP (stopping at the
    // first unmapped page), scan for an adjacent (3, 8) RIP/CS pair, and
    // decode any candidate CpuContext (15 GPRs + rip/cs/rflags/rsp/ss)
    // along with thread identity, PageMeta words, and saved_frame_ptr_ok.
    // Allocation-free, lock-free during print, and fault-safe (mapped check
    // before every read). Does not touch swapgs (§4b) or fault semantics.
    #[cfg(feature = "diag")]
    {
        let (kt_start, kt_end) = crate::tasks::ktext_bounds();
        let rip = stack_frame.instruction_pointer;
        let wild_krip = stack_frame.code_segment == 8 && (rip < kt_start || rip >= kt_end);
        if wild_krip {
            dump_wild_krip_frame(
                stack_frame.stack_pointer,
                rip,
                kt_start,
                kt_end,
                diag_t,
            );
        }
    }
    // TEMP-DIAG (framezero hunt): preserve the existing non-diag rip==0 dump
    // when not compiled with `diag` (avoid duplicating output under `diag`).
    #[cfg(not(feature = "diag"))]
    if stack_frame.code_segment == 8
        && stack_frame.instruction_pointer == 0
        && stack_frame.stack_pointer >= 0xffff_8000_0000_0000 + 0xA0
    {
        let fb = stack_frame.stack_pointer - 0xC0;
        for i in 0..32u64 {
            let v = unsafe { ((fb + i * 8) as *const u64).read_volatile() };
            crate::dprintln!("  PF-FRAME [{:#x}] = {:#x}", fb + i * 8, v);
        }
        let fb = stack_frame.stack_pointer - 0xA0;
        if let Some((tid, _pid, _sp)) = diag_t {
            if tid != u64::MAX {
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
        let mut dump = |name: &str, code: u8, q: &crate::sync::spinlock::SpinLock<alloc::collections::VecDeque<crate::tasks::ThreadHandle>>| {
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
    #[cfg(feature = "diag")]
    if let Some((e_cr2, e_rip, e_err, frame_addr)) = pf_snap_entry {
        // SAFETY: frame_addr is the address of this handler's own CPU-pushed
        // InterruptStackFrame (taken above from &stack_frame); the first
        // word at that address is the saved RIP slot.
        let rip_now = unsafe { *(frame_addr as *const u64) };
        let cr2_now = crate::arch::x86_64::paging::read_cr2();
        let fetch = (e_err & 0x10) != 0;
        let pairok = !fetch
            || e_cr2 == e_rip
            || (e_cr2 > e_rip && e_cr2 - e_rip <= 14 && (e_cr2 & 0xfff) == 0);
        crate::dprintln!(
            "[pf-snap] cr2e={:#x} ripe={:#x} err={:#x} | cr2now={:#x} ripnow={:#x} cr2_changed={} rip_changed={} fetch={} pairok={}",
            e_cr2, e_rip, e_err, cr2_now, rip_now,
            cr2_now != e_cr2, rip_now != e_rip, fetch, pairok
        );
    }
    // TEMP-DIAG (wild-jump hunt): attribute the faulting stack to its
    // recorded owner (Thread::new registers it, stack free clears it). An
    // owner different from the running thread proves stack aliasing.
    #[cfg(feature = "diag")]
    {
        let sp = stack_frame.stack_pointer;
        let owner = crate::tasks::stack_owner_of(sp);
        let cur_tid = match crate::smp::CPUS[crate::smp::current_cpu_id() as usize].try_lock() {
            Some(slot) => slot
                .as_ref()
                .and_then(|c| c.current.as_ref())
                .and_then(|h| h.try_lock().map(|t| t.id)),
            None => None,
        };
        crate::dprintln!(
            "[pf-owner] rsp={:#x} stack_owner={:?} cur_tid={:?}",
            sp, owner, cur_tid
        );
    }
    // TEMP-DIAG (wild-branch hunt): scan the faulting kernel stack for
    // kernel-text return addresses so the caller chain is recoverable from
    // the debugcon log even without a symbolized QEMU gdb session.
    //
    // The scan MUST check that each page is mapped before reading it: a
    // kernel fault near the top of the stack (or a wild rsp) makes
    // [rsp, rsp+0x8000) run past the mapped stack into the unmapped guard,
    // and an unguarded read there takes a second page fault inside the
    // panic path. That recursive fault below the same stack overflows it
    // and destroys the original fault's evidence (observed in probe6:
    // original fault rip=CPUS err=0x11, then the scan faulted at
    // rsp+~0x10e0 and the panic printed the scan's fault instead).
    #[cfg(feature = "diag")]
    {
        let (lo, hi) = crate::tasks::ktext_bounds();
        let base = stack_frame.stack_pointer;
        let mut a = base;
        let limit = base.saturating_add(0x8000);
        let mut n = 0;
        while a + 8 <= limit && n < 160 {
            // Present-page gate: never fault the diagnostic itself.
            let mapped = crate::memory::space::probe_leaf_pte(Current::root(), a)
                .map_or(false, |(f, _)| (f & 1) != 0);
            if !mapped {
                break;
            }
            // SAFETY: probe_leaf_pte confirmed the page is present in this
            // address space; read-only volatile scan, 8-byte aligned slot.
            let w = unsafe { (a as *const u64).read_volatile() };
            if w >= lo && w < hi {
                crate::dprintln!("[pf-bt] +{:#x} {:#x}", a - base, w);
                n += 1;
            }
            a += 8;
        }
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
    // No note_irq here: a fatal handler must not touch the LAPIC (an MMIO
    // read through a possibly-broken CR3 would turn a diagnosable fault
    // into a triple fault).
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
    // No note_irq here (see machine_check_handler): the double-fault
    // context is exactly where CR3 may be unusable.
    let cr2 = crate::arch::x86_64::paging::read_cr2();
    // Name a guard-page overflow before the generic panic
    // (artifacts/stackguard/VMAP-STACK.md §6).
    crate::tasks::report_stack_overflow(stack_frame.stack_pointer, cr2);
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
    note_irq(KEYBOARD_INTERRUPT_ID);
    let from_user = (stack_frame.code_segment & 3) == 3;
    if from_user {
        unsafe { crate::arch::x86_64::cpu::swapgs() };
    }

    let scancode: u8 = unsafe { Current::inb(0x60) };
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
    Current::irq_eoi(KEYBOARD_INTERRUPT_ID);

    if from_user {
        unsafe { crate::arch::x86_64::cpu::swapgs() };
    }
}

extern "x86-interrupt" fn mouse_interrupt_handler(stack_frame: InterruptStackFrame) {
    // DF=0 kernel invariant: handler Rust may run string ops; the
    // interrupted context may carry DF=1 from compiler-rt memcpy's
    // std window. cld here; iretq restores the frame DF on return.
    crate::arch::x86_64::cpu::cld();
    note_irq(MOUSE_INTERRUPT_ID);
    let from_user = (stack_frame.code_segment & 3) == 3;
    if from_user {
        unsafe { crate::arch::x86_64::cpu::swapgs() };
    }

    let _got_packet = crate::drivers::ps2_mouse::handle_irq();

    unsafe {
        PICS.lock().notify_end_of_interrupt(MOUSE_INTERRUPT_ID);
    }
    Current::irq_eoi(MOUSE_INTERRUPT_ID);

    if from_user {
        unsafe { crate::arch::x86_64::cpu::swapgs() };
    }
}

extern "x86-interrupt" fn xhci_interrupt_handler(stack_frame: InterruptStackFrame) {
    // DF=0 kernel invariant: handler Rust may run string ops; the
    // interrupted context may carry DF=1 from compiler-rt memcpy's
    // std window. cld here; iretq restores the frame DF on return.
    crate::arch::x86_64::cpu::cld();
    note_irq(XHCI_INTERRUPT_ID);
    let from_user = (stack_frame.code_segment & 3) == 3;
    if from_user {
        unsafe { crate::arch::x86_64::cpu::swapgs() };
    }

    crate::drivers::usb::xhci::handle_interrupt();

    Current::irq_eoi(XHCI_INTERRUPT_ID);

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
    note_irq(COM1_INTERRUPT_ID);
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
    while (unsafe { Current::inb(0x3F8 + 5) } & 1) != 0 {
        let mut byte: u8 = unsafe { Current::inb(0x3F8) };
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
    Current::irq_eoi(COM1_INTERRUPT_ID);

    if from_user {
        unsafe { crate::arch::x86_64::cpu::swapgs() };
    }
}

/// GPR snapshot pushed by `gpf_entry` in AGENTS.md §4 order (`r15..rax`).
#[repr(C)]
struct GpfGprs {
    rax: u64,
    rbx: u64,
    rcx: u64,
    rdx: u64,
    rsi: u64,
    rdi: u64,
    rbp: u64,
    r8: u64,
    r9: u64,
    r10: u64,
    r11: u64,
    r12: u64,
    r13: u64,
    r14: u64,
    r15: u64,
}

#[unsafe(naked)]
extern "C" fn gpf_entry() {
    // SAFETY: CPU pushed error_code + InterruptStackFrame (6 qwords, 16-byte
    // aligned on x86-64). We push the 15 GPRs in AGENTS.md §4 order (r15..rax),
    // align RSP to 16 bytes for the SysV call, and pass pointers to GpfGprs
    // and InterruptStackFrame plus the error code.
    core::arch::naked_asm!(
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
        "cld",
        "mov rdi, rsp",
        "lea rsi, [rsp + 0x80]",
        "mov rdx, [rsp + 0x78]",
        "sub rsp, 8",
        "call {handler}",
        "add rsp, 8",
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
        "add rsp, 8",
        "iretq",
        handler = sym gpf_rust_handler,
    );
}

extern "C" fn gpf_rust_handler(
    gprs: &GpfGprs,
    stack_frame: &crate::arch::x86_64::idt::InterruptStackFrame,
    error_code: u64,
) {
    // DF=0 kernel invariant: handler Rust may run string ops; the
    // interrupted context may carry DF=1 from compiler-rt memcpy's
    // std window. cld already executed in gpf_entry; iretq restores DF.
    note_irq(13);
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
        let (pid, tid, _rip_vma) = match crate::smp::CPUS[cpu as usize].try_lock() {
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
            let cr3 = Current::root();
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
                crate::dprintln!(
                    "  gpf-live rax={:#x} rbx={:#x} rcx={:#x} rdx={:#x} rsi={:#x} rdi={:#x} rbp={:#x}",
                    gprs.rax, gprs.rbx, gprs.rcx, gprs.rdx, gprs.rsi, gprs.rdi, gprs.rbp
                );
                crate::dprintln!(
                    "  gpf-live r8={:#x} r9={:#x} r10={:#x} r11={:#x} r12={:#x} r13={:#x} r14={:#x} r15={:#x}",
                    gprs.r8, gprs.r9, gprs.r10, gprs.r11, gprs.r12, gprs.r13, gprs.r14, gprs.r15
                );
                // Last user iretq snapshot on this CPU for comparison.
                crate::tasks::dump_user_ret_snapshot(tid);
            }
        }
        // Exec-purged sibling: thread-only death (see PF handler).
        if crate::tasks::current_thread()
            .map_or(false, |t| t.lock().purge_killed)
        {
            crate::tasks::exit_current_thread(128 + 9);
        }
        crate::tasks::exit_signal_ctx(11, true);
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
    let cr3 = Current::root();
    crate::dprintln!(
        "EXCEPTION: GENERAL PROTECTION FAULT cpu={} pid={} cr3={:#x}\nError Code: {:#x}\n{:#?}",
        cpu, pid, cr3.0, error_code, stack_frame
    );
    crate::dprintln!(
        "  gpf-live rax={:#x} rbx={:#x} rcx={:#x} rdx={:#x} rsi={:#x} rdi={:#x} rbp={:#x} r8={:#x} r9={:#x} r10={:#x} r11={:#x} r12={:#x} r13={:#x} r14={:#x} r15={:#x}",
        gprs.rax, gprs.rbx, gprs.rcx, gprs.rdx, gprs.rsi, gprs.rdi, gprs.rbp,
        gprs.r8, gprs.r9, gprs.r10, gprs.r11, gprs.r12, gprs.r13, gprs.r14, gprs.r15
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
        crate::tasks::exit_signal_ctx(4, true);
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
