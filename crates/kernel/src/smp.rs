//! SMP scaffold (design: docs/superpowers/specs/2026-08-12-smp-scheduler-design.md)
//!
//! All function bodies are `todo!()` placeholders; signatures/structs are the
//! contract to implement.

use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use shared::memory::address::PhysAddr;

use crate::{
    arch::{
        Arch, Current,
        x86_64::{
            apic::{lapic_send_ipi, lapic_send_nmi},
            gdt::Gdt,
            tss::TaskStateSegment,
        },
    },
    sync::spinlock::SpinLock,
    syscalls::CpuState,
};
use crate::tasks::{PURGE_KILLED, STOPPED};

/// Maximum number of logical CPUs the kernel supports at compile time.
///
/// This bounds every fixed-size per-CPU array (`CPUS`, `CPU_APIC_IDS`,
/// `IDLE_STACK_TOPS`, `CpuStateArray`, …). Single-sourced from
/// [`shared::cpu::MAX_CPUS`] so the QEMU test harness enforces `-smp` against
/// the same ceiling (see `tools/src/qemu.rs`) — the two cannot diverge.
pub use shared::cpu::MAX_CPUS;

/// Number of CPUs detected at boot (BSP always id 0). Set during init.
pub static CPU_COUNT: AtomicUsize = AtomicUsize::new(1);

/// Maps kernel CPU index → hardware LAPIC APIC ID.
/// Populated by `detect_cpu_count()` from the MADT; index 0 is always the BSP.
pub static CPU_APIC_IDS: [core::sync::atomic::AtomicU32; MAX_CPUS] = [
    core::sync::atomic::AtomicU32::new(0),
    core::sync::atomic::AtomicU32::new(0),
    core::sync::atomic::AtomicU32::new(0),
    core::sync::atomic::AtomicU32::new(0),
];

/// Reverse map: APIC ID → kernel CPU index.  Initialised to 0xFF (= invalid).
/// Only 8-bit APIC IDs are supported (xAPIC).
pub static APIC_ID_TO_CPU_INDEX: [core::sync::atomic::AtomicU8; 256] = {
    // const-initialise all 256 entries to 0xFF
    const INVALID: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0xFF);
    [INVALID; 256]
};

/// Per-CPU syscall register save area. Only accessed by the current CPU.
///
/// Wrapped in `UnsafeCell` inside a local newtype (instead of `static mut`)
/// to make the per-CPU exclusive-access invariant explicit and avoid the
/// technically-UB `&mut` from `static mut` under Rust's aliasing model.
/// Safety: each CPU only ever accesses `CPU_STATES[my_cpu_id()]`.
pub struct CpuStateArray([core::cell::UnsafeCell<CpuState>; MAX_CPUS]);

// Safety: each CPU only ever accesses CPU_STATES[my_cpu_id()]. The indices are
// disjoint across CPUs, so concurrent reads/writes through UnsafeCell are sound.
unsafe impl Sync for CpuStateArray {}

pub static CPU_STATES: CpuStateArray = CpuStateArray([
    core::cell::UnsafeCell::new(CpuState { kernel_stack: 0, user_stack: 0, user_rip: 0, user_rflags: 0, fpu_scratch: [0; 512], active_mm_cr3: 0, pcid_gen: [0; 64], slice_end_tsc: 0, timer_armed_tsc: 0, no_preempt: 0, current_data: core::sync::atomic::AtomicPtr::new(core::ptr::null_mut()), self_cpu: 0, magic: crate::syscalls::CPU_STATE_MAGIC }),
    core::cell::UnsafeCell::new(CpuState { kernel_stack: 0, user_stack: 0, user_rip: 0, user_rflags: 0, fpu_scratch: [0; 512], active_mm_cr3: 0, pcid_gen: [0; 64], slice_end_tsc: 0, timer_armed_tsc: 0, no_preempt: 0, current_data: core::sync::atomic::AtomicPtr::new(core::ptr::null_mut()), self_cpu: 1, magic: crate::syscalls::CPU_STATE_MAGIC }),
    core::cell::UnsafeCell::new(CpuState { kernel_stack: 0, user_stack: 0, user_rip: 0, user_rflags: 0, fpu_scratch: [0; 512], active_mm_cr3: 0, pcid_gen: [0; 64], slice_end_tsc: 0, timer_armed_tsc: 0, no_preempt: 0, current_data: core::sync::atomic::AtomicPtr::new(core::ptr::null_mut()), self_cpu: 2, magic: crate::syscalls::CPU_STATE_MAGIC }),
    core::cell::UnsafeCell::new(CpuState { kernel_stack: 0, user_stack: 0, user_rip: 0, user_rflags: 0, fpu_scratch: [0; 512], active_mm_cr3: 0, pcid_gen: [0; 64], slice_end_tsc: 0, timer_armed_tsc: 0, no_preempt: 0, current_data: core::sync::atomic::AtomicPtr::new(core::ptr::null_mut()), self_cpu: 3, magic: crate::syscalls::CPU_STATE_MAGIC }),
]);

/// Flipped to `false` once `detect_cpu_count()` has finished populating
/// `APIC_ID_TO_CPU_INDEX`.  Before that point the only valid APIC ID is 0
/// (the BSP), so a 0xFF lookup result is expected and maps to CPU index 0.
/// After that point a 0xFF result means an unregistered APIC ID — a bug,
/// not an early-boot condition — and we must not silently return 0.
static BSP_EARLY_BOOT: AtomicBool = AtomicBool::new(true);

/// TEMP-DIAG (GOAL s3): address of the indexed `CpuState` cell, so the
/// FAULT-NOLOCK dump can compare it with the GS-relative cell that
/// `with_cpu_state` reads (a mismatch would mean install/take and the
/// fast path disagree about which cell belongs to this CPU). Delete with
/// the rest of the GOAL s3 traces.
pub fn cpu_state_addr(cpu: usize) -> usize {
    CPU_STATES.0[cpu].get() as usize
}

/// TEMP-DIAG (GOAL s3): `current_data` read from the indexed cell (not via
/// GS), paired with `cpu_state_addr` for the FAULT-NOLOCK identity check.
pub fn cpu_state_current_data(cpu: usize) -> usize {
    unsafe { (*CPU_STATES.0[cpu].get()).current_data.load(Ordering::Acquire) as usize }
}

/// TEMP-DIAG (tick-death hunt): (timer_armed_tsc, slice_end_tsc) of the
/// given CPU's CpuState, volatile cross-CPU read for the AP-side tick
/// watchdog (time.rs `tick_watch_cpu0`). Diagnostic only: a torn read
/// just mislabels the print. Delete after the hunt.
#[cfg(feature = "diag")]
pub fn cpu_state_timer_diag(cpu: usize) -> (u64, u64) {
    let idx = cpu.min(MAX_CPUS - 1);
    // SAFETY: CpuState cells are per-CPU statics; a racy volatile read
    // of two u64 fields from a peer CPU cannot tear into UB and is
    // read-only for us (same precedent as cpu_state_current_data).
    unsafe {
        let st = &*CPU_STATES.0[idx].get();
        (
            core::ptr::read_volatile(&st.timer_armed_tsc),
            core::ptr::read_volatile(&st.slice_end_tsc),
        )
    }
}

/// Per-CPU structure. Each core mutates only `CPUS[my_id]` except for reads of
/// other cores' `active`/wake state. Holds everything that is physically
/// per-CPU: TSS (rsp0), GDT (per-CPU TSS entry), and this core's
/// currently running thread.
pub struct CpuLocal {
    pub id: u32,
    pub tss: TaskStateSegment,
    pub gdt: Gdt,
    /// This core's running thread (replaces the global `CURRENT_THREAD`).
    pub current: Option<crate::tasks::ThreadHandle>,
    /// Stack used by an AP while parked (wake condition wait).
    pub idle_stack_top: u64,
    /// Dedicated IST stack for double faults on this core.
    pub df_stack_top: u64,
    /// Dedicated IST stacks for NMI / machine-check on this core.
    pub nmi_stack_top: u64,
    pub mc_stack_top: u64,
    /// Dedicated IST stack for #DB on this core: the debug handler must
    /// never run on a stack it is inspecting.
    pub db_stack_top: u64,
    /// Set once this core's GDT/TSS/IDT/timer are installed.
    pub active: AtomicBool,
    /// Process whose CR3 is loaded on this core (mirrors
    /// CpuState.active_mm_cr3); diagnostics/idle bookkeeping.
    pub active_proc: Option<alloc::sync::Arc<crate::sync::spinlock::SpinLock<crate::tasks::Process>>>,
    /// The `AsTlb` this core registered its `active_cpus` bit with.
    /// Kept apart from `active_proc` because one address space is named
    /// by several Processes (CLONE_VM siblings) and a Process can leave
    /// its AsTlb at exec: the bit must be cleared from the object it was
    /// set in, never from whatever the Process names later.
    pub active_as: Option<alloc::sync::Arc<crate::memory::space::AsTlb>>,
}

/// All-None until each core fills its slot in `ap_entry`.
pub static CPUS: [SpinLock<Option<CpuLocal>>; MAX_CPUS] = [
    SpinLock::named("CPUS[0]", None),
    SpinLock::named("CPUS[1]", None),
    SpinLock::named("CPUS[2]", None),
    SpinLock::named("CPUS[3]", None),
];

pub static IDLE_STACK_TOPS: [core::sync::atomic::AtomicU64; MAX_CPUS] =
    [const { core::sync::atomic::AtomicU64::new(0) }; MAX_CPUS];

/// Per-CPU prev_drop stash (Ferrite `pc.prev_drop` shape): the losing
/// prev's handle, stashed by the tick just before the RSP switch and
/// enqueued by `finish_switch` AFTER the switch (naked-handler hook),
/// so prev never becomes runnable while this CPU still executes on
/// prev's kernel stack (double-dispatch frame-corruption window,
/// `[framezero-mut] age=1` class). Lock-free: owner CPU is the only
/// writer and the hook consumer is the same CPU; the swap is the
/// synchronization. Established: smp.rs finish_switch (audit3 step 2).
static PREV_DROP: [core::sync::atomic::AtomicUsize; MAX_CPUS] =
    [const { core::sync::atomic::AtomicUsize::new(0) }; MAX_CPUS];

pub(crate) fn stash_prev(cpu: usize, t: crate::tasks::ThreadHandle) {
    let p = alloc::sync::Arc::into_raw(t) as usize;
    let old = PREV_DROP[cpu].swap(p, core::sync::atomic::Ordering::AcqRel);
    debug_assert!(old == 0, "prev_drop double-stash cpu={cpu}");
    if old != 0 {
        // SAFETY: old bits came from a previous stash_prev into_raw
        // on this CPU that was never consumed (bug path); dropping
        // balances the raw refcount. The thread itself stays alive
        // via the process thread map.
        drop(unsafe {
            alloc::sync::Arc::from_raw(old as *const SpinLock<crate::tasks::Thread>)
        });
    }
}

/// Per-CPU parked-thread stash (post-switch park commit). A tick that
/// parks its current thread leaves it in ST_RUNNING -- the sched_state
/// CAS to SLEEPING is deferred -- stashes the handle here, and only
/// `finish_switch` (running after `mov rsp` left that thread's kernel
/// stack) performs the CAS or requeues it when a wake raced. While the
/// handle is stashed the thread stays RUNNING, so a waker can only set
/// WAKE_PENDING (enqueue's RUNNING arm), never link it Runnable: no
/// peer can dispatch a stack this CPU is still executing on.
/// Lock-free: the owner CPU writes, the same CPU consumes after the
/// switch; the swap is the synchronization. Depth-1 invariant like
/// PREV_DROP: every filler diverges through a finish_switch hook.
static PARK_DROP: [core::sync::atomic::AtomicUsize; MAX_CPUS] =
    [const { core::sync::atomic::AtomicUsize::new(0) }; MAX_CPUS];

pub(crate) fn stash_park(cpu: usize, t: crate::tasks::ThreadHandle) {
    let p = alloc::sync::Arc::into_raw(t) as usize;
    let old = PARK_DROP[cpu].swap(p, core::sync::atomic::Ordering::AcqRel);
    debug_assert!(old == 0, "park_drop double-stash cpu={cpu}");
    if old != 0 {
        // SAFETY: as stash_prev -- an unconsumed stash from a lost
        // commit (bug path); dropping balances the raw refcount.
        drop(unsafe {
            alloc::sync::Arc::from_raw(old as *const SpinLock<crate::tasks::Thread>)
        });
    }
}

/// Per-CPU dead-thread drop stash (I1 abandoned-frame leak fix):
/// the exit funnel diverges off the dying thread's own kernel stack
/// via `switch_to_stack_and_iretq`/`cpu_idle_loop`, abandoning its
/// frame without unwinding, so the funnel's `ThreadHandle` clone
/// would never drop -- pinning the `Thread` (and its `process` Arc,
/// hence `Process::drop`/address-space teardown) forever. The funnel
/// `into_raw`s the handle here instead and `finish_switch` drops it
/// once this CPU runs on a different stack (next thread's or idle).
/// Separate slot from PREV_DROP: that slot's empty invariant is
/// tick-owned (runnable prev), this one is exit-funnel-owned (dead
/// victim); conflating them risks a lost requeue. Depth-1 invariant:
/// the slot is empty whenever a funnel stashes, because every filler
/// diverges through a `finish_switch` hook (iretq asm, naked time
/// handlers, idle entry).
/// Per-CPU ring of stashed dying-thread handles (see `stash_dead`).
/// One slot could not represent nested exit funnels safely: the CAS-loser
/// used to drop inline on the argument that its thread's stack was idle,
/// and the guarded-stack arena then caught exactly that drop executing on
/// its own stack. A ring drains entirely in `finish_switch`, off every
/// victim's stack.
const DEAD_RING: usize = 4;
static DEAD_DROP: [[core::sync::atomic::AtomicUsize; DEAD_RING]; MAX_CPUS] =
    [const { [const { core::sync::atomic::AtomicUsize::new(0) }; DEAD_RING] }; MAX_CPUS];
static DEAD_IDX: [core::sync::atomic::AtomicUsize; MAX_CPUS] =
    [const { core::sync::atomic::AtomicUsize::new(0) }; MAX_CPUS];

/// Stash a dying thread's handle for post-switch drop (see
/// DEAD_DROP). Never drop the victim here on the depth-1 path: the
/// victim IS the thread whose kernel stack is executing.
pub(crate) fn stash_dead(t: crate::tasks::ThreadHandle) {
    let cpu = current_cpu_id() as usize;
    let p = alloc::sync::Arc::into_raw(t) as usize;
    let slot = DEAD_IDX[cpu].fetch_add(1, core::sync::atomic::Ordering::AcqRel) % DEAD_RING;
    let old = DEAD_DROP[cpu][slot].swap(p, core::sync::atomic::Ordering::AcqRel);
    if old != 0 {
        // Ring overflow (nested funnels beyond DEAD_RING): dropping the
        // oldest inline could free a stack that is executing, so leak it
        // loudly instead - bounded by funnel depth, and a bug if it fires.
        crate::dprintln!("[dead-drop] ring overflow: leaking one stashed thread handle");
    }
}

/// Post-switch prev requeue (Ferrite `finish_switch`): runs on the
/// NEXT thread's stack (naked-handler hook between `mov rsp,rax` and
/// the first pop, exit-funnel hook, or idle-entry flush). Consumes
/// the stash exactly once; enqueues prev Runnable (preempt CAS in
/// enqueue consumes WAKE_PENDING and grants deadline/lag clamp).
/// Dead prev: handle drops here (stack freed on a live stack).
/// Also drains DEAD_DROP (I1): the exit funnel's dying-thread handle
/// drops here, off the victim's stack. The dead drain must run even
/// when no prev was stashed, so neither arm early-returns past it.
#[unsafe(no_mangle)]
pub(crate) extern "C" fn finish_switch() {
    let cpu = current_cpu_id() as usize;
    let p = PREV_DROP[cpu].swap(0, core::sync::atomic::Ordering::AcqRel);
    if p != 0 {
        // SAFETY: p came from stash_prev's into_raw on this CPU.
        let h = unsafe { alloc::sync::Arc::from_raw(p as *const SpinLock<crate::tasks::Thread>) };
        if crate::sched_rq::state_of(&h) != crate::sched_rq::ST_DEAD {
            crate::sched::rq_push(cpu, &h, true);
        }
        // Dead prev: h drops at scope end, on this live stack.
    }
    // Park commit (see stash_park): this CPU has left the parked thread's
    // kernel stack, so the RUNNING->SLEEPING CAS (or the requeue of a
    // wake that raced it) can no longer hand a live stack to a peer.
    let k = PARK_DROP[cpu].swap(0, core::sync::atomic::Ordering::AcqRel);
    if k != 0 {
        // SAFETY: k came from stash_park's into_raw on this CPU; the swap
        // claims sole ownership of that raw ref, and no other CPU can be
        // executing on the parked thread's stack any more.
        let hp = unsafe { alloc::sync::Arc::from_raw(k as *const SpinLock<crate::tasks::Thread>) };
        let st = crate::sched_rq::state_of(&hp);
        let oc = crate::sched_rq::on_cpu_of(&hp);
        if st == crate::sched_rq::ST_DEAD {
            // Purge owns the reap; the handle drops here on a live stack.
        } else if st == crate::sched_rq::ST_RUNNING {
            if oc == crate::sched_rq::OC_WAKE_PENDING {
                // Wake raced the park: consume WAKE_PENDING and link
                // (preempt CAS: RUNNING -> RUNNABLE).
                crate::sched::rq_push(cpu, &hp, true);
            } else {
                match crate::sched_rq::try_sleep(&hp) {
                    // Slept: it stays in its wait queue as SLEEPING.
                    0 => {}
                    // Raced wake (WAKE_PENDING) or DEAD: link the woken
                    // thread; a dead one is not requeued.
                    1 => {
                        if crate::sched_rq::state_of(&hp) != crate::sched_rq::ST_DEAD {
                            crate::sched::rq_push(cpu, &hp, true);
                        }
                    }
                    // Already Runnable/Sleeping: another path owns it.
                    _ => {}
                }
            }
        }
    }
    let mut drained = 0usize;
    for d_slot in DEAD_DROP[cpu].iter() {
    let d = d_slot.load(core::sync::atomic::Ordering::Acquire);
    if d != 0 {
        // finish_switch is *documented* to run off the victim's stack, but
        // a timer tick can re-enter the exit path and drain here while
        // still executing ON the victim's stack (proven by the
        // [panic-bt] chain timer_interrupt_handler -> exit_thread_internal
        // -> finish_switch -> Thread::drop -> free_kernel_stack, reproduced
        // by coh_lifetime_probe). Dropping the last handle then frees the
        // stack under our own feet. Leave it stashed for a later, safe
        // drain instead. try_lock only: a busy Thread is skipped too.
        let total = (crate::tasks::KERNEL_STACK_SIZE + crate::tasks::STACK_GUARD_SLACK) as u64;
        let rsp = crate::arch::x86_64::cpu::read_rsp();
        let top = unsafe {
            (*(d as *const SpinLock<crate::tasks::Thread>))
                .try_lock()
                .map(|g| g.kernel_stack_top)
        };
        if let Some(top) = top {
            if top > rsp && rsp >= top.saturating_sub(total) {
                continue;
            }
        }
        let d = d_slot.swap(0, core::sync::atomic::Ordering::AcqRel);
        if d != 0 {
        drained += 1;
        // SAFETY: d came from stash_dead's into_raw on this CPU; the
        // swap claims sole ownership of that raw ref (paired
        // into_raw/from_raw), and the check above proved this CPU is
        // not executing on the victim's kernel stack, so Thread::drop
        // freeing it (and Process::drop destroying its AS) is safe.
        drop(unsafe {
            alloc::sync::Arc::from_raw(d as *const SpinLock<crate::tasks::Thread>)
        });
        }
    }
    }
    if drained != 0 {
        // R2 (artifacts/heap-oom-rca): the exit funnel's mm read hold is
        // gone by now and this runs on a live stack with no locks held,
        // so tear down any address space Process::drop had to defer into
        // DEFERRED_DESTROY instead of leaving it to the idle loop (which
        // never runs while every CPU stays runnable). Bounded by the
        // queue: normally empty, so this costs one lock/unlock of it per
        // exiting thread. The idle loop drains the rest (writebacks,
        // retire watch).
        crate::memory::space::drain_deferred_destroy_on_exit();
    }
}

/// TEMP-DIAG framezero watchpoint: DR0/DR1 armed on a victim saved
/// frame's rip (+120) / cs (+128) slots when the csum ring first
/// detects mutation; programmed per-CPU at tick entry; #DB handler
/// (interrupts.rs) prints the writer RIP and disarms via wp_disarm.
/// Rip/cs slots only: GPR slots are legitimately rewritten by every
/// tick's own pushes. Delete after the FF frame-corruption audit.
static WP_ARMED: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
#[allow(dead_code)]
static WP_SP: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
#[allow(dead_code)]
static WP_PROG: [core::sync::atomic::AtomicBool; MAX_CPUS] =
    [const { core::sync::atomic::AtomicBool::new(false) }; MAX_CPUS];

/// Whether the framezero TEMP-DIAG watchpoint currently owns the debug
/// registers (see WP_ARMED). PF-SNAP must not arm while it does.
#[allow(dead_code)]
pub(crate) fn framezero_wp_armed() -> bool {
    WP_ARMED.load(core::sync::atomic::Ordering::Relaxed)
}

pub(crate) fn wp_disarm() {
    WP_ARMED.store(false, core::sync::atomic::Ordering::Release);
}

#[cfg(feature = "diag")]
fn wp_program(sp: u64) {
    // SAFETY: the TEMP-DIAG watchpoint code owns this CPU's debug
    // registers (see WP_ARMED); `sp` is the live saved frame watched.
    unsafe {
        crate::arch::x86_64::debug::arm_frame_watchpoints(sp);
    }
}

/// TEMP-DIAG stack-write watchdog (Part B): arm DR2/DR3 as 8-byte WRITE
/// watchpoints on the incoming thread's iretq-frame RIP (sp+120) / CS
/// (sp+128) slots. Any write to the live saved kernel RIP/CS on this
/// thread's own stack -- including a self-clobber of the return target --
/// raises #DB, which names the writer RIP/CPU/TID via `[wp-hit]`.
///
/// DR2/DR3 are used (not DR0/DR1) so ptrace's execute breakpoint
/// (`set_hw_breakpoint` on DR0) and the framezero watchpoint
/// (`arm_frame_watchpoints` on DR0/DR1) are not clobbered. DR7 is
/// read-modify-written so existing breakpoint enables survive.
///
/// Programs this CPU's debug registers for the stack `h` is about to run
/// on; `save_debug_regs_of_current`/`write_hw_breakpoints` carry the
/// armed state across context switches, and every re-install reprograms
/// it, so migration across CPUs is covered.
///
/// # Safety
/// Debug registers are per-CPU privileged state owned by the dispatch
/// path (IRQs disabled, no lock held across the asm).
#[cfg(feature = "diag")]
pub(crate) fn wp_program_stack(sp: u64) {
    // Intel SDM Vol. 3B §17.2.4 DR7 layout:
    //   L2 = bit 4, L3 = bit 6
    //   RW2 = bits 25:24 (0b01 = write), LEN2 = bits 27:26 (0b10 = 8 bytes)
    //   RW3 = bits 29:28 (0b01 = write), LEN3 = bits 31:30 (0b10 = 8 bytes)
    // (The previous mask set bit 13 = GD, raising #DB BD traps on every mov DRx.)
    const STACK_WP_EN: u64 =
        (1u64 << 4) | (1u64 << 6) | // L2, L3 local enable
            (0b01u64 << 24) | (0b01u64 << 28) | // RW2, RW3 = write only
            (0b10u64 << 26) | (0b10u64 << 30); // LEN2, LEN3 = 8 bytes
    unsafe {
        let (d0, d1, mut d2, mut d3, mut d7) =
            crate::arch::x86_64::debug::read_hw_breakpoints();
        d2 = sp + 120;
        d3 = sp + 128;
        d7 |= STACK_WP_EN;
        crate::arch::x86_64::debug::write_hw_breakpoints(d0, d1, d2, d3, d7);
    }
}

/// TEMP-DIAG lost-thread scan (CPU0 tick, every ~4096 ticks): names
/// threads that can never run again as-is -- NEW (never dispatched),
/// Runnable-but-unlinked and current nowhere (lost enqueue/prev),
/// or Sleeping past its timer-wheel deadline (lost wake). try_lock
/// only (tick holds CPUS[0] via cpu_slot); data_ptr reads (diag).
#[cfg(feature = "diag")]
fn diag_scan_lost_threads(tick_current: u64) {
    use core::sync::atomic::Ordering::Relaxed;
    static LAST: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
    let now = crate::time::TICKS.load(Relaxed) as u64;
    if now < LAST.load(Relaxed).wrapping_add(4096) {
        return;
    }
    LAST.store(now, Relaxed);
    let Some(table) = crate::tasks::PROCESS_TABLE.try_lock() else {
        return;
    };
    let procs: alloc::vec::Vec<_> = table.values().cloned().collect();
    drop(table);
    let mut currents: [u64; MAX_CPUS] = [u64::MAX; MAX_CPUS];
    currents[0] = tick_current; // own slot is held by the tick; try_lock would fail
    for ci in 0..MAX_CPUS {
        if let Some(slot) = CPUS[ci].try_lock() {
            if let Some(c) = slot.as_ref().and_then(|cl| cl.current.as_ref()) {
                currents[ci] = unsafe { &*c.data_ptr() }.id;
            }
        }
    }
    static NPRINT: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
    for p in procs {
        if NPRINT.load(Relaxed) >= 32 {
            break;
        }
        let (pid, threads) = {
            let Some(g) = p.try_lock() else { continue };
            (g.pid, g.threads.values().cloned().collect::<alloc::vec::Vec<_>>())
        };
        if pid == 0 {
            continue; // kernel idle/boot threads: not lost-thread material
        }
        let nthreads = threads.len();
        for h in threads {
            if NPRINT.load(Relaxed) >= 32 {
                break;
            }
            // SAFETY: diag reads via data_ptr; holder handles cloned.
            let g = unsafe { &*h.data_ptr() };
            let st = g.sched_state.load(Relaxed) & 0xff;
            let pbname = match &g.pending_block {
                Some(crate::tasks::PendingBlock::Keyboard) => "keyboard",
                Some(crate::tasks::PendingBlock::ChildWait) => "childwait",
                Some(crate::tasks::PendingBlock::PipeWait) => "pipe",
                Some(crate::tasks::PendingBlock::PipeWaitDeadline { .. }) => "pipe-dl",
                Some(crate::tasks::PendingBlock::Futex { .. }) => "futex",
                Some(crate::tasks::PendingBlock::EpollWait { .. }) => "epoll",
                Some(crate::tasks::PendingBlock::SocketWait { .. }) => "socket",
                Some(crate::tasks::PendingBlock::Input { .. }) => "input",
                Some(crate::tasks::PendingBlock::JobControl) => "jobctl",
                Some(crate::tasks::PendingBlock::Sleep { .. }) => "sleep",
                Some(crate::tasks::PendingBlock::Syncobj { .. }) => "syncobj",
                Some(crate::tasks::PendingBlock::VirtgpuFence { .. }) => "vgpu-fence",
                Some(crate::tasks::PendingBlock::IoWait { .. }) => "iowait",
                Some(crate::tasks::PendingBlock::VforkWait) => "vfork",
                Some(crate::tasks::PendingBlock::KpiMutex { .. }) => "kpi-mutex",
                None => "-",
            };
            // Stuck-sleeping tracking: same tid Sleeping across
            // scans spanning >12000 ticks (~12s) with a pending
            // block = lost wakeup (leader in waitpid whose child
            // exit wake never lands, timer wheel miss, ...).
            let mut stuck = false;
            if st == crate::sched_rq::ST_SLEEPING && g.pending_block.is_some() {
                static STUCK_TID: [core::sync::atomic::AtomicU64; 64] =
                    [const { core::sync::atomic::AtomicU64::new(0) }; 64];
                static STUCK_SINCE: [core::sync::atomic::AtomicU64; 64] =
                    [const { core::sync::atomic::AtomicU64::new(0) }; 64];
                static STUCK_NEXT: core::sync::atomic::AtomicUsize =
                    core::sync::atomic::AtomicUsize::new(0);
                let mut slot: Option<usize> = None;
                for i in 0..64 {
                    if STUCK_TID[i].load(Relaxed) == g.id {
                        slot = Some(i);
                        break;
                    }
                }
                match slot {
                    Some(i) => {
                        let since = STUCK_SINCE[i].load(Relaxed);
                        if since != u64::MAX && now >= since.wrapping_add(12000) {
                            stuck = true;
                            STUCK_SINCE[i].store(u64::MAX, Relaxed);
                        }
                    }
                    None => {
                        let i = STUCK_NEXT.fetch_add(1, Relaxed) % 64;
                        STUCK_TID[i].store(g.id, Relaxed);
                        STUCK_SINCE[i].store(now, Relaxed);
                    }
                }
            }
            let why: Option<&str> = if st == crate::sched_rq::ST_NEW {
                Some("NEW")
            } else if st == crate::sched_rq::ST_RUNNABLE
                && !g.rb.in_tree
                && !currents.contains(&g.id)
            {
                Some("RUNNABLE-UNLINKED")
            } else if st == crate::sched_rq::ST_RUNNING
                && !g.rb.in_tree
                && !currents.contains(&g.id)
            {
                Some("RUNNING-LOST")
            } else if stuck {
                Some("STUCK-SLEEPING")
            } else if st == crate::sched_rq::ST_SLEEPING {
                match &g.pending_block {
                    Some(pb) => match pb.deadline() {
                        Some(d) if d != u64::MAX && d <= now => Some("SLEEPING-PAST-DEADLINE"),
                        _ => None,
                    },
                    None => None,
                }
            } else {
                None
            };
            if let Some(why) = why {
                NPRINT.fetch_add(1, Relaxed);
                crate::dprintln!(
                    "[lost-scan] {} pid={} tid={} vr={} in_tree={} pending={} last_syscall={}",
                    why, pid, g.id, g.vruntime, g.rb.in_tree, pbname, g.last_syscall_nr
                );
                if why == "STUCK-SLEEPING" {
                    // Discriminators: still queued? zombie child present?
                    let in_q = {
                        let hit = |q: &SpinLock<alloc::collections::VecDeque<crate::tasks::ThreadHandle>>| {
                            q.try_lock().map_or(false, |qq| {
                                qq.iter().any(|t| unsafe { &*t.data_ptr() }.id == g.id)
                            })
                        };
                        match pbname {
                            "childwait" => hit(&crate::tasks::CHILD_WAIT_QUEUE),
                            "pipe" | "pipe-dl" => hit(&crate::tasks::PIPE_WAIT_QUEUE),
                            "futex" => hit(&crate::tasks::FUTEX_WAIT_QUEUE),
                            "epoll" => hit(&crate::tasks::PIPE_WAIT_QUEUE),
                            "input" => hit(&crate::tasks::INPUT_WAIT_QUEUE),
                            "keyboard" => hit(&crate::tasks::KEYBOARD_WAIT_QUEUE),
                            "syncobj" => hit(&crate::tasks::SYNCOBJ_WAIT_QUEUE),
                            "vfork" => hit(&crate::tasks::VFORK_WAIT_QUEUE),
                            _ => false,
                        }
                    };
                    let zombie_kids = p.try_lock().map_or(-1i64, |pg| {
                        pg.children
                            .iter()
                            .filter(|c| {
                                c.try_lock()
                                    .map_or(false, |cg| cg.status == crate::tasks::ProcessStatus::Zombie)
                            })
                            .count() as i64
                    });
                    crate::dprintln!(
                        "[lost-scan2] tid={} in_queue={} zombie_children={} proc_threads={}",
                        g.id, in_q, zombie_kids, nthreads
                    );
                }
            }
        }
    }
}

/// Bumps when a runnable thread is pushed to the shared queue and an AP is
/// parked. APs park on this condition rather than busy-polling the queue.
pub static RUNNABLE_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Sequence lock for the TLB-shootdown payload below (`ADDR`/`ALL`/
/// `END`/`PML4`/`PCID`/`GEN`). Even = a published snapshot, odd = a
/// writer (`shootdown_common`, the only holder of TLB_SHOOTDOWN_LOCK)
/// is mid-publish. The round id is `seq >> 1`: one round per completed
/// publish, so payload and round id share a single source of truth and
/// a handler can never pair one round's range with another round's
/// generation (coherence audit F2/F7).
pub static TLB_SD_SEQ: AtomicU64 = AtomicU64::new(0);

/// Target page address for cross-core TLB shootdown IPI.
/// Written by the initiating core before sending IPIs; read by each target
/// core's IPI handler to know which address to `invlpg`.
pub static TLB_SHOOTDOWN_ADDR: AtomicU64 = AtomicU64::new(0);

/// When true, target cores flush their entire TLB (reload CR3) instead of
/// `invlpg`-ing a single address. Used by `flush_tlb_all_cores`.
pub static TLB_SHOOTDOWN_ALL: AtomicBool = AtomicBool::new(false);

/// Number of target cores that have acknowledged the shootdown.
/// The initiating core waits until this equals `TLB_SHOOTDOWN_EXPECTED`.
pub static TLB_SHOOTDOWN_ACKS: AtomicUsize = AtomicUsize::new(0);

/// Round-tagged sticky per-CPU ack bits for the current shootdown
/// round: high 32 bits = the round id (`TLB_SD_SEQ >> 1`) the bits
/// belong to, low 32 bits = one bit per CPU. A handler sets its bit
/// only while the tag still names the round whose range it flushed, so
/// a late handler from a timed-out round can never satisfy a later
/// round's wait (coherence audit F2). Completion = tag == this round
/// AND (bits & targets) == targets. Bits are cleared (and the tag
/// replaced) only when a NEW shootdown starts (under
/// TLB_SHOOTDOWN_LOCK), never by resends: the sticky property that
/// fixed the ffh_v32/v33 livelock is preserved.
pub static TLB_SHOOTDOWN_ACK_BITS: AtomicU64 = AtomicU64::new(0);

/// Per-CPU round whose flush step the 0xFE handler last completed
/// (monotonic; 0 = none yet). Written by [`sd_note_served`] right after
/// the handler's flush, read by the timeout dump and by later handler
/// invocations.
///
/// This is delivery evidence -- "this CPU took the IPI and ran the flush
/// for round N" -- never an ack substitute: round completion is still
/// judged only from `TLB_SHOOTDOWN_ACK_BITS`. Paired with `SD_LAST_ROUND`
/// (interrupts.rs, the round whose payload was *read*) it separates the
/// two shapes a timeout can have: served == read == round-1 means the IPI
/// for the timing-out round was never taken (IF=0 delivery block), while
/// read == round with a missing ack bit would mean the ack itself was
/// lost -- a state the round tag makes unreachable while the round is
/// live, and this counter is what proves it in a dump.
pub static SD_SERVED_ROUND: [AtomicU64; MAX_CPUS] =
    [const { AtomicU64::new(0) }; MAX_CPUS];

/// Record that `cpu` completed the flush step for `round`. Monotonic max:
/// a duplicate IPI for an older round can never move it backwards.
pub fn sd_note_served(cpu: usize, round: u64) {
    if cpu < MAX_CPUS {
        SD_SERVED_ROUND[cpu].fetch_max(round, Ordering::Release);
    }
}

/// Last round whose flush step completed on `cpu` (0 = none).
pub fn sd_served_round(cpu: usize) -> u64 {
    if cpu < MAX_CPUS {
        SD_SERVED_ROUND[cpu].load(Ordering::Acquire)
    } else {
        0
    }
}

/// Number of cores expected to acknowledge (all cores except the initiator).
pub static TLB_SHOOTDOWN_EXPECTED: AtomicUsize = AtomicUsize::new(0);

/// Bitmask of CPUs that have actually come online: bit 0 set in
/// `init_bsp`, AP bits set in `ap_entry` just before `active`.
/// `CPU_COUNT` counts MADT entries even for an AP that never booted
/// (`boot_aps` marks it unusable but leaves the count untouched), so
/// masks built from the count alone target a CPU that can never ack.
/// `shootdown_common` filters targets by this mask (skipped when 0,
/// i.e. before `init_bsp`). There is no CPU-offline path; the only
/// clearer after boot is the panic handler clearing its own CPU's bit
/// before halting forever, which the shootdown timeout path uses as
/// positive halt evidence (see `dump_shootdown_targets`).
pub static CPU_ONLINE_MASK: AtomicU64 = AtomicU64::new(0);

/// Per-CPU liveness heartbeat: bumped on every `timer_tick_on_core`
/// entry (before the `no_preempt` early return) and every
/// `cpu_idle_loop_inner` iteration. It is an IF=0 detector, NOT a
/// liveness oracle: a live CPU taking interrupts advances it at least
/// every tick (~1 ms), but a live CPU in a long IF=0 section freezes it
/// while a CPU wedged with IF=1 keeps ticking. The shootdown timeout
/// path uses it only as EVIDENCE in its diagnostic dump (progress since
/// IPI send / confirmation window); the proceed-vs-panic decision is
/// keyed on `CPU_ONLINE_MASK` (cleared by the panic handler), not on
/// heartbeat equality (coherence audit F6).
pub static CPU_HEARTBEATS: [AtomicU64; MAX_CPUS] =
    [const { AtomicU64::new(0) }; MAX_CPUS];

/// Per-CPU `TICKS` at the last `int 0x81` entry (`u64::MAX` = none since
/// boot). Recorded by `timer_tick_on_core_inner` on the yield path (the
/// naked shim already discriminates it), printed by
/// `dump_shootdown_targets`. A frozen heartbeat plus a large
/// `now - YIELD_ENTER_TICK` names a CPU that has been sitting inside (or
/// just after) the yield path for that long, instead of only "IF=0
/// somewhere" (YIELD-WEDGE-RCA). TICKS is CPU0-driven; when CPU0 itself
/// is the stuck target the age is a lower bound.
pub static YIELD_ENTER_TICK: [AtomicU64; MAX_CPUS] =
    [const { AtomicU64::new(u64::MAX) }; MAX_CPUS];

/// Interrupted RIP saved with [`YIELD_ENTER_TICK`]: where the yielding
/// thread was when it executed `int 0x81` (for the mm-lock controlled
/// reschedule, inside `tasks/mm_lock.rs`).
pub static YIELD_ENTER_RIP: [AtomicU64; MAX_CPUS] =
    [const { AtomicU64::new(0) }; MAX_CPUS];

/// Saved-frame RIP of the thread this CPU iretq'd into from the last
/// `int 0x81` dispatch (0 = the handler returned to the yielder itself).
/// Set at the dispatch tails; names the handoff target when a yield
/// never comes back.
pub static YIELD_TARGET_RIP: [AtomicU64; MAX_CPUS] =
    [const { AtomicU64::new(0) }; MAX_CPUS];

/// PCID shootdown payload (Ferrite SD_* globals): target phys PML4
/// (0 = legacy all-CPU flush), pcid/tgen for slot refresh, end addr.
pub static TLB_SD_PML4: AtomicU64 = AtomicU64::new(0);
pub static TLB_SD_END: AtomicU64 = AtomicU64::new(0);
pub static TLB_SD_PCID: core::sync::atomic::AtomicU16 = core::sync::atomic::AtomicU16::new(0);
pub static TLB_SD_GEN: AtomicU64 = AtomicU64::new(0);

/// Round whose payload is current and whose IPIs are outstanding
/// (0 = no round in flight). `shootdown_common` stores it after
/// `sd_publish` and before sending the IPIs, and clears it at its tail
/// while `TLB_SHOOTDOWN_LOCK` is still held: an NMI that reads a non-zero
/// value therefore attributes the payload fields to exactly that round
/// (it re-checks before using them), and a round can never be republished
/// underneath it. Read only by [`nmi_shootdown_recover`].
pub static SD_IN_FLIGHT: AtomicU64 = AtomicU64::new(0);

/// Per-CPU "owed flush" bits, one per PCID (4096 ids -> 64 words).
/// Bit p on CPU c means c may still hold TLB entries for PCID p that no
/// shootdown flushed: a round targeting c hit TIMEOUT-PROCEED and c
/// never serviced it. While set, the IPI handler refuses to mark p's
/// `pcid_gen` slot clean and `switch_mm_locked` refuses a NOFLUSH load
/// for p; the bit is cleared only by the flushing CR3 load that
/// actually invalidates p's entries. Without this, a late IPI from the
/// timed-out round is serviced against a LATER round's payload, marks
/// the slot clean at the later generation, and the missed range stays
/// stale with no future flushing load (coherence audit F2).
static TLB_SD_DIRTY: [[AtomicU64; 64]; MAX_CPUS] =
    [const { [const { AtomicU64::new(0) }; 64] }; MAX_CPUS];

/// Mark `cpu`'s PCID `pcid` dirty (see TLB_SD_DIRTY). No-op for the
/// untagged kernel context: pcid 0 always takes a flushing CR3 load.
fn sd_dirty_set(cpu: usize, pcid: u16) {
    if pcid == 0 || cpu >= MAX_CPUS || (pcid as usize) >= 4096 {
        return;
    }
    TLB_SD_DIRTY[cpu][(pcid as usize) >> 6]
        .fetch_or(1u64 << (pcid & 63), Ordering::AcqRel);
}

/// True iff `cpu`'s PCID `pcid` is dirty: the handler must not mark its
/// slot clean and `switch_mm_locked` must not NOFLUSH it.
pub fn sd_dirty_test(cpu: usize, pcid: u16) -> bool {
    if pcid == 0 || cpu >= MAX_CPUS || (pcid as usize) >= 4096 {
        return false;
    }
    TLB_SD_DIRTY[cpu][(pcid as usize) >> 6].load(Ordering::Acquire)
        & (1u64 << (pcid & 63))
        != 0
}

/// Clear `cpu`'s PCID `pcid` dirty bit. Only valid together with the
/// flushing CR3 load that invalidates the PCID's entries.
fn sd_dirty_clear(cpu: usize, pcid: u16) {
    if pcid == 0 || cpu >= MAX_CPUS || (pcid as usize) >= 4096 {
        return;
    }
    TLB_SD_DIRTY[cpu][(pcid as usize) >> 6]
        .fetch_and(!(1u64 << (pcid & 63)), Ordering::AcqRel);
}

// ── NMI-assisted shootdown recovery (IF0-WEDGE-RCA handoff H3) ──────────────
//
// A target stuck in a long IF=0 section never takes the fixed 0xFE
// shootdown IPI, and the timeout policy panics once the confirmation
// window expires (coherence audit F6). NMI is the one interrupt
// RFLAGS.IF cannot block, so the timeout path hands the remaining
// targets to it: the NMI handler flushes the interrupted context and
// marks the round's PCID dirty on that CPU, and the initiator proceeds
// under the H4 leak policy (never free frames under a possibly-stale
// entry). The 0xFE ack protocol is untouched.

/// Per-CPU count of NMIs that performed shootdown recovery
/// ([`nmi_shootdown_recover`]). The initiator snapshots it before sending
/// the recovery NMIs and waits for each target's value to change: any NMI
/// taken while a round is in flight performs the same recovery, so
/// advancement -- not the sender's identity -- is the evidence.
pub static NMI_SEEN: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// RIP interrupted by the last recovery NMI on each CPU (diag: names the
/// IF=0 context in a timeout report).
pub static NMI_ENTER_RIP: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// RFLAGS interrupted by the last recovery NMI on each CPU (diag: bit 9 is
/// IF, so an IF=0 target is visible directly).
pub static NMI_ENTER_FLAGS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

/// Recovery NMIs sent to unacked targets.
pub static NMI_SHOOTDOWN_SENT: AtomicU64 = AtomicU64::new(0);
/// Recovery NMIs that completed the flush + dirty step on their target.
pub static NMI_SHOOTDOWN_SEEN: AtomicU64 = AtomicU64::new(0);
/// Timeout rounds that proceeded because every unacked target's NMI ran.
pub static NMI_SHOOTDOWN_RECOVERED: AtomicU64 = AtomicU64::new(0);
/// Timeout rounds that panicked because at least one target's NMI did not run.
pub static NMI_SHOOTDOWN_PANICKED: AtomicU64 = AtomicU64::new(0);

/// NMI-context half of the shootdown timeout handoff: if a round is in
/// flight, flush this CPU's running context and mark the round's PCID
/// dirty here. Lock-free by construction -- atomics, a CR3 reload and a
/// LAPIC ID read only: no spinlock, no allocation, no print -- because the
/// NMI can interrupt any context, including one holding
/// `TLB_SHOOTDOWN_LOCK` or `FRAME_ALLOCATOR`. Returns true when it
/// performed the recovery; the NMI handler then skips its own, much
/// slower, diagnostic dump.
///
/// Why the initiator may proceed on this: the CR3 reload invalidates the
/// running context's TLB entries (a superset of the round's range when the
/// running mm is the payload's), and the dirty bit guarantees a possibly
/// still-stale PCID is never reused NOFLUSH until its own flushing CR3
/// load (switch_mm_locked). Frames are still leaked by the initiator
/// (audit H4): an NMI cannot prove the target was running the payload mm,
/// and a dirty slot does not stop the target from touching entries cached
/// before the flush.
pub fn nmi_shootdown_recover(rip: u64, flags: u64) -> bool {
    let round = SD_IN_FLIGHT.load(Ordering::Acquire);
    if round == 0 {
        return false;
    }
    let pcid = TLB_SD_PCID.load(Ordering::Relaxed);
    // The round may have finished (and a new payload been published)
    // between the marker read and the payload read: then the payload is
    // not attributable. The newer round recovers on its own timeout.
    if SD_IN_FLIGHT.load(Ordering::Acquire) != round {
        return false;
    }
    let cpu = current_cpu_id() as usize;
    // Flush the running context. With the running mm this is a superset of
    // the round's range; with any other mm it is harmless.
    // reloads the running CR3 with its own PCID tag; no locks
    // involved, valid from NMI context.
    Current::flush_all();
    // Conservative dirty mark: the round's PCID may still hold stale
    // entries on this CPU -- the flushed context need not be sd.pml4
    // (active_mm_cr3 and CR3 are updated non-atomically across a switch,
    // so a lock-free read cannot prove they match). Never mark the slot
    // clean from an NMI: that needs the round's own flushing load, which
    // only a switch performs.
    sd_dirty_set(cpu, pcid);
    if cpu < MAX_CPUS {
        NMI_ENTER_RIP[cpu].store(rip, Ordering::Relaxed);
        NMI_ENTER_FLAGS[cpu].store(flags, Ordering::Relaxed);
        // Release: the initiator's Acquire load must observe the dirty
        // mark above before it proceeds.
        NMI_SEEN[cpu].fetch_add(1, Ordering::Release);
        NMI_SHOOTDOWN_SEEN.fetch_add(1, Ordering::Relaxed);
    }
    true
}

/// One-line NMI-shootdown recovery counters (`[nmi-shootdown]`).
/// debugcon only: called from the timeout path, where serial may be held
/// by exactly the wedged target.
pub fn dump_nmi_shootdown_stats(label: &str) {
    crate::dprintln!(
        "[nmi-shootdown] {} sent={} seen={} recovered={} panicked={}",
        label,
        NMI_SHOOTDOWN_SENT.load(Ordering::Relaxed),
        NMI_SHOOTDOWN_SEEN.load(Ordering::Relaxed),
        NMI_SHOOTDOWN_RECOVERED.load(Ordering::Relaxed),
        NMI_SHOOTDOWN_PANICKED.load(Ordering::Relaxed),
    );
}

/// Best-effort serial mirror from the shootdown timeout path: never blocks.
/// The target being recovered is by definition wedged in an IF=0 section and
/// may itself hold `COM1_PORT` (a print is an IF=0 spinlock section), so a
/// blocking `println!` here could turn the recovery into a system-wide hang
/// with `TLB_SHOOTDOWN_LOCK` held. The debugcon line always lands; serial
/// only when the port is free.
fn try_print_serial(args: core::fmt::Arguments) {
    if let Some(mut port) = crate::serial_macro::COM1_PORT.try_lock() {
        use core::fmt::Write;
        let _ = port.write_fmt(args);
    }
}

/// User address-space end for whole-Mm shootdowns.
pub const USER_END: u64 = 0x0000_8000_0000_0000;
/// Pages flushed per-page by the IPI handler before a full reload.
#[allow(dead_code)]
const TLB_SINGLE_PAGE_CEILING: u64 = 32;

// ── TLB shootdown instrumentation (measurement; see docs/TODO.md / systematic-debugging) ──
/// Total shootdowns issued that actually sent IPIs (num_cpus > 1).
pub static TLB_SHOOTDOWN_COUNT: AtomicU64 = AtomicU64::new(0);
/// Total pages/addresses invalidated across all shootdowns
/// (1 per `flush_tlb_page`; 1 per full `flush_tlb_all_cores`).
pub static TLB_SHOOTDOWN_PAGES: AtomicU64 = AtomicU64::new(0);
/// Cumulative spin iterations waiting for `TLB_SHOOTDOWN_ACKS`.
pub static TLB_SPIN_TOTAL: AtomicU64 = AtomicU64::new(0);
/// Shootdowns that hit the `spins > N` timeout break.
pub static TLB_SHOOTDOWN_TIMEOUTS: AtomicU64 = AtomicU64::new(0);
/// Ack bits the handler dropped because they arrived tagged for a round
/// other than the one it serviced (a late IPI from an already-completed
/// or timed-out round; see `TLB_SHOOTDOWN_ACK_BITS`). Never credited to
/// a later round. Nonzero means a target's handler was still in flight
/// when its round finished -- the population F2/F11 laundering lives in.
pub static TLB_SHOOTDOWN_LATE_ACKS: AtomicU64 = AtomicU64::new(0);

/// Software-`int 0xFE` shootdown services (tasks/mm_lock.rs::
/// `service_shootdown_ipi`) that did not produce a round ack while the
/// 0xFE IRR bit was still set: the in-place handler ran, its snapshot was
/// superseded before the ack CAS (tag names a newer round, so the ack was
/// dropped as late), and the pending hardware IPI had not been converted
/// into an ack by that run.
///
/// A software `int` does not consume IRR (SDM: `INT n` dispatches through
/// the IDT, bypassing the APIC), so the pending IPI is still delivered
/// when the CPU next has IF=1 -- and re-runs the handler for the newest
/// round. Nonzero therefore means "the in-place service ran without
/// acking", not "an IPI was lost"; it is the witness the ACK-FIX audit
/// asked for, and 0 means the in-place service always acked the round it
/// flushed. Incremented by `interrupts.rs::tlb_shootdown_handler` through
/// [`note_pending_ipi_unacked`].
pub static PENDING_IPI_CONSUMED_UNQUEUED: AtomicU64 = AtomicU64::new(0);

/// Bump `PENDING_IPI_CONSUMED_UNQUEUED` (Relaxed: measurement only).
pub fn note_pending_ipi_unacked() {
    PENDING_IPI_CONSUMED_UNQUEUED.fetch_add(1, Ordering::Relaxed);
}

/// Per-CPU count of `pcid_gen` "clean" marks the shootdown IPI handler
/// made for an mm whose entries it did not actually invalidate on that
/// CPU: `active_mm_cr3 == sd.pml4` (handler gate) but
/// `read_cr3() != sd.pml4` (the context it flushed is not the payload's
/// mm). That is the F11 park-window / F2 late-IPI laundering. Per-CPU
/// because the window is per-CPU. See artifacts/ffsym/PCID-COUNTERS.md.
pub static PCID_CLEAN_NO_FLUSH: [AtomicU64; MAX_CPUS] =
    [const { AtomicU64::new(0) }; MAX_CPUS];

/// Bump `PCID_CLEAN_NO_FLUSH[cpu]` (Relaxed: measurement only).
pub fn note_pcid_clean_no_flush(cpu: usize) {
    if cpu < MAX_CPUS {
        PCID_CLEAN_NO_FLUSH[cpu].fetch_add(1, Ordering::Relaxed);
    }
}

/// Sum of `PCID_CLEAN_NO_FLUSH` over all CPUs.
pub fn pcid_clean_no_flush_total() -> u64 {
    let mut total = 0u64;
    for cpu in 0..MAX_CPUS {
        total = total.wrapping_add(PCID_CLEAN_NO_FLUSH[cpu].load(Ordering::Relaxed));
    }
    total
}

/// Bump `TLB_SHOOTDOWN_LATE_ACKS` (Relaxed: measurement only).
pub fn note_late_ack() {
    TLB_SHOOTDOWN_LATE_ACKS.fetch_add(1, Ordering::Relaxed);
}

/// Reset TLB-shootdown counters (measurement harness).
pub fn reset_tlb_stats() {
    TLB_SHOOTDOWN_COUNT.store(0, Ordering::Relaxed);
    TLB_SHOOTDOWN_PAGES.store(0, Ordering::Relaxed);
    TLB_SPIN_TOTAL.store(0, Ordering::Relaxed);
    TLB_SHOOTDOWN_TIMEOUTS.store(0, Ordering::Relaxed);
    TLB_SHOOTDOWN_LATE_ACKS.store(0, Ordering::Relaxed);
    PENDING_IPI_CONSUMED_UNQUEUED.store(0, Ordering::Relaxed);
    for cpu in 0..MAX_CPUS {
        PCID_CLEAN_NO_FLUSH[cpu].store(0, Ordering::Relaxed);
    }
}

/// Snapshot of TLB-shootdown counters: `(count, pages, spin_total, timeouts)`.
pub fn tlb_stats() -> (u64, u64, u64, u64) {
    (
        TLB_SHOOTDOWN_COUNT.load(Ordering::Relaxed),
        TLB_SHOOTDOWN_PAGES.load(Ordering::Relaxed),
        TLB_SPIN_TOTAL.load(Ordering::Relaxed),
        TLB_SHOOTDOWN_TIMEOUTS.load(Ordering::Relaxed),
    )
}

/// Print TLB-shootdown counters to serial (measurement harness).
pub fn dump_tlb_stats(label: &str) {
    let (count, pages, spin, timeouts) = tlb_stats();
    let cpus = CPU_COUNT.load(Ordering::Relaxed).min(MAX_CPUS);
    crate::println!(
        "[TLB] {} count={} pages={} spin_total={} timeouts={} late_acks={} pending_ipi_unacked={} clean_no_flush={} cpus={}",
        label,
        count,
        pages,
        spin,
        timeouts,
        TLB_SHOOTDOWN_LATE_ACKS.load(Ordering::Relaxed),
        PENDING_IPI_CONSUMED_UNQUEUED.load(Ordering::Relaxed),
        pcid_clean_no_flush_total(),
        cpus
    );
}

/// Quiet periodic TLB/PCID diag (artifacts/ffsym/PCID-COUNTERS.md): one
/// `[tlb-diag]` line, emitted only when a counter changed since the
/// previous call so an idle system stays silent, plus one line per CPU
/// whose `PCID_CLEAN_NO_FLUSH` is nonzero (the laundering witness).
/// Called from the idle-loop periodic diag block -- process context,
/// no locks held; never from IRQ context.
pub fn dump_tlb_stats_if_changed() {
    static LAST: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
    let cur = [
        TLB_SHOOTDOWN_COUNT.load(Ordering::Relaxed),
        TLB_SHOOTDOWN_TIMEOUTS.load(Ordering::Relaxed),
        TLB_SHOOTDOWN_LATE_ACKS.load(Ordering::Relaxed),
        PENDING_IPI_CONSUMED_UNQUEUED.load(Ordering::Relaxed),
        pcid_clean_no_flush_total(),
    ];
    let mut changed = false;
    for i in 0..5 {
        if LAST[i].load(Ordering::Relaxed) != cur[i] {
            LAST[i].store(cur[i], Ordering::Relaxed);
            changed = true;
        }
    }
    if changed {
        crate::dprintln!(
            "[tlb-diag] rounds={} timeouts={} late_acks={} pending_ipi_unacked={} clean_no_flush={}",
            cur[0], cur[1], cur[2], cur[3], cur[4]
        );
        if cur[4] != 0 {
            let cpus = CPU_COUNT.load(Ordering::Relaxed).min(MAX_CPUS);
            for cpu in 0..cpus {
                let v = PCID_CLEAN_NO_FLUSH[cpu].load(Ordering::Relaxed);
                if v != 0 {
                    crate::dprintln!("[tlb-diag] cpu{} clean_no_flush={}", cpu, v);
                }
            }
        }
    }
    // NMI-assisted recovery counters (same quiet-on-unchanged discipline).
    static LAST_NMI: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
    let nmi = [
        NMI_SHOOTDOWN_SENT.load(Ordering::Relaxed),
        NMI_SHOOTDOWN_SEEN.load(Ordering::Relaxed),
        NMI_SHOOTDOWN_RECOVERED.load(Ordering::Relaxed),
        NMI_SHOOTDOWN_PANICKED.load(Ordering::Relaxed),
    ];
    let mut nmi_changed = false;
    for i in 0..4 {
        if LAST_NMI[i].load(Ordering::Relaxed) != nmi[i] {
            LAST_NMI[i].store(nmi[i], Ordering::Relaxed);
            nmi_changed = true;
        }
    }
    if nmi_changed {
        crate::dprintln!(
            "[nmi-shootdown] sent={} seen={} recovered={} panicked={}",
            nmi[0], nmi[1], nmi[2], nmi[3]
        );
    }
}

/// Detects the CPU count via MADT/APIC (acpi.rs). Stores into `CPU_COUNT`.
/// Also populates `CPU_APIC_IDS` (index → apic_id) and `APIC_ID_TO_CPU_INDEX`
/// (apic_id → index) so that hardware IDs and kernel indices are never conflated.
pub fn detect_cpu_count() -> usize {
    use acpi::sdt::madt::{Madt, MadtEntry};

    let Some(tables) = (unsafe { &*core::ptr::addr_of!(crate::arch::x86_64::acpi::ACPI_TABLES) })
        .as_ref()
    else {
        // Single-CPU fallback: BSP has APIC ID 0.
        CPU_APIC_IDS[0].store(0, Ordering::Relaxed);
        APIC_ID_TO_CPU_INDEX[0].store(0, Ordering::Relaxed);
        CPU_COUNT.store(1, Ordering::Relaxed);
        return 1;
    };

    let Some(madt) = tables.find_table::<Madt>() else {
        CPU_APIC_IDS[0].store(0, Ordering::Relaxed);
        APIC_ID_TO_CPU_INDEX[0].store(0, Ordering::Relaxed);
        CPU_COUNT.store(1, Ordering::Relaxed);
        return 1;
    };

    let mut count = 0usize;
    let mut raw_count = 0usize;
    for entry in madt.get().entries() {
        if let MadtEntry::LocalApic(e) = entry {
            if { e.flags } & 1 != 0 {
                if count < MAX_CPUS {
                    let apic_id = e.apic_id as u32;
                    // `APIC_ID_TO_CPU_INDEX` is indexed by the *raw* APIC ID, so
                    // an ID >= 256 would index past the array. Only 8-bit (xAPIC)
                    // IDs are representable, so skip anything larger rather than
                    // writing out of bounds: the CPU still gets a `CPUS` slot,
                    // but its ID cannot be reverse-mapped, and a later lookup for
                    // it reports "unregistered" rather than corrupting memory.
                    if (apic_id as usize) < APIC_ID_TO_CPU_INDEX.len() {
                        CPU_APIC_IDS[count].store(apic_id, Ordering::Relaxed);
                        APIC_ID_TO_CPU_INDEX[apic_id as usize].store(count as u8, Ordering::Relaxed);
                    } else {
                        crate::dprintln!(
                            "[SMP] MADT LocalApic id={} is not 8-bit; cannot be \
                             reverse-mapped, skipping registration",
                            apic_id
                        );
                    }
                }
                raw_count += 1;
                count += 1;
            }
        }
    }
    // `raw_count` is the number of *enabled* LocalApic entries in the MADT,
    // which can exceed MAX_CPUS. Only the first MAX_CPUS got a `CPUS` slot
    // above, so the published count must not claim more CPUs than exist --
    // every other CPU_COUNT reader indexes CPUS[]. Clamping here means the
    // published value is a statement about the array, not about the firmware.
    if raw_count > MAX_CPUS {
        crate::dprintln!(
            "[SMP] MADT reports {raw_count} LocalApic entries but MAX_CPUS is {MAX_CPUS}; \
             using the first {MAX_CPUS}"
        );
    }
    let count = count.clamp(1, MAX_CPUS);
    CPU_COUNT.store(count, Ordering::Relaxed);
    // Signal that APIC ID → CPU index table is now complete. Any 0xFF lookup
    // after this point is a genuine error, not an expected early-boot state.
    BSP_EARLY_BOOT.store(false, Ordering::Release);
    count
}

/// Returns the kernel CPU index (0 = BSP, 1.. = APs) for the core running this code.
///
/// This looks up the hardware LAPIC ID in `APIC_ID_TO_CPU_INDEX` so that the
/// kernel's `CPUS[]` array is always indexed by a stable software index, never
/// directly by the hardware APIC ID (which is not guaranteed to be 0..N-1).
pub fn current_cpu_id() -> u32 {
    let lapic_id = crate::arch::x86_64::apic::lapic_id();
    let idx = APIC_ID_TO_CPU_INDEX[lapic_id as usize].load(Ordering::Relaxed);
    if idx == 0xFF || idx == 255 {
        // Two legitimate causes of 0xFF:
        // 1. Very early BSP boot — APIC_ID_TO_CPU_INDEX not yet populated.
        //    Safe to return 0: the BSP always has kernel index 0.
        // 2. An unregistered APIC ID *after* detect_cpu_count() ran — this is
        //    a bug (hardware APIC ID not in MADT, or called from a rogue context).
        //    Returning 0 here would silently corrupt CPU 0's thread/TSS/state.
        if !BSP_EARLY_BOOT.load(Ordering::Acquire) {
            crate::tprintln!("WARNING: current_cpu_id() called with lapic_id={} but idx=0xFF", lapic_id);
        }
        if BSP_EARLY_BOOT.load(Ordering::Acquire) {
            return 0;
        }
        panic!("current_cpu_id: APIC ID {} not in lookup table — called after early boot on unknown core", lapic_id);
    }
    idx as u32
}

/// Install `h` as `slot`'s current and publish it to the lock-free
/// `current_data` atomic (tasks::current_thread fast path). The
/// atomic store happens BEFORE the slot assignment drops any previous
/// Arc, so a lock-free reader (IRQs masked across load+clone) always
/// sees a live allocation. Writers run only on the owning CPU
/// (established slot discipline); `slot` must be this CPU's slot.
/// Stash this CPU's hardware debug registers into the outgoing thread
/// (per-thread DR context, artifacts/frameq). IRQs must be disabled; called
/// only from the context-switch path just before the current thread changes.
fn save_debug_regs_of_current(cpu_slot: &crate::smp::CpuLocal) {
    let prev = cpu_slot.current.clone();
    if let Some(prev) = prev {
        let (d0, d1, d2, d3, d7) = crate::arch::x86_64::debug::read_hw_breakpoints();
        prev.lock().dr = [d0, d1, d2, d3, d7];
    }
}

#[track_caller]
pub(crate) fn install_current_atomic(
    slot: &mut CpuLocal,
    h: Option<crate::tasks::ThreadHandle>,
) {
    let cpu = current_cpu_id() as usize;
    let old_tid_diag: u64 = slot
        .current
        .as_ref()
        .map(|o| unsafe { (*o.data_ptr()).id })
        .unwrap_or(0);
    // TEMP-DIAG (T5 dispatch-ownership witness): the outgoing thread
    // stops running here; clear its owner if this CPU was it. Lock-free
    // atomic access through data_ptr (the sched_state/last_cpu pattern):
    // never Thread.lock() at install sites.
    if let Some(old) = &slot.current {
        // SAFETY: `old` is a live ThreadHandle; running_cpu is an
        // atomic field touched lock-free like sched_state, valid for
        // the handle's lifetime.
        let rc = unsafe { &(*old.data_ptr()).running_cpu };
        let _ = rc.compare_exchange(cpu as u8, 0xFF, Ordering::AcqRel, Ordering::Acquire);
    }
    // Single dispatch funnel: this is the only writer of
    // `slot.current` (smp.rs) and every dispatch / write-back
    // install routes through here, so record the thread's
    // cache-warm last_cpu for wake placement here and nowhere
    // else. Lock-free atomic store (sched.rs `note_last_cpu`) —
    // never Thread.lock() at install sites.
    if let Some(th) = &h {
        crate::sched::note_last_cpu(th, cpu);
        // TEMP-DIAG (T5): claim ownership 0xFF -> cpu. A failure is a
        // second CPU installing the same Thread (double dispatch);
        // print the pair, then track the actual runner so later
        // transitions do not cascade false positives.
        // SAFETY: as above: live handle, atomic field.
        let rc = unsafe { &(*th.data_ptr()).running_cpu };
        if rc
            .compare_exchange(0xFF, cpu as u8, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            let owner = rc.load(Ordering::Acquire);
            static N: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
            if N.fetch_add(1, Ordering::Relaxed) < 32 {
                // SAFETY: as above; id/sched_state read without the lock
                // (diagnostic only).
                let tid = unsafe { (*th.data_ptr()).id };
                let sstate = unsafe { (*th.data_ptr()).sched_state.load(Ordering::Relaxed) };
                let loc = core::panic::Location::caller();
                crate::dprintln!(
                    "[run-cpu] tid={} owner={} new={} old_tid={} sstate={:#x} caller={}:{}",
                    tid, owner, cpu, old_tid_diag, sstate, loc.file(), loc.line()
                );
            }
            // DO NOT store cpu here: the thread is already running on
            // another CPU. Abandon this dispatch; the caller must pick a
            // different thread. Leaving running_cpu unchanged prevents
            // both CPUs from thinking they own the same thread.
            return;
        }
    }
    // TEMP-DIAG stack-write watchdog disabled for normal dispatches:
    // `sp + 120` is normal reusable stack memory once `iretq` pops the
    // frame, and the previous STACK_WP_EN had bit 13 (GD) set, causing
    // 500k+ #DB BD traps per boot in install_current_atomic. Keep
    // `wp_program_stack` (with the fixed SDM DR7 mask) for targeted use.
    #[cfg(any())]
    if let Some(th) = &h {
        let sp = unsafe { (*th.data_ptr()).stack_ptr };
        if sp != 0 {
            wp_program_stack(sp);
        }
    }
    let raw = h
        .as_ref()
        .map(|x| alloc::sync::Arc::as_ptr(x) as *mut _)
        .unwrap_or(core::ptr::null_mut());
    // SAFETY: CPU_STATES[cpu] is this CPU's own cell (slot discipline:
    // only the owning CPU installs its current).
    unsafe {
        (*CPU_STATES.0[cpu].get())
            .current_data
            .store(raw, Ordering::Release);
    }
    slot.current = h;
}

/// Take `slot`'s current, clearing the lock-free pointer first
/// (readers fall back to the locked slot during the transition).
pub(crate) fn take_current_atomic(
    slot: &mut CpuLocal,
) -> Option<crate::tasks::ThreadHandle> {
    let cpu = current_cpu_id() as usize;
    // SAFETY: as install_current_atomic.
    unsafe {
        (*CPU_STATES.0[cpu].get())
            .current_data
            .store(core::ptr::null_mut(), Ordering::Release);
    }
    // TEMP-DIAG (T5): the taken thread leaves the running state; the
    // caller either reinstalls it (resume in place) or parks /
    // preempts it. Clearing here keeps a parked thread from carrying
    // a stale owner into its next dispatch. Never Thread.lock() here.
    if let Some(old) = &slot.current {
        // SAFETY: `old` is a live ThreadHandle; running_cpu is an
        // atomic field valid for the handle's lifetime.
        let rc = unsafe { &(*old.data_ptr()).running_cpu };
        let _ = rc.compare_exchange(cpu as u8, 0xFF, Ordering::AcqRel, Ordering::Acquire);
    }
    slot.current.take()
}

/// Calls the closure with a mutable reference to this CPU's `CpuState`.
/// Uses the lock-free `CPU_STATES` array since CpuState is per-CPU.
/// Reentrancy depth of `with_cpu_state` per CPU. The `&mut CpuState` it
/// hands out is exclusive; a nested call would alias it (UB). The depth
/// lets reentrancy-sensitive callers - the in-place TLB service - decide
/// they cannot take CpuState and fall back to a conservative flush
/// instead (review R2).
static CPU_STATE_DEPTH: [core::sync::atomic::AtomicU32; MAX_CPUS] =
    [const { core::sync::atomic::AtomicU32::new(0) }; MAX_CPUS];

/// True when this CPU is already inside a `with_cpu_state` closure.
pub fn cpu_state_busy() -> bool {
    CPU_STATE_DEPTH[current_cpu_id() as usize].load(Ordering::Relaxed) > 0
}

pub fn with_cpu_state<F, R>(f: F) -> R
where
    F: FnOnce(&mut CpuState) -> R,
{
    // Mask interrupts across the closure so timer/IPI/device handlers cannot
    // preempt a live `&mut CpuState` and create aliasing UB.
    let saved = Current::irq_save();
    let cpu_id = current_cpu_id() as usize;
    let depth = CPU_STATE_DEPTH[cpu_id].fetch_add(1, Ordering::Relaxed);
    #[cfg(feature = "diag")]
    assert!(
        depth == 0,
        "[cpu-state-nest] mut cpu={} depth={}",
        cpu_id,
        depth
    );
    let _ = depth;
    // Safety: CPU_STATES is per-CPU, only accessed by the current CPU, with
    // IRQs masked for the closure's duration. Callers must not invoke
    // `with_cpu_state*` (directly or via a lock/callee) inside `f`.
    let r = f(unsafe { &mut *CPU_STATES.0[cpu_id].get() });
    CPU_STATE_DEPTH[cpu_id].fetch_sub(1, Ordering::Relaxed);
    Current::irq_restore(saved);
    r
}

/// Shared-reference counterpart to [`with_cpu_state`] for read-only callers
/// (avoids fabricating an exclusive `&mut CpuState` when only reading fields
/// or taking the address). Masks IRQs identically.
pub fn with_cpu_state_ref<F, R>(f: F) -> R
where
    F: FnOnce(&CpuState) -> R,
{
    let saved = Current::irq_save();
    let cpu_id = current_cpu_id() as usize;
    let depth = CPU_STATE_DEPTH[cpu_id].fetch_add(1, Ordering::Relaxed);
    #[cfg(feature = "diag")]
    assert!(
        depth == 0,
        "[cpu-state-nest] ref cpu={} depth={}",
        cpu_id,
        depth
    );
    let _ = depth;
    // Safety: CPU_STATES is per-CPU, accessed only by the current CPU with
    // IRQs masked. Shared reference only; never mutates CpuState.
    let r = f(unsafe { &*CPU_STATES.0[cpu_id].get() });
    CPU_STATE_DEPTH[cpu_id].fetch_sub(1, Ordering::Relaxed);
    Current::irq_restore(saved);
    r
}

/// Calls the closure with a mutable reference to this CPU's TSS.
/// BSP phase targets `CPUS[0].tss`. Uses the same closure pattern as
/// `with_cpu_state`; only the current CPU touches its own TSS.
pub fn with_cpu_tss<F, R>(f: F) -> R
where
    F: FnOnce(&mut TaskStateSegment) -> R,
{
    let mut slot = CPUS[current_cpu_id() as usize].lock();
    f(&mut slot.as_mut().unwrap().tss)
}

/// Builds the per-CPU GDT (identical selectors, this core's own TSS entry).
fn build_per_cpu_gdt(tss: &'static TaskStateSegment) -> Gdt {
    crate::arch::x86_64::gdt::build_gdt(tss)
}

/// Wakes an AP parked in the idle loop. Called after a thread is pushed to
/// `SCHEDULER`. With a condition-on-queue-lock wake this may be a no-op beyond
/// bumping `RUNNABLE_COUNT`; see spec's pinned wake model.
pub fn signal_runnable() {
    RUNNABLE_COUNT.fetch_add(1, Ordering::Release);
}

/// Initializes `CPUS[0]` as the BSP. Called once during kernel init before
/// the first thread runs. This core is always id 0.
pub fn init_bsp() {
    let mut slot = CPUS[0].lock();
    let idle_stack = crate::tasks::alloc_kernel_stack();
    let df_stack = crate::tasks::alloc_kernel_stack();
    let nmi_stack = crate::tasks::alloc_kernel_stack();
    let mc_stack = crate::tasks::alloc_kernel_stack();
    let db_stack = crate::tasks::alloc_kernel_stack();
    IDLE_STACK_TOPS[0].store(idle_stack, Ordering::Release);

    let mut tss = TaskStateSegment::new();
    tss.interrupt_stack_table[crate::arch::x86_64::tss::DOUBLE_FAULT_IST_INDEX as usize] = df_stack;
    tss.interrupt_stack_table[crate::arch::x86_64::tss::NMI_IST_INDEX as usize] = nmi_stack;
    tss.interrupt_stack_table[crate::arch::x86_64::tss::MC_IST_INDEX as usize] = mc_stack;
    tss.interrupt_stack_table[crate::arch::x86_64::tss::DB_IST_INDEX as usize] = db_stack;
    tss.previlege_stack_table[0] = idle_stack;

    let cpu = slot.get_or_insert(CpuLocal {
        id: 0,
        tss,
        // ponytail: real per-CPU GDT built below once the TSS has a stable
        // address inside the static CPUS slot.
        gdt: unsafe { core::mem::zeroed() },
        current: None,
        // Private idle stack (heap, high-mapped): cpu_idle_loop switches to
        // it on entry so idlers never borrow parked threads' stacks (which
        // get resumed on another CPU mid-borrow → mutual smashing).
        idle_stack_top: idle_stack,
        df_stack_top: df_stack,
        nmi_stack_top: nmi_stack,
        mc_stack_top: mc_stack,
        db_stack_top: db_stack,
        active: AtomicBool::new(true),
        active_proc: None,
        active_as: None,
    });

    // The TSS now has a stable address (lives in the static CPUS array).
    // Safety: `CPUS` is a static, never moves; the field address is 'static.
    let tss_static: &'static TaskStateSegment = unsafe {
        &*(&cpu.tss as *const TaskStateSegment)
    };
    cpu.gdt = build_per_cpu_gdt(tss_static);

    // Make this core's TR point at its own TSS so `set_rsp0`(CPUS[0].tss)
    // actually updates the TSS the CPU uses on ring3->ring0 transitions.
    unsafe {
        crate::arch::x86_64::gdt::load_per_cpu(&cpu.gdt);
    }
    CPU_ONLINE_MASK.fetch_or(1u64 << 0, Ordering::SeqCst);
}

/// Builds `CPUS[id]` (GDT/TSS, idle stack) for a non-BSP core. Called by the
/// BSP before SIPI; `ap_entry` then loads the prebuilt GDT/TSS live.
pub fn prepare_cpu(id: u32) {
    let mut slot = CPUS[id as usize].lock();
    let idle_stack = crate::tasks::alloc_kernel_stack();
    let df_stack = crate::tasks::alloc_kernel_stack();
    let nmi_stack = crate::tasks::alloc_kernel_stack();
    let mc_stack = crate::tasks::alloc_kernel_stack();
    let db_stack = crate::tasks::alloc_kernel_stack();
    IDLE_STACK_TOPS[id as usize].store(idle_stack, Ordering::Release);

    let mut tss = TaskStateSegment::new();
    tss.interrupt_stack_table[crate::arch::x86_64::tss::DOUBLE_FAULT_IST_INDEX as usize] = df_stack;
    tss.interrupt_stack_table[crate::arch::x86_64::tss::NMI_IST_INDEX as usize] = nmi_stack;
    tss.interrupt_stack_table[crate::arch::x86_64::tss::MC_IST_INDEX as usize] = mc_stack;
    tss.interrupt_stack_table[crate::arch::x86_64::tss::DB_IST_INDEX as usize] = db_stack;
    tss.previlege_stack_table[0] = idle_stack;

    let cpu = slot.get_or_insert(CpuLocal {
        id,
        tss,
        gdt: unsafe { core::mem::zeroed() },
        current: None,
        // AP idle stack: heap-allocated (high-mapped kernel memory, shared by every
        // address space) so the AP keeps a valid stack across write_cr3 into user
        // CR3s on first dispatch. Raw low frames with a kernel-CR3-only identity
        // map go unmapped the moment the AP switches CR3, and the next push/call
        // triple-faults with zero output (silent reset on first fork).
        idle_stack_top: idle_stack,
        df_stack_top: df_stack,
        nmi_stack_top: nmi_stack,
        mc_stack_top: mc_stack,
        db_stack_top: db_stack,
        active: AtomicBool::new(false),
        active_proc: None,
        active_as: None,
    });

    let tss_static: &'static TaskStateSegment =
        unsafe { &*(&cpu.tss as *const TaskStateSegment) };
    cpu.gdt = build_per_cpu_gdt(tss_static);
}

/// Wakes all detected APs via the trampoline. Returns the count woken.
pub fn boot_aps() -> usize {
    let count = CPU_COUNT.load(Ordering::Relaxed).min(MAX_CPUS);
    if count <= 1 {
        return 0;
    }

    // Low kernel CR3 must identity-map the trampoline page before we patch.
    let cr3 = crate::arch::x86_64::cpu::active_pml4_phys();
    crate::arch::x86_64::trampoline::identity_map_trampoline(PhysAddr(cr3));
    crate::arch::x86_64::trampoline::install();

    let mut woken = 0;
    for id in 1..count {
        prepare_cpu(id as u32);
        // Use the real LAPIC APIC ID from the MADT table, not the kernel CPU
        // index. On most QEMU configs they happen to match, but on real
        // hardware or non-default QEMU configs APIC IDs can be non-contiguous.
        let lapic_id = CPU_APIC_IDS[id].load(Ordering::Relaxed);
        let entry = ap_entry as *const () as usize as u64;
        let stack = IDLE_STACK_TOPS[id].load(Ordering::Relaxed);
        // Safety: CPUS[id] is a static, never moves; ap_entry outlives its boot.
        crate::arch::x86_64::trampoline::patch(entry, cr3, stack);
        crate::arch::x86_64::trampoline::wake_ap(lapic_id);
        crate::println!("SMP: sent INIT-SIPI to AP{}", id);
        // Wait for the AP to mark itself active.
        let mut tries = 0;
        while !CPUS[id].lock().as_ref().unwrap().active.load(Ordering::Acquire) {
            crate::time::busy_wait_ms(1);
            tries += 1;
            if tries > 3000 {
                break;
            }
        }
        // Only count this AP as live if it actually set active=true.
        // A timed-out AP must NOT be counted: the scheduler must never
        // dispatch to a core index that never came online.
        if CPUS[id].lock().as_ref().unwrap().active.load(Ordering::Acquire) {
            woken += 1;
            crate::println!("SMP: {} AP(s) online", woken);
        } else {
            crate::tprintln!("SMP: AP{} did not boot — marking unusable", id);
        }
    }
    woken
}

/// AP entry point reached from the low-memory trampoline (real→32→64-bit).
/// Installs per-CPU GDT/TSS/IDT, sets rsp0/fs/gs, starts this core's timer,
/// marks `active`, then enters the idle wake loop. Never returns.
pub extern "C" fn ap_entry(_id: u32) -> ! {
    let cpu_id = current_cpu_id();
    let slot = CPUS[cpu_id as usize].lock();
    let cpu = slot.as_ref().unwrap();

    // Install the per-CPU GDT/TSS that the BSP built into CPUS[id].
    unsafe {
        crate::arch::x86_64::gdt::load_per_cpu(&cpu.gdt);
    }

    // ponytail: AP comes out of the trampoline with CS=0x18 (the trampoline's
    // 64-bit code segment). The kernel GDT's slot 3 is user_data, so the first
    // iretq that tries to restore CS=0x18 GPFs. Far-return now to load CS
    // from the fresh GDT (selector 0x08 = kernel_code).
    unsafe {
        crate::arch::x86_64::gdt::reload_cs_after_lgdt();
    }

    // Load the shared IDT (kernel-wide handlers; per-CPU IST is out of scope).
    unsafe {
        crate::interrupts::IDT.load();
    }
    Current::fpu_init();

    // Per-CPU syscall MSRs: enable SCE, NXE, STAR, LSTAR and point KERNEL_GS_BASE at CPU_STATES[id]
    crate::syscalls::init_syscalls();
    crate::memory::space::enable_pcid_here();
    crate::smp::with_cpu_state(|st| {
        unsafe {
            crate::arch::x86_64::msr::wrmsr(
                crate::arch::x86_64::msr::IA32_KERNEL_GS_BASE,
                st as *mut _ as u64,
            );
        }
    });

    // Explicitly initialize Local APIC on AP core before timer start (Invariant 7).
    unsafe { crate::arch::x86_64::apic::init_lapic(); }

    // Start this core's LAPIC timer (calibrated period, ~1ms).
    crate::arch::x86_64::apic::lapic_timer_start(
        crate::interrupts::TIMER_INTERRUPT_ID,
        crate::arch::x86_64::apic::lapic_period_us(),
    );

    // Online bit first: a shootdown racing bring-up may target this
    // CPU from here on (IDT is already loaded above, so the IPI
    // handler is live); `boot_aps` only counts us once `active` lands.
    CPU_ONLINE_MASK.fetch_or(1u64 << (cpu_id as usize), Ordering::SeqCst);
    cpu.active.store(true, Ordering::Release);
    drop(slot);

    crate::arch::x86_64::cpu::sti();

    crate::tprintln!("SMP: AP{} online", cpu_id);
    ap_idle_loop()
}

/// Core's timer tick. Per-core version of the single-CPU handler in time.rs:
/// 1. take CPUS[k].current, save stack_ptr
/// 2. pending block + runnable alternative? -> park to wait queue
/// 3. else round-robin via shared SCHEDULER
/// 4. set current, switch cr3/fs_base/tss.rsp0/syscall_stack
/// 5. return new stack_ptr for the naked asm to iretq into
/// (debugcon lock). Dumped by the PF handler at panic.








/// Process handle type used by the PCID switch/shootdown helpers.
pub type ProcArc = alloc::sync::Arc<crate::sync::spinlock::SpinLock<crate::tasks::Process>>;

/// Switch this CPU to `proc`'s address space (Ferrite `switch_mm_noirq`
/// shape): maintains active_cpus bits, writes CR3 with NOFLUSH when the
/// per-CPU pcid_gen slot matches the process generation (TLB entries
/// kept), otherwise a flushing load that refreshes the slot. Caller
/// holds the CPUS[k] guard (see `switch_to_process` for guard-free use).
pub fn switch_mm_locked(cpu: &mut CpuLocal, proc: &ProcArc) {
    let my_bit = 1u64 << cpu.id;
    let same_proc = cpu
        .active_proc
        .as_ref()
        .map(|a| alloc::sync::Arc::ptr_eq(a, proc))
        .unwrap_or(false);
    // Register with the address space's shared AsTlb, not with the
    // Process: CLONE_VM siblings are different Processes naming one
    // address space, and their CPUs must land in one mask.
    //
    // Bit-set and gen-read happen under ONE proc.lock hold, bit first.
    // The flusher (`shootdown_others`) bumps tlb_gen and then loads the
    // mask -- but a CLONE_VM sibling may hold a DIFFERENT Process lock,
    // so mutual exclusion here is the SeqCst total order, not the lock:
    // if this switch reads the old gen, its bit-set precedes the bump in
    // program order, so the flusher's mask load (after the bump) must
    // observe the bit and IPI this CPU; if it reads the new gen, the
    // pcid_gen slot cannot match and the CR3 load below flushes. Reading
    // gen first (separate lock) let a flush miss the bit AND this CPU
    // NOFLUSH with a stale gen.
    let (phys, pcid, tgen, as_tlb, as_changed) = {
        let p = proc.lock();
        let tlb = p.as_tlb.clone();
        let as_changed = match &cpu.active_as {
            Some(a) => !alloc::sync::Arc::ptr_eq(a, &tlb),
            None => true,
        };
        if as_changed {
            tlb.active_cpus.fetch_or(my_bit, Ordering::SeqCst);
        }
        let tgen = tlb.tlb_gen.load(core::sync::atomic::Ordering::SeqCst);
        (p.cr3.0, tlb.pcid, tgen, tlb, as_changed)
    };
    if as_changed {
        // Set the new bit before clearing the old (never a window with
        // neither): a shootdown of the new space in between is already
        // covered, one of the old space is merely conservative.
        if let Some(prev) = cpu.active_as.replace(as_tlb) {
            prev.active_cpus.fetch_and(!my_bit, Ordering::SeqCst);
        }
    }
    if !same_proc {
        cpu.active_proc = Some(proc.clone());
    }
    let cpu_id = cpu.id as usize;
    with_cpu_state(|st| {
        let old = st.active_mm_cr3;
        st.active_mm_cr3 = phys;
        let val = if pcid != 0 {
            let want = ((pcid as u64) << 48) | (tgen & 0x0000_ffff_ffff_ffff);
            let slot = &mut st.pcid_gen[(pcid as usize) & 63];
            // Dirty (TLB_SD_DIRTY): a round targeting this CPU timed out
            // before it flushed this PCID, so the slot cannot be trusted
            // for NOFLUSH even when it matches. Only the flushing CR3
            // load below invalidates the PCID's entries, so the bit is
            // cleared together with that load (clear before the write: a
            // handler setting it in the window stays conservative).
            let dirty = sd_dirty_test(cpu_id, pcid);
            if old == phys && *slot == want && !dirty {
                (phys | pcid as u64) | (1u64 << 63) // CR3_NOFLUSH
            } else {
                *slot = want;
                if dirty {
                    sd_dirty_clear(cpu_id, pcid);
                }
                phys | pcid as u64
            }
        } else {
            phys
        };
        // SAFETY: val is a page-aligned PML4 phys | pcid | optional NOFLUSH.
        unsafe {
            crate::arch::x86_64::cpu::write_cr3(shared::memory::address::PhysAddr(val));
        }
    });
}

/// Guard-free switch for exit/exec paths (takes the CPUS[k] lock itself).
pub fn switch_to_process(proc: &ProcArc) {
    let cpu_id = current_cpu_id() as usize;
    let mut slot = CPUS[cpu_id].lock();
    switch_mm_locked(slot.as_mut().unwrap(), proc);
}

/// Clear this CPU's active_mm tracking (idle-loop entry: the CPU is
/// about to run the kernel CR3 written by the park sites).
fn clear_active_mm(my_id: usize) {
    {
        let mut slot = CPUS[my_id].lock();
        if let Some(c) = slot.as_mut() {
            // Clear the bit from the AsTlb this CPU registered with --
            // the Process may since have detached from it (exec) or be a
            // different Process than the one that set it (CLONE_VM).
            if let Some(prev) = c.active_as.take() {
                prev.active_cpus.fetch_and(!(1u64 << my_id), Ordering::SeqCst);
            }
            c.active_proc = None;
        }
    }
    with_cpu_state(|st| st.active_mm_cr3 = 0);
}

/// Switch this CPU to the kernel CR3 and clear its active-mm tracking:
/// the park-site half of `switch_to_process` (called BEFORE `sti` at
/// every park site that diverges into `cpu_idle_loop`) and the exit
/// half for guard-free callers such as the io_uring workers. Load the
/// kernel CR3 FIRST, then clear the active_cpus bit and
/// `active_mm_cr3`, so the bit is never cleared while this CPU still
/// runs the old tables -- and so no shootdown IPI arriving after the
/// load can take the handler's "active" branch (it keys on
/// `active_mm_cr3`) and mark the old mm's `pcid_gen` slot clean while
/// this CPU is no longer running it (coherence audit F11: the next
/// switch to that mm could then NOFLUSH over stale entries whose
/// frames the completed shootdown frees).
pub(crate) fn switch_to_kernel_cr3() {
    unsafe {
        // SAFETY: KERNEL_CR3 is the kernel PML4 (kernel half mapped);
        // the caller runs kernel code, so the load itself is valid.
        if Current::root() != crate::arch::x86_64::cpu::KERNEL_CR3 {
            Current::set_root(crate::arch::x86_64::cpu::KERNEL_CR3);
        }
    }
    clear_active_mm(current_cpu_id() as usize);
}

/// Dispatch-frame sanity gate for picked threads (garbage-dispatch
/// audit): `stack_ptr == 0` is the never-dispatched sentinel; anything
/// whose saved frame cannot be a legitimate resume frame (unaligned,
/// non-kernel, unknown CS, zero/sub-text-base RIP for kernel CS, or a
/// malformed user frame) is treated exactly like the sentinel at every pick funnel -- requeue +
/// idle, never iretq.
///
/// Kernel-CS resumes additionally require own-stack identity: the saved
/// frame must lie inside this thread's own kernel-stack allocation
/// (H1/H3 -- a stale `stack_ptr` that happens to point at a well-shaped
/// foreign frame). Two exemptions keep legitimate windows alive: tid 1
/// runs on the bootstrap stack outside its `kernel_stack_top` range, and
/// the `no_preempt` pin covers the exec-morph window (a live frame on the
/// pre-morph stack while `kernel_stack_top` already names the new one).
/// BADRIP2 in `resume_with_signals` remains the kernel-RIP-range backstop.
pub(crate) fn resume_frame_usable(t: &crate::tasks::ThreadHandle) -> bool {
    let (usable, kernel_cs, tid, sp, kstop) = {
        let g = t.lock();
        let sp = g.stack_ptr;
        let (usable, kernel_cs) = if sp == 0 || sp & 7 != 0 || sp < 0xffff_8000_0000_0000 {
            (false, false)
        } else {
            // SAFETY: sp passed the kernel_ptr_ok + alignment
            // preconditions (same gate as check_thread / BADRIP2);
            // exposure is identical to the BADRIP2 read in
            // resume_with_signals that follows every dispatch.
            let ctx = unsafe { &*(sp as *const crate::tasks::CpuContext) };
            match ctx.cs {
                cs if cs == crate::arch::x86_64::gdt::KERNEL_CODE_SELECTOR as u64 => {
                    // Kernel-text range gate (ffh_v11b: rip=0x20 with
                    // CS=8 passed the old !=0 check): every legitimate
                    // kernel RIP -- handlers, syscall body, tick/yield
                    // return sites, kernel-thread entries -- lies at or
                    // above the kernel text base 0xffffffff80000000
                    // (kernel.ld). BADRIP2 in resume_with_signals remains
                    // the tighter runtime-end panic backstop.
                    // Saved RSP must also live in the kernel half: every
                    // legitimate kernel-CS frame sits on a kernel stack
                    // (HHDM or image). A corrupted low rsp (e.g.
                    // 0xb7ba830200) faulted the next interrupt push and
                    // double-faulted.
                    // Saved RSP must also live in the kernel half: every
                    // legitimate kernel-CS frame sits on a kernel stack
                    // (HHDM or image). A corrupted low rsp (e.g.
                    // 0xb7ba830200) faulted the next interrupt push and
                    // double-faulted.
                    (
                        ctx.rip >= 0xffff_ffff_8000_0000
                            && ctx.rsp >= 0xffff_8000_0000_0000,
                        true,
                    )
                }
                cs if cs == crate::arch::x86_64::gdt::USER_CODE_SELECTOR as u64 => {
                    (
                        ctx.rip != 0
                            && ctx.rsp < 0x0000_8000_0000_0000
                            && ctx.ss == crate::arch::x86_64::gdt::USER_DATA_SELECTOR as u64,
                        false,
                    )
                }
                _ => (false, false),
            }
        };
        (usable, kernel_cs, g.id, sp, g.kernel_stack_top)
    };
    #[cfg(feature = "diag")]
    if !usable {
        static N: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
        if N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 16 {
            crate::dprintln!(
                "[framegate] reject tid={} sp={:#x} kstop={:#x}",
                tid, sp, kstop
            );
            // TEMP-DIAG (stack-integrity audit): dump the rejected
            // thread's kernel-stack PageMeta words + frame words to
            // distinguish "stack freed while live" (state!=ALLOC or
            // rc==0 -> buddy double-handout; state: 0=FREE 1=ALLOC
            // 2=RESERVED) from a wild write (words healthy). Delete
            // with page_meta_diag_words after the FF audit.
            const STACK_BYTES: u64 = 69632; // alloc_kernel_stack size
            // PageMeta words are indexed by physical PFN, which is only
            // recoverable for an HHDM-mapped stack: an arena stack's base is
            // a vmalloc VA (`memory/vmalloc.rs`), not a direct-map alias.
            if kstop >= 0xffff_8000_0000_0000
                && kstop > STACK_BYTES
                && !crate::memory::vmalloc::is_stack_top(kstop)
            {
                let base = kstop - STACK_BYTES;
                let base_pfn = ((base - 0xffff_8000_0000_0000) >> 12) as usize;
                crate::dprintln!(
                    "[framegate-diag] tid={} stackbase={:#x} sp_in_stack={}",
                    tid, base, sp >= base && sp < kstop
                );
                for i in 0..17usize {
                    match crate::memory::frame::page_meta_diag_words(base_pfn + i) {
                        Some((st, rc, pcp, fl)) => crate::dprintln!(
                            "[framegate-diag] pg{} pfn={:#x} state={} rc={} in_pcp={} flags={:#x}",
                            i, base_pfn + i, st, rc, pcp, fl
                        ),
                        None => crate::dprintln!(
                            "[framegate-diag] pg{} pfn={:#x} <no meta coverage>",
                            i, base_pfn + i
                        ),
                    }
                }
                if sp >= base && sp < kstop && sp & 7 == 0 {
                    // SAFETY: sp in the thread's own kernel-stack
                    // allocation (bounds checked above), HHDM-mapped.
                    let w = unsafe { core::ptr::read_volatile(sp as *const [u64; 4]) };
                    crate::dprintln!(
                        "[framegate-diag] frame words rax={:#x} rcx={:#x} rdx={:#x} rbx={:#x}",
                        w[0], w[1], w[2], w[3]
                    );
                }
            }
        }
    }
    // Own-stack identity for kernel-CS resumes (H1/H3): a usable-shaped
    // frame at a foreign stack is the stale-stack_ptr signature. Exempt
    // tid 1 (bootstrap stack) and the no_preempt pin (the exec-morph
    // window legitimately runs on the pre-morph stack). Rejecting here
    // makes every pick funnel requeue + idle instead of iretq'ing it.
    const KSTACK_SPAN: u64 =
        (crate::tasks::KERNEL_STACK_SIZE + crate::tasks::STACK_GUARD_SLACK) as u64;
    if usable && kernel_cs && tid != 1 && kstop > KSTACK_SPAN {
        let no_preempt = with_cpu_state_ref(|st| st.no_preempt);
        if no_preempt == 0 && !(sp >= kstop - KSTACK_SPAN && sp < kstop) {
            #[cfg(feature = "diag")]
            {
                static N: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                if N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 16 {
                    // SAFETY: usable implies sp passed the HHDM/alignment
                    // gate and points at a CpuContext-shaped frame.
                    let ctx = unsafe { &*(sp as *const crate::tasks::CpuContext) };
                    crate::dprintln!(
                        "[stackgate] reject tid={} sp={:#x} ktop={:#x} no_preempt={} rip={:#x} cs={:#x} rsp={:#x}",
                        tid, sp, kstop, no_preempt, ctx.rip, ctx.cs, ctx.rsp
                    );
                    // Name the frame's writers (tick / exec / deliver /
                    // ptrace / ...) - the stamp ring is exactly for this.
                    crate::tasks::dump_frame_writers(sp, false);
                }
            }
            return false;
        }
    }
    usable
}

/// True when resuming `t`'s saved frame runs with interrupts ENABLED: a
/// user or kernel frame whose saved RFLAGS.IF is set. A frame with IF=0
/// resumes a cli critical section, which the LAPIC timer cannot preempt
/// -- if a yield executed at IF=0 (the mm-lock controlled reschedule,
/// which by construction holds outer cli locks) hands the CPU to such a
/// thread, the only way this CPU regains control is that thread's own
/// cooperation. See YIELD-WEDGE-RCA.
fn resume_frame_preemptible(t: &crate::tasks::ThreadHandle) -> bool {
    let sp = t.lock().stack_ptr;
    if sp == 0 || sp & 7 != 0 || sp < 0xffff_8000_0000_0000 {
        return false;
    }
    // SAFETY: sp passed the kernel-pointer + alignment gate exactly as
    // in resume_frame_usable; read-only access to the saved frame.
    let ctx = unsafe { &*(sp as *const crate::tasks::CpuContext) };
    let known_cs = ctx.cs == crate::arch::x86_64::gdt::KERNEL_CODE_SELECTOR as u64
        || ctx.cs == crate::arch::x86_64::gdt::USER_CODE_SELECTOR as u64;
    known_cs && ctx.rflags & 0x200 != 0
}

/// Record the saved-frame RIP a yield handed the CPU to (see
/// [`YIELD_TARGET_RIP`]). Called at the dispatch tails right before the
/// naked handler iretqs into `sp`; a no-op for timer-origin ticks.
fn note_yield_target(cpu: usize, sp: u64, from_yield: bool) {
    if !from_yield || sp < 0xffff_8000_0000_0000 || sp & 7 != 0 {
        return;
    }
    // SAFETY: sp is a dispatch-returned saved frame (resume_with_signals
    // produced it) in kernel stack territory; read-only.
    let rip = unsafe { (*(sp as *const crate::tasks::CpuContext)).rip };
    YIELD_TARGET_RIP[cpu].store(rip, Ordering::Relaxed);
}

/// One RQ pick, preferable-target aware. `prev` competes virtually
/// exactly as in `pick_next_prev`; `exclude` is the caller's running
/// thread (a virtual prev candidate must never be re-enqueued). When
/// `prefer_preemptible` (a yield executed at IF=0, see YIELD-WEDGE-RCA)
/// and the minimum candidate is not `exclude` and resumes with IF=0, the
/// next candidate is examined: a preemptible one is dispatched and the
/// first is put back with a preempt enqueue, otherwise the first is kept
/// and the second is put back. The minimum candidate is never withheld
/// unconditionally, so this cannot starve a runnable thread.
fn pick_yield_aware(
    cpu: usize,
    prev: Option<&crate::tasks::ThreadHandle>,
    prefer_preemptible: bool,
    exclude: &crate::tasks::ThreadHandle,
) -> Option<crate::tasks::ThreadHandle> {
    let mut held: Option<crate::tasks::ThreadHandle> = None;
    let picked = {
        let mut rq = crate::sched::RQS[cpu].lock();
        let p = rq.pick_next_prev(prev);
        if prefer_preemptible {
            match p {
                Some(t)
                    if !alloc::sync::Arc::ptr_eq(&t, exclude)
                        && !resume_frame_preemptible(&t) =>
                {
                    match rq.pick_next() {
                        Some(u) if resume_frame_preemptible(&u) => {
                            held = Some(t);
                            Some(u)
                        }
                        Some(u) => {
                            held = Some(u);
                            Some(t)
                        }
                        None => Some(t),
                    }
                }
                other => other,
            }
        } else {
            p
        }
    };
    if let Some(t) = held {
        crate::sched::rq_push(cpu, &t, true);
    }
    picked
}

/// Return-address window for yield-vs-timer discrimination (below).
/// Measured on the current build (nm/objdump of kernel.elf): the
/// `call timer_tick_on_core` return address sits at
/// `yield_rust_handler + 0x83` and at
/// `timer_rust_handler + 0x972`. 0x100 leaves the yield ret (0x83)
/// inside the window and the timer ret (0x972) >13x outside it; the
/// window must stay between 0x83 and 0x972. Was 0x80 for a build
/// where the yield ret was at +6, but the rip-relative `lea` fix to
/// the naked shim (previously assembled absolute loads, from_yield
/// always 0, AGENTS.md 16.15) shifted the measured offsets; 0x80 no
/// longer covered the yield side. If either handler's code before
/// that call changes materially, re-measure both offsets and
/// re-check this window (same discipline as the hand-computed
/// trampoline slot offsets, AGENTS.md 16.1).
pub(crate) const YIELD_CALL_WINDOW: u64 = 0x100;

/// Entry for both LAPIC timer ticks and voluntary `int 0x81` yields:
/// the only two callers are `timer_rust_handler` and
/// `yield_rust_handler` in time.rs, and neither passes a flag. The
/// naked shim discriminates by return address ([rsp] at entry):
/// yield iff the return address lies within YIELD_CALL_WINDOW bytes
/// past `yield_rust_handler`'s start AND not within that window
/// past `timer_rust_handler`'s start (unsigned compares, so a
/// handler laid out before the other wraps to a huge diff and can
/// never alias). SysV: rdi=rsp-in (current_stack_ptr) is preserved,
/// rsi=from_yield is set, tail-jmp to the inner fn. rax/rcx are
/// caller-saved scratch here (both rust handlers save what they
/// need across the call). Naked so the shim itself can never be
/// inlined into a caller and [rsp] is exactly the caller's return
/// address.
///
/// The naked body lives in `arch::x86_64::cpu` (ARCH SEAM M0); the
/// measurement discipline for YIELD_CALL_WINDOW is AGENTS.md §16.15.
pub use crate::arch::x86_64::cpu::timer_tick_on_core;

/// TEMP-DIAG (framezero hunt): validate the frame tick/yield is
/// about to iretq into. Pick funnels are gated by resume_frame_usable
/// + BADRIP2, but park-arm/live same-thread returns bypass both --
/// and FF dies with rip=0 frames (ffh_v15/v16) that no funnel
/// rejects. Dump-only (still returns sp; the iretq fault that
/// follows is survivable evidence-wise because this prints first to
/// debugcon). Meta words discriminate "stack freed while live"
/// (state!=ALLOC/rc==0) from wild write (ALLOC/rc>=1). Delete with
/// the framegate diag after the FF audit.
// TEMP-DIAG (framezero timeline, T1): ring of (sp, tid, generation,
// csum) recorded at every tick save; verified at checked return. A
// mismatch is only a mutation when the entry's tid AND generation
// match the verifying return: the top-of-stack frame slot is rebuilt
// on every user->kernel entry, so a same-sp cross-generation match is
// structural reuse ([framezero-reuse]), not mutation. Generation is
// per-CPU, bumped once per tick save. Delete after FF audit.
// Gated under `diag`: per-tick fetch_add + stores otherwise.
#[cfg(feature = "diag")]
static FRAME_CSUM_SP: [core::sync::atomic::AtomicU64; 256] =
    [const { core::sync::atomic::AtomicU64::new(0) }; 256];
#[cfg(feature = "diag")]
static FRAME_CSUM_TID: [core::sync::atomic::AtomicU64; 256] =
    [const { core::sync::atomic::AtomicU64::new(0) }; 256];
#[cfg(feature = "diag")]
static FRAME_CSUM_GEN: [core::sync::atomic::AtomicU64; 256] =
    [const { core::sync::atomic::AtomicU64::new(0) }; 256];
#[cfg(feature = "diag")]
static FRAME_CSUM: [core::sync::atomic::AtomicU64; 256] =
    [const { core::sync::atomic::AtomicU64::new(0) }; 256];
#[cfg(feature = "diag")]
static FRAME_CSUM_IDX: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
/// Per-CPU kernel-entry generation (see the ring above).
#[cfg(feature = "diag")]
static FRAME_GEN: [core::sync::atomic::AtomicU64; MAX_CPUS] =
    [const { core::sync::atomic::AtomicU64::new(0) }; MAX_CPUS];
/// Tid saved with the most recent generation on this CPU (u64::MAX
/// when this tick saved nothing -- try_lock deferral path).
#[cfg(feature = "diag")]
static FRAME_LAST_TID: [core::sync::atomic::AtomicU64; MAX_CPUS] =
    [const { core::sync::atomic::AtomicU64::new(u64::MAX) }; MAX_CPUS];
/// Pre-overwrite stack_ptr of the interrupted thread on this CPU, for
/// the [framezero-range] print.
#[cfg(feature = "diag")]
static FRAME_PREV_SP: [core::sync::atomic::AtomicU64; MAX_CPUS] =
    [const { core::sync::atomic::AtomicU64::new(0) }; MAX_CPUS];

// TEMP-DIAG (framezero save-table, fz-id): lock-free ring of every
// CpuContext the tick saves, verified at the resume funnels
// (resume_with_signals / exit handoff in tasks.rs) and consumed at the
// checked tick return. Each entry records the saved frame's identity
// (tid, sp, ktop, seq), ALL twenty CpuContext words (the 15 GPR slots
// plus the iretq words rip/cs/rflags/rsp/ss -- CpuContext is
// #[repr(C)] in tasks.rs, so word index = field index) and a checksum
// over {sp, words[0..20]}. At resume the latest entry for sp is
// compared with the live frame:
//   [fz-id] CROSS-THREAD  entry tid != resuming tid -- stale stack_ptr
//                         or another thread's frame: explanation (b).
//   [fz-id] MUTATED       entry checksum != live checksum -- post-save
//                         write to the frame: explanation (a), with
//                         per-word saved->now diffs (only the words
//                         that differ).
//   [fz-id] SAVED-BAD     checksums match but the saved kernel rip is
//                         already outside .text: explanation (c), the
//                         frame was bad when saved.
//   [fz-id] NO-ENTRY      no save recorded for sp (synthetic frame:
//                         exec/clone-initial, signal scratch). Quiet
//                         unless kernel-CS with rip outside .text.
// Entries are seq-tagged and consumed at a legitimate resume, so an
// old park of the same sp cannot fire. Atomics only: no locks, no
// allocation, and the frame is never written. 256 entries x 26
// AtomicU64 = ~53 KiB of BSS: the entry count stays 256 (the original
// size choice) now that an entry covers the whole frame. Delete after
// the FF audit.
#[cfg(feature = "diag")]
const FZ_RING_LEN: usize = 256;
#[cfg(feature = "diag")]
const FZ_KTEXT_BASE: u64 = 0xffff_ffff_8000_0000;
/// CpuContext words recorded per entry: 15 GPRs + rip/cs/rflags/rsp/ss.
#[cfg(feature = "diag")]
const FZ_WORDS: usize = 20;
/// Word indices of the iretq slots inside a CpuContext.
#[cfg(feature = "diag")]
const FZ_RIP: usize = 15;
#[cfg(feature = "diag")]
const FZ_CS: usize = 16;
#[cfg(feature = "diag")]
const FZ_RFLAGS: usize = 17;
#[cfg(feature = "diag")]
const FZ_RSP: usize = 18;
#[cfg(feature = "diag")]
const FZ_SS: usize = 19;
/// CpuContext word names, index = word offset (tasks.rs field order).
#[cfg(feature = "diag")]
const FZ_WORD_NAMES: [&str; FZ_WORDS] = [
    "rax", "rbx", "rcx", "rdx", "rsi", "rdi", "rbp", "r8", "r9", "r10", "r11", "r12", "r13", "r14",
    "r15", "rip", "cs", "rflags", "rsp", "ss",
];

#[cfg(feature = "diag")]
struct FzEntry {
    /// Published last with Release; 0 = slot being rewritten. Readers
    /// re-read it after the fields (seqlock: never a torn entry).
    seq: AtomicU64,
    sp: AtomicU64,
    tid: AtomicU64,
    ktop: AtomicU64,
    /// The twenty CpuContext words, index = word offset from sp.
    frame: [AtomicU64; FZ_WORDS],
    csum: AtomicU64,
    /// Seq of the save this entry's resume consumed; `< seq` = live.
    consumed_seq: AtomicU64,
}

#[cfg(feature = "diag")]
impl FzEntry {
    const fn new() -> Self {
        Self {
            seq: AtomicU64::new(0),
            sp: AtomicU64::new(0),
            tid: AtomicU64::new(0),
            ktop: AtomicU64::new(0),
            frame: [const { AtomicU64::new(0) }; FZ_WORDS],
            csum: AtomicU64::new(0),
            consumed_seq: AtomicU64::new(0),
        }
    }
}

#[cfg(feature = "diag")]
static FZ_RING: [FzEntry; FZ_RING_LEN] = [const { FzEntry::new() }; FZ_RING_LEN];
/// Monotonic save sequence (1-based; 0 is the invalid marker).
#[cfg(feature = "diag")]
static FZ_SEQ: AtomicU64 = AtomicU64::new(1);

/// Read the twenty CpuContext words at `sp` (read-only).
#[cfg(feature = "diag")]
fn fz_read_frame(sp: u64) -> [u64; FZ_WORDS] {
    // SAFETY: sp passed the HHDM + alignment gate and holds the
    // CpuContext the interrupt handler pushed on a thread's kernel
    // stack; CpuContext is #[repr(C)] over exactly 20 u64, so the
    // [u64; 20] read covers it. Reads only (same exposure as
    // frame_csum).
    unsafe { core::ptr::read_volatile(sp as *const [u64; FZ_WORDS]) }
}

/// Mix of sp and all twenty frame words (FNV-1a).
#[cfg(feature = "diag")]
fn fz_csum(sp: u64, w: &[u64; FZ_WORDS]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64 ^ sp;
    let mut i = 0;
    while i < FZ_WORDS {
        h ^= w[i];
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
        i += 1;
    }
    h
}

/// One stable ring entry (fields copied out under the seqlock).
#[cfg(feature = "diag")]
#[derive(Clone, Copy)]
struct FzSnap {
    seq: u64,
    tid: u64,
    ktop: u64,
    frame: [u64; FZ_WORDS],
    csum: u64,
    consumed: bool,
}

/// Highest-seq published entry for `sp`. A slot being overwritten is
/// skipped (seq changed, or the field checksum does not match), never
/// returned mixed.
#[cfg(feature = "diag")]
fn fz_latest(sp: u64) -> Option<FzSnap> {
    let mut best: Option<FzSnap> = None;
    let mut i = 0;
    while i < FZ_RING_LEN {
        let e = &FZ_RING[i];
        let s1 = e.seq.load(Ordering::Acquire);
        if s1 != 0 {
            let sp_e = e.sp.load(Ordering::Relaxed);
            let tid = e.tid.load(Ordering::Relaxed);
            let ktop = e.ktop.load(Ordering::Relaxed);
            let mut w = [0u64; FZ_WORDS];
            let mut k = 0;
            while k < FZ_WORDS {
                w[k] = e.frame[k].load(Ordering::Relaxed);
                k += 1;
            }
            let csum = e.csum.load(Ordering::Relaxed);
            let consumed = e.consumed_seq.load(Ordering::Relaxed) == s1;
            let s2 = e.seq.load(Ordering::Acquire);
            // The ring is multi-writer: two saves exactly FZ_RING_LEN
            // apart can target this slot concurrently, so seq stability
            // alone is not proof against a mixed entry. The checksum is
            // recomputed from the fields read and must match the stored
            // one; a torn mix fails it with overwhelming probability.
            if s1 == s2
                && sp_e == sp
                && fz_csum(sp_e, &w) == csum
                && best.map(|b| b.seq < s1).unwrap_or(true)
            {
                best = Some(FzSnap {
                    seq: s1,
                    tid,
                    ktop,
                    frame: w,
                    csum,
                    consumed,
                });
            }
        }
        i += 1;
    }
    best
}

/// Record a saved frame at the SAVE site (`g.stack_ptr = current_stack_ptr`).
/// Fields are plain stores, then `seq` is published with Release: an
/// Acquire reader sees either the complete entry or the invalid marker.
#[cfg(feature = "diag")]
pub(crate) fn fz_record_save(sp: u64, tid: u64, ktop: u64) {
    if sp < 0xffff_8000_0000_0000 || sp & 7 != 0 {
        return;
    }
    let w = fz_read_frame(sp);
    let seq = FZ_SEQ.fetch_add(1, Ordering::Relaxed);
    let e = &FZ_RING[(seq as usize) & (FZ_RING_LEN - 1)];
    // Invalidate first: a reader that sampled the old seq before this
    // store and the new fields after it re-reads seq and sees 0/new.
    e.seq.store(0, Ordering::Relaxed);
    e.sp.store(sp, Ordering::Relaxed);
    e.tid.store(tid, Ordering::Relaxed);
    e.ktop.store(ktop, Ordering::Relaxed);
    let mut k = 0;
    while k < FZ_WORDS {
        e.frame[k].store(w[k], Ordering::Relaxed);
        k += 1;
    }
    e.csum.store(fz_csum(sp, &w), Ordering::Relaxed);
    e.consumed_seq.store(0, Ordering::Relaxed);
    e.seq.store(seq, Ordering::Release);
}

/// Mark every entry for `sp` with `seq <= upto` consumed. The resumed
/// save is `upto`; older saves of the same frame are superseded by it.
/// Consuming only the latest would let an older entry resurface as
/// "latest for sp" after the ring wraps and fire on a later resume.
/// Seq-tagged stores: a late mark landing on a reused slot writes the
/// old seq and can never hide the new entry.
#[cfg(feature = "diag")]
fn fz_consume_entries(sp: u64, upto: u64) {
    let mut i = 0;
    while i < FZ_RING_LEN {
        let e = &FZ_RING[i];
        let s1 = e.seq.load(Ordering::Acquire);
        if s1 != 0 && s1 <= upto && e.sp.load(Ordering::Relaxed) == sp {
            e.consumed_seq.store(s1, Ordering::Relaxed);
        }
        i += 1;
    }
}

/// Consume the latest entry for `sp` at the actual iretq tail (checked
/// tick return). Live-frame returns are legitimate resumes that never
/// pass resume_with_signals, so their entries must not survive to a
/// later reuse of the same stack address.
#[cfg(feature = "diag")]
pub(crate) fn fz_consume_sp(sp: u64) {
    if sp < 0xffff_8000_0000_0000 || sp & 7 != 0 {
        return;
    }
    if let Some(s) = fz_latest(sp) {
        fz_consume_entries(sp, s.seq);
    }
}

/// Last-chance check at the actual iretq tail (`switch_to_stack_and_iretq`),
/// after every funnel check and every frame mutation: if the RIP slot is
/// already outside kernel .text for a kernel-CS frame, the write happened
/// in the post-check window (or the frame never passed a funnel). Reports
/// the live words and the matching save-table entry. Read-only.
#[cfg(feature = "diag")]
#[unsafe(no_mangle)]
pub(crate) fn fz_tail_check(sp: u64) {
    if sp < 0xffff_8000_0000_0000 || sp & 7 != 0 {
        return;
    }
    let w = fz_read_frame(sp);
    // Full-shape validation, not just the kernel-rip window: a corrupted
    // frame can keep a plausible cs but carry garbage elsewhere (observed on
    // a Fedora Chromium probe: cs=0xfffffffff3bb90d8, rsp=0x9, ss=kernel
    // text -- the old check only rejected cs==8 with rip below ktext, so
    // this frame iretq'd into a kernel #GP with a user CR3 and pid=0).
    //
    // A user frame has all five hardware words (privilege change), so every
    // field is checkable. A kernel frame has only rip/cs/rflags: the rsp/ss
    // slots hold stale stack data and must NOT be validated.
    const USER_TOP: u64 = 0x0000_8000_0000_0000;
    let cs = w[FZ_CS];
    let rip = w[FZ_RIP];
    let rflags = w[FZ_RFLAGS];
    let rsp = w[FZ_RSP];
    let ss = w[FZ_SS];
    let shape_ok = if cs & 3 == 3 {
        cs == crate::arch::x86_64::gdt::USER_CODE_SELECTOR as u64
            && rip < USER_TOP
            && rsp < USER_TOP
            && ss & 3 == 3
            && rflags & 0x2 != 0
    } else {
        cs == 8
            && rflags & 0x2 != 0
            && ((rip >= FZ_KTEXT_BASE && rip < crate::tasks::ktext_bounds().1)
                || (rip >= 0xffff_ffff_a000_0000 && rip < 0xffff_ffff_c000_0000))
    };
    if shape_ok {
        return;
    }
    static N: AtomicUsize = AtomicUsize::new(0);
    if N.fetch_add(1, Ordering::Relaxed) >= 32 {
        return;
    }
    let ring = match fz_latest(sp) {
        Some(s) => {
            alloc::format!(
                "saved_seq={} saved_tid={} saved(rip={:#x} cs={:#x} rsp={:#x} ss={:#x}) consumed={}",
                s.seq,
                s.tid,
                s.frame[FZ_RIP],
                s.frame[FZ_CS],
                s.frame[FZ_RSP],
                s.frame[FZ_SS],
                s.consumed
            )
        }
        None => alloc::string::String::from("no-entry"),
    };
    crate::dprintln!(
        "[fz-tail] BAD-FRAME sp={:#x} now(rip={:#x} cs={:#x} rflags={:#x} rsp={:#x} ss={:#x}) {}",
        sp,
        rip,
        cs,
        rflags,
        rsp,
        ss,
        ring
    );
    crate::tasks::dump_frame_writers(sp, true);
}

/// Non-diag builds: keep the naked tail's single call site unconditional.
#[cfg(not(feature = "diag"))]
#[unsafe(no_mangle)]
pub(crate) fn fz_tail_check(_sp: u64) {}

/// Consume every save-table entry belonging to a stack lifetime that is
/// ending (Thread::drop). Without this, an entry whose thread never resumed
/// through a funnel can resurface after the stack VA is recycled and fire as
/// a STALE-REUSE false positive.
#[cfg(feature = "diag")]
pub(crate) fn fz_consume_stack(ktop: u64) {
    if ktop == 0 {
        return;
    }
    let mut i = 0;
    while i < FZ_RING_LEN {
        let e = &FZ_RING[i];
        let s1 = e.seq.load(Ordering::Acquire);
        if s1 != 0 && e.ktop.load(Ordering::Relaxed) == ktop {
            e.consumed_seq.store(s1, Ordering::Relaxed);
        }
        i += 1;
    }
}

/// Verify the frame a resume funnel is about to iretq into against the
/// save table. Read-only with respect to the frame; consumes the entry.
/// Prints are capped per class (32) and only fire on evidence.
#[cfg(feature = "diag")]
pub(crate) fn fz_check_resume(t: &crate::tasks::Thread, sp: u64) {
    if sp < 0xffff_8000_0000_0000 || sp & 7 != 0 {
        return;
    }
    let w = fz_read_frame(sp);
    let now = fz_csum(sp, &w);
    let sstate = t.sched_state.load(Ordering::Relaxed);
    match fz_latest(sp) {
        None => {
            // Synthetic frame (exec/clone-initial, signal scratch):
            // expected and quiet. A kernel-CS frame with a non-.text
            // rip is evidence -- BADRIP2 panics on it right after, so
            // the words are printed first.
            if w[FZ_CS] == 8 && w[FZ_RIP] < FZ_KTEXT_BASE {
                static N: AtomicUsize = AtomicUsize::new(0);
                if N.fetch_add(1, Ordering::Relaxed) < 32 {
                    crate::dprintln!(
                        "[fz-id] NO-ENTRY sp={:#x} tid={} cs={:#x} rip={:#x} rsp={:#x} ss={:#x}",
                        sp,
                        t.id,
                        w[FZ_CS],
                        w[FZ_RIP],
                        w[FZ_RSP],
                        w[FZ_SS]
                    );
                }
            }
        }
        Some(s) if s.consumed => {}
        Some(s) => {
            let age = FZ_SEQ.load(Ordering::Relaxed).saturating_sub(s.seq);
            if s.tid != t.id {
                static N: AtomicUsize = AtomicUsize::new(0);
                if N.fetch_add(1, Ordering::Relaxed) < 32 {
                    let own = t.kernel_stack_top > 69632
                        && sp >= t.kernel_stack_top - 69632
                        && sp < t.kernel_stack_top;
                    crate::dprintln!(
                        "[fz-id] CROSS-THREAD sp={:#x} saved_by={} resuming={} age={} saved_ktop={:#x} resuming_ktop={:#x} own_stack={} csum_match={} saved(rip={:#x} cs={:#x} rsp={:#x} ss={:#x}) now(rip={:#x} cs={:#x} rsp={:#x} ss={:#x})",
                        sp,
                        s.tid,
                        t.id,
                        age,
                        s.ktop,
                        t.kernel_stack_top,
                        own,
                        s.csum == now,
                        s.frame[FZ_RIP],
                        s.frame[FZ_CS],
                        s.frame[FZ_RSP],
                        s.frame[FZ_SS],
                        w[FZ_RIP],
                        w[FZ_CS],
                        w[FZ_RSP],
                        w[FZ_SS]
                    );
                }
            } else if s.csum != now {
                static N: AtomicUsize = AtomicUsize::new(0);
                // A stale save whose stack lifetime is over (the thread
                // exited or the stack VA was recycled) reads as a
                // checksum mismatch at a later, unrelated resume of the
                // same sp. Distinguish it from a real post-save write:
                // the entry's kernel_stack_top must still be THIS
                // thread's stack for the frame to be the same object.
                let same_stack = s.ktop != 0 && s.ktop == t.kernel_stack_top;
                if N.fetch_add(1, Ordering::Relaxed) < 32 {
                    // Per-word diffs, only the words that differ. Built
                    // inside the print cap: at most 32 formats per boot.
                    let mut diffs = alloc::string::String::new();
                    let mut k = 0;
                    while k < FZ_WORDS {
                        if s.frame[k] != w[k] {
                            if !diffs.is_empty() {
                                diffs.push(' ');
                            }
                            diffs.push_str(&alloc::format!(
                                "{}:{:#x}->{:#x}",
                                FZ_WORD_NAMES[k],
                                s.frame[k],
                                w[k]
                            ));
                        }
                        k += 1;
                    }
                    crate::dprintln!(
                        "[fz-id] {} sp={:#x} tid={} age={} same_stack={} saved_ktop={:#x} now_ktop={:#x} diffs=[{}] sigmask={:#x} pending={:#x} sstate={:#x}",
                        if same_stack { "MUTATED" } else { "STALE-REUSE" },
                        sp,
                        t.id,
                        age,
                        same_stack,
                        s.ktop,
                        t.kernel_stack_top,
                        diffs,
                        t.sigmask,
                        t.pending,
                        sstate
                    );
                }
            } else if s.frame[FZ_CS] == 8 && s.frame[FZ_RIP] < FZ_KTEXT_BASE {
                // Checksum matches: nothing wrote the frame since the
                // save -- it was saved bad (explanation (c)).
                static N: AtomicUsize = AtomicUsize::new(0);
                if N.fetch_add(1, Ordering::Relaxed) < 32 {
                    crate::dprintln!(
                        "[fz-id] SAVED-BAD sp={:#x} tid={} age={} rip={:#x} cs={:#x} rsp={:#x} ss={:#x}",
                        sp,
                        t.id,
                        age,
                        s.frame[FZ_RIP],
                        s.frame[FZ_CS],
                        s.frame[FZ_RSP],
                        s.frame[FZ_SS]
                    );
                }
            }
            fz_consume_entries(sp, s.seq);
        }
    }
}

#[cfg(feature = "diag")]
fn frame_csum(sp: u64) -> u64 {
    // SAFETY: caller gates sp to HHDM kernel territory, aligned.
    let w = unsafe { core::ptr::read_volatile(sp as *const [u64; 20]) };
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut i = 0;
    while i < 20 {
        h ^= w[i];
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
        i += 1;
    }
    h ^ sp
}

pub(crate) extern "C" fn timer_tick_on_core_checked(current_stack_ptr: u64, from_yield: u64) -> u64 {
    let sp = timer_tick_on_core_inner(current_stack_ptr, from_yield);
    // A zero return would make the naked tail (`mov rsp, rax; call
    // finish_switch`) push a return address at address -8: a double fault
    // whose frame names nothing (cr2=0xfffffffffffffff8, observed on the
    // Fedora Chromium probe). No path is supposed to return 0; keep the
    // live frame and name the bug instead of dying undiagnosably.
    if sp == 0 || sp < 0xffff_8000_0000_0000 || sp & 7 != 0 {
        let cpu = current_cpu_id() as usize;
        let tid = CPUS[cpu]
            .try_lock()
            .and_then(|g| g.as_ref().and_then(|c| c.current.clone()))
            .and_then(|h| h.try_lock().map(|t| t.id));
        crate::dprintln!(
            "[tick-zero-sp] inner returned {:#x}: cpu={} cur={:#x} yield={} picked_tid={:?}",
            sp, cpu, current_stack_ptr, from_yield, tid
        );
        return current_stack_ptr;
    }
    // Stash lifetime fix: FAULT_TID/PROC are only valid during the
    // dispatch's resume window (nested faults inside
    // resume_with_signals). Leaving them set afterwards makes every
    // later fault_tid() on this CPU return the last dispatched
    // thread -- false SAME-CPU/SLEEPMUTEX reentry panics (holder_tid
    // tags also misattribute). Clear on every tick return; diverge
    // paths (idle/exit) clear at their entries (idle loop below,
    // exit funnel in tasks.rs).
    crate::tasks::fault_stash_clear();
    // TEMP-DIAG (framezero-range): a PICKED return (sp != the live
    // frame of this tick) must land inside the picked thread's own
    // kernel stack. Live returns are exempt (morph windows run on
    // the old stack). Identity pairing is what rip/cs checks cannot
    // see. Delete after FF audit.
    #[cfg(feature = "diag")]
    if sp != current_stack_ptr && sp >= 0xffff_8000_0000_0000 && sp & 7 == 0 {
        let cpu = current_cpu_id() as usize;
        let picked = crate::smp::CPUS[cpu].try_lock().and_then(|slot| {
            slot.as_ref().and_then(|c| c.current.clone())
        });
        if let Some(th) = picked {
            let g = th.lock();
            let ktop = g.kernel_stack_top;
            if ktop > 69632 && !(sp >= ktop - 69632 && sp < ktop) {
                static NR: core::sync::atomic::AtomicU32 =
                    core::sync::atomic::AtomicU32::new(0);
                if NR.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 16 {
                    crate::dprintln!(
                        "[framezero-range] tid={} sp={:#x} ktop={:#x} prev_saved_sp={:#x}",
                        g.id, sp, ktop,
                        FRAME_PREV_SP[cpu].load(core::sync::atomic::Ordering::Relaxed)
                    );
                }
            }
        }
    }
    // TEMP-DIAG (framezero timeline, T1): verify the returned frame
    // against the save-time ring. Only an entry whose tid AND
    // generation match this return is a mutation candidate; a same-sp
    // match from an older generation (or another owner) is structural
    // reuse -- the top-of-stack frame slot is rebuilt on every kernel
    // entry ([framezero-reuse], not [framezero-mut]).
    #[cfg(feature = "diag")]
    if sp >= 0xffff_8000_0000_0000 && sp & 7 == 0 {
        let cpu = current_cpu_id() as usize;
        let now = FRAME_CSUM_IDX.load(core::sync::atomic::Ordering::Relaxed) as usize;
        let cur_gen = FRAME_GEN[cpu].load(core::sync::atomic::Ordering::Relaxed)
            | ((cpu as u64) << 56);
        let saved_tid = FRAME_LAST_TID[cpu].load(core::sync::atomic::Ordering::Relaxed);
        let mut k = 1usize;
        while k <= 256 && k <= now {
            let idx = (now - k) & 255;
            if FRAME_CSUM_SP[idx].load(core::sync::atomic::Ordering::Relaxed) == sp {
                let want = FRAME_CSUM[idx].load(core::sync::atomic::Ordering::Relaxed);
                let e_gen = FRAME_CSUM_GEN[idx].load(core::sync::atomic::Ordering::Relaxed);
                let e_tid = FRAME_CSUM_TID[idx].load(core::sync::atomic::Ordering::Relaxed);
                // Owner tid of sp at this return: the live frame is the
                // interrupted thread (saved this tick); a picked frame
                // belongs to CPUS[cpu]'s current thread.
                let owner_tid = if sp == current_stack_ptr {
                    saved_tid
                } else {
                    CPUS[cpu]
                        .try_lock()
                        .and_then(|slot| slot.as_ref().and_then(|c| c.current.clone()))
                        // SAFETY: id is immutable after Thread::new and
                        // the handle keeps the allocation alive; read
                        // via data_ptr to avoid Thread.lock() in the
                        // tick path (AGENTS §16.12 class).
                        .map(|th| unsafe { (*th.data_ptr()).id })
                        .unwrap_or(u64::MAX)
                };
                let same_identity = e_gen == cur_gen && e_tid == owner_tid && e_tid != u64::MAX;
                // Only a changed frame is evidence; an unchanged cross-gen
                // match is plain reuse.
                let csum_changed = want != 0 && want != frame_csum(sp);
                // A live return with no save this tick (Thread try_lock
                // deferral) has no trusted baseline: the ring entry may
                // predate the frame now at sp (structural false positive).
                let baseline_ok = sp != current_stack_ptr || saved_tid != u64::MAX;
                if baseline_ok && !same_identity {
                    static NR: core::sync::atomic::AtomicU32 =
                        core::sync::atomic::AtomicU32::new(0);
                    if csum_changed && NR.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 64 {
                        crate::dprintln!(
                            "[framezero-reuse] sp={:#x} saved_tid={} owner_tid={} saved_gen={:#x} cur_gen={:#x} age={} saved_csum={:#x} now_csum={:#x}",
                            sp, e_tid, owner_tid, e_gen, cur_gen, k, want, frame_csum(sp)
                        );
                        // Any stamp on this frame names a mutator that
                        // ran across generations (the T2 signal).
                        crate::tasks::dump_frame_writers(sp, true);
                    }
                } else if baseline_ok && csum_changed {
                    static NM: core::sync::atomic::AtomicU32 =
                        core::sync::atomic::AtomicU32::new(0);
                    if NM.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 8 {
                        crate::dprintln!(
                            "[framezero-mut] sp={:#x} tid={} saved_csum={:#x} now_csum={:#x} age={}",
                            sp, e_tid, want, frame_csum(sp), k
                        );
                        // TEMP-DIAG: dump current words -- the anomalous
                        // slot (zeroed/shifted) localizes the writer.
                        // SAFETY: sp passed HHDM+align gate above.
                        let w = unsafe { core::ptr::read_volatile(sp as *const [u64; 20]) };
                        crate::dprintln!(
                            "[framezero-mut] w0={:#x} w3={:#x} w11={:#x} w14={:#x} w15rip={:#x} w16cs={:#x} w17fl={:#x}",
                            w[0], w[3], w[11], w[14], w[15], w[16], w[17]
                        );
                        // TEMP-DIAG (T4 alias audit): the frame page
                        // must be kernel-only with refcount 1. A USER
                        // leaf or rc>1 proves a PTE/COW alias (H3);
                        // healthy meta + no writer stamp points at a
                        // stale stack_ptr dispatch (H1). Resolve the
                        // PFN from the leaf's physical address (the
                        // stack's HHDM identity is not assumed).
                        let page = sp & !0xfffu64;
                        let pte = crate::memory::space::probe_leaf_pte(
                            Current::root(),
                            sp,
                        );
                        match pte {
                            Some((bits, phys)) => {
                                crate::dprintln!(
                                    "[framezero-alias] page={:#x} pte={:#x} phys={:#x} user={} rw={}",
                                    page,
                                    bits,
                                    phys,
                                    bits & 4 != 0,
                                    bits & 2 != 0
                                );
                                let pfn = (phys >> 12) as usize;
                                match crate::memory::frame::page_meta_diag_words(pfn) {
                                    Some((st, rc, pcp, fl)) => crate::dprintln!(
                                        "[framezero-alias] pfn={:#x} state={} rc={} in_pcp={} flags={:#x}",
                                        pfn, st, rc, pcp, fl
                                    ),
                                    None => crate::dprintln!(
                                        "[framezero-alias] pfn={:#x} <no meta>",
                                        pfn
                                    ),
                                }
                            }
                            None => crate::dprintln!("[framezero-alias] page={:#x} pte=<none>", page),
                        }
                        // TEMP-DIAG (T2): name the saved-frame writer.
                        crate::tasks::dump_frame_writers(sp, false);
                        // TEMP-DIAG: arm DR watchpoint on this frame
                        // (one-shot; #DB handler names the writer).
                        if !WP_ARMED.swap(true, core::sync::atomic::Ordering::AcqRel) {
                            WP_SP.store(sp, core::sync::atomic::Ordering::Relaxed);
                            crate::dprintln!(
                                "[wp-arm] sp={:#x} tid={} ring_tid={}",
                                sp,
                                crate::tasks::fault_tid(),
                                e_tid
                            );
                        }
                    }
                }
                break;
            }
            k += 1;
        }
    }
    // TEMP-DIAG (framezero trace): log every return into the
    // deterministic FF-main stack range (top 0xffff8000781f1000 in
    // all ffh_v15+ runs) so the faulting return is in the log with
    // live/picked + from_yield context. Delete after FF audit.
    #[cfg(feature = "diag")]
    if sp >= 0xffff_8000_0781_0000u64.wrapping_sub(69632)
        && sp < 0xffff_8000_0781_0000u64
        && sp & 7 == 0
    {
        // SAFETY: sp in HHDM kernel-stack territory (gate above).
        let ctx = unsafe { &*(sp as *const crate::tasks::CpuContext) };
        static NT: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
        if NT.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 400 {
            crate::dprintln!(
                "[fzret] sp={:#x} rip={:#x} cs={:#x} live={} from_yield={}",
                sp, ctx.rip, ctx.cs, sp == current_stack_ptr, from_yield
            );
        }
    }
    if sp >= 0xffff_8000_0000_0000 && sp & 7 == 0 {
        // SAFETY: sp is HHDM kernel-stack territory by the gate
        // above (same exposure as resume_frame_usable reads).
        let ctx = unsafe { &*(sp as *const crate::tasks::CpuContext) };
        let bad = (ctx.cs == 8 && ctx.rip < 0xffff_ffff_8000_0000)
            || (ctx.cs == crate::arch::x86_64::gdt::USER_CODE_SELECTOR as u64 && ctx.rip == 0)
            || (ctx.cs != 8
                && ctx.cs != crate::arch::x86_64::gdt::USER_CODE_SELECTOR as u64);
        // TEMP-DIAG containment (framezero bisect): refuse to return
        // a bad frame to the naked handler -- park this CPU instead.
        // If FF still panics rip=0, the return bypasses tick/yield;
        // if it proceeds, the bad return IS here (and we contained
        // it). Live-frame returns (sp == current_stack_ptr) are
        // exempt: parking here on a live frame strands the CPU
        // mid-handler; those returns are the handler's own pushes
        // and cannot be born-bad (framesave-bad covers them).
        if bad && sp != current_stack_ptr {
            static NB: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
            if NB.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 8 {
                crate::dprintln!(
                    "[framezero-block] refusing bad return sp={:#x} rip={:#x} cs={:#x} live={:#x}",
                    sp, ctx.rip, ctx.cs, current_stack_ptr
                );
            }
            cpu_idle_loop(current_cpu_id() as usize);
        }
        if bad {
            static N: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
            if N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 8 {
                crate::dprintln!(
                    "[framezero] sp={:#x} rip={:#x} cs={:#x} rsp={:#x} ss={:#x} from_yield={}",
                    sp, ctx.rip, ctx.cs, ctx.rsp, ctx.ss, from_yield
                );
                let page = sp & !0xfffu64;
                for d in [-1i64, 0, 1] {
                    let pg = (page as i64 + d * 4096) as u64;
                    if pg >= 0xffff_8000_0000_0000 {
                        let pfn = ((pg - 0xffff_8000_0000_0000) >> 12) as usize;
                        match crate::memory::frame::page_meta_diag_words(pfn) {
                            Some((st, rc, pcp, fl)) => crate::dprintln!(
                                "[framezero] pg {:#x} state={} rc={} in_pcp={} flags={:#x}",
                                pg, st, rc, pcp, fl
                            ),
                            None => crate::dprintln!("[framezero] pg {:#x} <no meta>", pg),
                        }
                    }
                }
            }
        }
    }
    // TEMP-DIAG (fz-id): the tick return is the iretq tail for
    // live-frame returns too (they bypass resume_with_signals); consume
    // the entry so a later reuse of this stack address cannot fire it.
    #[cfg(feature = "diag")]
    fz_consume_sp(sp);
    sp
}

extern "C" fn timer_tick_on_core_inner(current_stack_ptr: u64, from_yield: u64) -> u64 {
    let from_yield = from_yield != 0;
    let cpu_id = current_cpu_id();
    // Yield-entry stamp (YIELD-WEDGE-RCA): the tick at which this
    // `int 0x81` was entered plus the interrupted RIP, so a later
    // shootdown timeout can name a CPU stuck in the yield path.
    // `yield_from_cli` records that the yield ran at IF=0 -- the
    // mm-lock controlled reschedule, which by construction holds outer
    // cli locks across the switch. The pick below prefers a
    // preemptible handoff target in that case.
    let mut yield_from_cli = false;
    if from_yield {
        YIELD_ENTER_TICK[cpu_id as usize].store(
            crate::time::TICKS.load(Ordering::Relaxed) as u64,
            Ordering::Relaxed,
        );
        YIELD_TARGET_RIP[cpu_id as usize].store(0, Ordering::Relaxed);
        if current_stack_ptr >= 0xffff_8000_0000_0000 && current_stack_ptr & 7 == 0 {
            // SAFETY: naked-handler-pushed CpuContext on this CPU's own
            // kernel stack; shape-checked, read-only (same access as
            // resume_frame_usable).
            let ctx = unsafe { &*(current_stack_ptr as *const crate::tasks::CpuContext) };
            YIELD_ENTER_RIP[cpu_id as usize].store(ctx.rip, Ordering::Relaxed);
            yield_from_cli = ctx.rflags & 0x200 == 0;
        }
    }
    // Liveness heartbeat (see CPU_HEARTBEATS): bumped even on the
    // no_preempt early return below so a CPU spinning in a shootdown
    // wait still reads as alive to a peer's timeout confirmation.
    CPU_HEARTBEATS[cpu_id as usize].fetch_add(1, Ordering::Relaxed);
    // TEMP-DIAG (T1): no save yet this tick; the save block below
    // stamps the tid that the checked return may trust.
    #[cfg(feature = "diag")]
    FRAME_LAST_TID[current_cpu_id() as usize].store(u64::MAX, Ordering::Relaxed);
    // TEMP-DIAG framezero watchpoint maintenance (see WP_ARMED).
    #[cfg(feature = "diag")]
    {
        let cpu = current_cpu_id() as usize;
        if WP_ARMED.load(Ordering::Relaxed) {
            if !WP_PROG[cpu].load(Ordering::Relaxed) {
                wp_program(WP_SP.load(Ordering::Relaxed));
                WP_PROG[cpu].store(true, Ordering::Relaxed);
            }
        } else if WP_PROG[cpu].load(Ordering::Relaxed) {
            WP_PROG[cpu].store(false, Ordering::Relaxed);
            // SAFETY: the TEMP-DIAG watchpoint code owns this CPU's debug
            // registers (WP_PROG is its per-CPU claim).
            unsafe {
                crate::arch::x86_64::debug::disarm_hw_breakpoints();
            }
        }
    }
    // Shootdown wait in progress on this CPU: tick accounting already
    // happened in the handler; do not schedule away (nested fault ->
    // nested shootdown -> same-CPU lock reentry). IPIs still land.
    if with_cpu_state_ref(|st| st.no_preempt) > 0 {
        return current_stack_ptr;
    }
    // try_lock deferral (v100 FF FRAME deadlock): the interrupted
    // context on this CPU may hold CPUS[me] across a slab free
    // (with_current_process); a blocking acquire here self-deadlocks
    // the tick with IF=0 (FRAME held by the interrupted epilogue).
    // Defer preemption one tick: return the live frame; the timer
    // was already rearmed by the handler before this call.
    let mut cpu_slot = match CPUS[cpu_id as usize].try_lock() {
        Some(g) => g,
        None => return current_stack_ptr,
    };

    if let Some(current) = take_current_atomic(cpu_slot.as_mut().unwrap()) {
        // Dead sibling (exec purge marked it while it was current
        // here): exit instead of continuing in the torn-down AS.
        // Voluntary exits never mark Dead (see exit_thread_internal),
        // so this only fires for purged threads.
        if crate::sched_rq::state_of(&current) == crate::sched_rq::ST_DEAD {
            drop(cpu_slot);
            crate::tasks::set_current_thread(Some(current));
            crate::tasks::exit_current_thread(0);
        }
        // INVARIANT: current.lock().stack_ptr must always point at this thread's own
        // CpuContext inside its kernel stack (kernel_stack_top - THREAD_FRAME_SIZE).
        // Store it here so the thread has a persistent resume frame. This must
        // run on *every* tick, including the int 0x81 yield path: a thread that
        // blocks before the first timer tick (e.g. sh on stdin) would otherwise
        // keep the consumed exec frame and double-fault on re-dispatch.
        // try_lock deferral (same class as cpu_slot above): if the
        // interrupted context holds this Thread lock on this CPU,
        // reinstall current and return the live frame unchanged.
        // Scoped so the guard drops before `current` moves below.
        let mut saved_tid = u64::MAX;
        let saved_ok = {
            match current.try_lock() {
                Some(mut g) => {
                    // Pre-overwrite value for the [framezero-range] print
                    // (the post-assign read made own_stack_ptr tautological).
                    #[cfg(feature = "diag")]
                    FRAME_PREV_SP[current_cpu_id() as usize]
                        .store(g.stack_ptr, core::sync::atomic::Ordering::Relaxed);
                    g.stack_ptr = current_stack_ptr;
                    saved_tid = g.id;
                    // TEMP-DIAG (fz-id): record the saved frame identity
                    // + iretq words for verification at the resume funnel.
                    #[cfg(feature = "diag")]
                    fz_record_save(current_stack_ptr, g.id, g.kernel_stack_top);
                    true
                }
                None => false,
            }
        };
        // saved_tid feeds the diag timeline ring only; keep it "read" in
        // default builds so its assignment is not dead-store-warned.
        #[cfg(not(feature = "diag"))]
        let _ = saved_tid;
        if !saved_ok {
            install_current_atomic(cpu_slot.as_mut().unwrap(), Some(current));
            return current_stack_ptr;
        }
        // TEMP-DIAG (framezero timeline, T1): record (sp, tid,
        // generation, csum). Generation is per-CPU and bumped once per
        // save; a return only trusts entries from its own generation.
        #[cfg(feature = "diag")]
        if current_stack_ptr >= 0xffff_8000_0000_0000 && current_stack_ptr & 7 == 0 {
            let cpu = current_cpu_id() as usize;
            let generation = (FRAME_GEN[cpu]
                .fetch_add(1, core::sync::atomic::Ordering::Relaxed)
                .wrapping_add(1))
                | ((cpu as u64) << 56);
            let idx =
                FRAME_CSUM_IDX.fetch_add(1, core::sync::atomic::Ordering::Relaxed) as usize & 255;
            FRAME_CSUM_SP[idx].store(current_stack_ptr, core::sync::atomic::Ordering::Relaxed);
            FRAME_CSUM_TID[idx].store(saved_tid, core::sync::atomic::Ordering::Relaxed);
            FRAME_CSUM_GEN[idx].store(generation, core::sync::atomic::Ordering::Relaxed);
            FRAME_LAST_TID[cpu].store(saved_tid, core::sync::atomic::Ordering::Relaxed);
            FRAME_CSUM[idx].store(
                frame_csum(current_stack_ptr),
                core::sync::atomic::Ordering::Relaxed,
            );
        }
        // TEMP-DIAG (framesave-bad): validate the just-saved frame.
        // A tick-saved frame is born of the handler push above, so
        // rip/cs must be sane NOW; if bad, the interrupted thread
        // was already running on a forged/corrupt frame (birth
        // defect upstream) -- distinguishing that from post-save
        // corruption of a parked frame. Delete after FF audit.
        #[cfg(feature = "diag")]
        {
            let sp = current_stack_ptr;
            if sp >= 0xffff_8000_0000_0000 && sp & 7 == 0 {
                // SAFETY: sp is the handler-pushed frame on the
                // interrupted thread's own kernel stack (HHDM).
                let ctx = unsafe { &*(sp as *const crate::tasks::CpuContext) };
                // Range identity: the saved sp must lie inside THIS
                // thread's own kernel-stack allocation. A valid-shaped
                // frame at a foreign stack (gs:[0] stale / cross-paired
                // save) passes rip/cs checks but fails this.
                let (tid, ktop, rcpu, sstate) = {
                    let g = current.lock();
                    (
                        g.id,
                        g.kernel_stack_top,
                        g.running_cpu.load(Ordering::Relaxed),
                        g.sched_state.load(Ordering::Relaxed) & 0xff,
                    )
                };
                // tid1 (init) legitimately runs on the bootstrap stack
                // outside its kernel_stack_top range -- exempt it from
                // the range arm only (rip/cs arms still apply).
                let in_own = tid == 1
                    || (ktop > 69632 && sp >= ktop - 69632 && sp < ktop);
                // Which CPU's idle stack is sp in, if any? The idle
                // loop can leave a stale `current` installed while
                // running on the idle stack; that window is benign and
                // must be told apart from a real foreign-stack run.
                let mut idle_cpu = u64::MAX;
                for ci in 0..MAX_CPUS {
                    let top = IDLE_STACK_TOPS[ci].load(Ordering::Relaxed);
                    if top > 69632 && sp >= top - 69632 && sp < top {
                        idle_cpu = ci as u64;
                        break;
                    }
                }
                let bad = (ctx.cs == 8 && ctx.rip < 0xffff_ffff_8000_0000)
                    || (ctx.cs == crate::arch::x86_64::gdt::USER_CODE_SELECTOR as u64
                        && ctx.rip == 0)
                    || (ctx.cs != 8
                        && ctx.cs != crate::arch::x86_64::gdt::USER_CODE_SELECTOR as u64)
                    || !in_own;
                if bad {
                    static N: core::sync::atomic::AtomicU32 =
                        core::sync::atomic::AtomicU32::new(0);
                    if N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 64 {
                        crate::dprintln!(
                            "[framesave-bad] tid={} sp={:#x} rip={:#x} cs={:#x} rsp={:#x} ktop={:#x} in_own={} no_preempt={} running_cpu={} sstate={} idle_cpu={}",
                            tid, sp, ctx.rip, ctx.cs, ctx.rsp, ktop, in_own,
                            with_cpu_state_ref(|st| st.no_preempt), rcpu, sstate, idle_cpu
                        );
                    }
                }
            }
        }
        current.lock().fpu_save();

        // Account CPU time used by the current thread, by TSC delta
        // since last accounting (tick periods vary under tickless
        // rearm; Ferrite accounts elapsed-at-switch the same way).
        {
            let now_tsc = Current::cycles();
            let elapsed_ms = {
                let mut g = current.lock();
                if g.last_account_tsc == 0 {
                    g.last_account_tsc = now_tsc;
                    0u64
                } else {
                    let khz = crate::prof::tsc_khz().max(1);
                    // Remainder-preserving accounting (v84 prevwin
                    // livelock): snap the base to dispatch time only
                    // after a >1ms gap (thread was preempted/sleeping
                    // -- not chargeable); same-thread continuations
                    // keep the sub-ms remainder so 750us MIN_RUN ticks
                    // still accumulate into whole-ms charges.
                    if g.last_sched_in_tsc > g.last_account_tsc.wrapping_add(khz) {
                        g.last_account_tsc = g.last_sched_in_tsc;
                    }
                    let d = now_tsc.wrapping_sub(g.last_account_tsc) / khz;
                    if d > 0 {
                        // Advance by the CHARGED amount only; the
                        // sub-ms remainder stays for the next tick.
                        g.last_account_tsc =
                            g.last_account_tsc.wrapping_add(d.saturating_mul(khz));
                    }
                    d
                }
            };
            if elapsed_ms > 0 {
                crate::sched::sched_account(&current, elapsed_ms);
            }
        }

        // TEMP-DIAG: periodic lost-thread scan (CPU0 only).
        #[cfg(feature = "diag")]
        if cpu_id == 0 {
            diag_scan_lost_threads(current.lock().id);
        }

        // Check if the current thread requested to be blocked
        let pending = current.lock().pending_block;

        // Wake-while-running consumption (Ferrite WAKE_PENDING): a
        // waker that found this thread RUNNING set the bit instead of
        // enqueueing it. Consume it here: skip the park and fall into
        // the preempt/resume logic below (frame is saved correctly).
        let pending = if crate::sched_rq::on_cpu_of(&current) == crate::sched_rq::OC_WAKE_PENDING {
            crate::sched_rq::clear_wake_pending(&current);
            current.lock().pending_block = None;
            None
        } else {
            pending
        };
        let mut parked_handle = if pending.is_some() {
            Some(current.clone())
        } else {
            None
        };

        if let Some(target) = pending {
            match target {
                crate::tasks::PendingBlock::Keyboard => {
                    // SMP lost-wakeup closure: a keystroke ISR on another core
                    // can push into STDIN_BUFFER in the window between the
                    // reader seeing it empty and this park. Its wake finds an
                    // empty KEYBOARD_WAIT_QUEUE, so nothing reschedules the
                    // reader and the char is stuck forever. Register first,
                    // then re-check the buffer. try_lock (never block) so we
                    // don't deadlock against the ISR's STDIN -> SCHEDULER
                    // order while holding SCHEDULER -> CPUS[k] here. If the
                    // ISR holds the buffer lock, it is mid-push and will wake
                    // us (we are already in the queue).
                    let mut wq = crate::tasks::KEYBOARD_WAIT_QUEUE.lock();
                    wq.push_back(current);
                    // Re-check the per-VT tty queues rather than the old
                    // global STDIN_BUFFER, which no longer receives
                    // keystrokes. Every VT is probed, not just the active one:
                    // a reader parked on /dev/tty2 must not sleep through input
                    // that arrived while VT 2 was on screen.
                    //
                    // `has_input` try_locks internally and never blocks, so
                    // this cannot deadlock against the ISR's TTYS -> SCHEDULER
                    // order while holding SCHEDULER -> CPUS[k] here. A failed
                    // try_lock reports "no data", which is safe: the holder is
                    // mid-push and its wake-up finds this thread in the queue.
                    let has_data = (1..=crate::graphics::vt::MAX_VTS as u16)
                        .any(|n| crate::tty::has_input(n));
                    if has_data {
                        // Identity-checked pop (SocketWait-arm precedent):
                        // a peer CPU parking after us would otherwise hand
                        // us ITS handle while we resume on our own live
                        // frame -- installed-current/live-frame swap across
                        // CPUs (garbage-dispatch class). A waker-drained
                        // queue (back is gone) likewise falls through to
                        // the park outcome below.
                        let still_ours = wq.back().map_or(false, |t| {
                            alloc::sync::Arc::ptr_eq(
                                t,
                                parked_handle.as_ref().unwrap(),
                            )
                        });
                        if still_ours {
                            let resumed = wq.pop_back().unwrap();
                            drop(wq);
                            resumed.lock().pending_block = None;
                            crate::sched_rq::clear_wake_pending(&resumed);
                            install_current_atomic(cpu_slot.as_mut().unwrap(), Some(resumed));
                            return current_stack_ptr;
                        }
                    }
                    drop(wq);
                }
                crate::tasks::PendingBlock::ChildWait => {
                    // Register-then-recheck: push first, then probe for a
                    // zombie. Exit sets zombie status before its queue
                    // sweep, so either the probe sees it here or the
                    // sweep drains us after the push. Blocking lock on
                    // the process (innermost, AGENTS §1): try_lock +
                    // assume-no-zombie loses the wake forever when the
                    // sweep already ran (v98 vmstress stall).
                    // Move (not clone) `current` into the queue: every arm of
                    // this match then consumes it, so no ThreadHandle local
                    // survives the match for the diverging post-park paths to
                    // abandon (AGENTS §16.16). The parked clone keeps the
                    // handle alive for this frame's recheck.
                    crate::tasks::CHILD_WAIT_QUEUE.lock().push_back(current);
                    // Blocking lock (not try_lock): assuming no-zombie
                    // on contention loses the wake forever when the
                    // exit sweep already ran (v98 vmstress stall:
                    // leader asleep in ChildWait beside its zombie).
                    // Order: cpu_slot -> Thread -> process (innermost,
                    // AGENTS S1); parent->child matches sys_wait4.
                    //
                    // The probe covers the ptrace-stop state as well as
                    // the zombie. A ptrace stop marks the child
                    // `ProcessStatus::Stopped` and wakes its tracer
                    // (`ptrace_stop_common`) without setting SIGCHLD and
                    // without a zombie, so a stop landing before this
                    // push was invisible both to wait4's pre-park scan
                    // and to the zombie-only probe here -- the tracer
                    // then slept through its own tracee's stop. The
                    // tracer relationship is matched so a non-traced
                    // job-control stop is never probed: a wait4 without
                    // WUNTRACED would not report it and would bounce
                    // this park forever.
                    let has_waitable = {
                        let ph = parked_handle.as_ref().unwrap();
                        let g = ph.lock();
                        let p = g.process.lock();
                        let me = p.pid;
                        p.children.iter().any(|c| {
                            let cg = c.lock();
                            cg.status == crate::tasks::ProcessStatus::Zombie
                                || (cg.status == crate::tasks::ProcessStatus::Stopped
                                    && cg.tracer_pid == me)
                        })
                    };
                    if has_waitable {
                        let cur = parked_handle.take().unwrap();
                        crate::tasks::remove_thread_from_wait_queue(&cur, &target);
                        cur.lock().pending_block = None;
                        crate::sched_rq::clear_wake_pending(&cur);
                        install_current_atomic(cpu_slot.as_mut().unwrap(), Some(cur));
                        return current_stack_ptr;
                    }
                }
                crate::tasks::PendingBlock::VforkWait => {
                    // Register-then-recheck (audit B): push first, then
                    // probe the sticky done flag on this thread. A
                    // release racing the push either drains us in
                    // release_vfork (claim; WAKE_PENDING consumed at
                    // the fallthrough) or latches the flag before this
                    // probe (resume here; park_vfork_done's loop
                    // re-tests). A missing vfork_wait counts as done:
                    // the loop re-tests the captured Arc and re-parks
                    // if it is not actually latched. A purged parent
                    // (ST_DEAD) takes the generic outcome==1 fallthrough
                    // below and aborts the sleep.
                    // Move (not clone) `current` (see ChildWait arm).
                    crate::tasks::VFORK_WAIT_QUEUE.lock().push_back(current);
                    let done = parked_handle.as_ref().unwrap().lock().vfork_wait.as_ref().map(|a| a.load(core::sync::atomic::Ordering::Acquire) != 0).unwrap_or(true);
                    if done {
                        let cur = parked_handle.take().unwrap();
                        crate::tasks::remove_thread_from_wait_queue(&cur, &target);
                        cur.lock().pending_block = None;
                        crate::sched_rq::clear_wake_pending(&cur);
                        install_current_atomic(cpu_slot.as_mut().unwrap(), Some(cur));
                        return current_stack_ptr;
                    }
                }
                crate::tasks::PendingBlock::PipeWait => {
                    // Register-then-recheck (seq lost-wakeup closure
                    // without SCHEDULER serialization): push first,
                    // then compare seq. A wake racing the push either
                    // drains us (claim; WAKE_PENDING consumed at the
                    // fallthrough) or bumps PIPE_WAKE_SEQ before our
                    // compare (resume here and re-check readiness).
                    let baseline = current.lock().pipe_seq_baseline;
                    crate::tasks::PIPE_WAIT_QUEUE.lock().push_back(current);
                    let seq = crate::tasks::PIPE_WAKE_SEQ
                        .load(core::sync::atomic::Ordering::Relaxed);
                    if seq != baseline {
                        let cur = parked_handle.take().unwrap();
                        crate::tasks::remove_thread_from_wait_queue(&cur, &target);
                        cur.lock().pipe_seq_baseline = seq;
                        cur.lock().pending_block = None;
                        crate::sched_rq::clear_wake_pending(&cur);
                        install_current_atomic(cpu_slot.as_mut().unwrap(), Some(cur));
                        return current_stack_ptr;
                    }
                }
                // ponytail: epoll parks on the pipe queue (broad wakes) with
                // deadline expiry via the tick sweep; see PendingBlock docs.
                crate::tasks::PendingBlock::EpollWait { .. } => {
                    // Register-then-recheck (seq lost-wakeup closure
                    // without SCHEDULER serialization): push first,
                    // then compare seq. A wake racing the push either
                    // drains us (claim; WAKE_PENDING consumed at the
                    // fallthrough) or bumps PIPE_WAKE_SEQ before our
                    // compare (resume here and re-check readiness).
                    let baseline = current.lock().pipe_seq_baseline;
                    crate::tasks::PIPE_WAIT_QUEUE.lock().push_back(current);
                    let seq = crate::tasks::PIPE_WAKE_SEQ
                        .load(core::sync::atomic::Ordering::Relaxed);
                    if seq != baseline {
                        let cur = parked_handle.take().unwrap();
                        crate::tasks::remove_thread_from_wait_queue(&cur, &target);
                        cur.lock().pipe_seq_baseline = seq;
                        cur.lock().pending_block = None;
                        crate::sched_rq::clear_wake_pending(&cur);
                        install_current_atomic(cpu_slot.as_mut().unwrap(), Some(cur));
                        return current_stack_ptr;
                    }
                }
                crate::tasks::PendingBlock::PipeWaitDeadline { .. } => {
                    // Register-then-recheck (see PipeWait arm): push
                    // first, then compare seq; the tick sweep expires
                    // the deadline and broad pipe wakes arrive early.
                    let baseline = current.lock().pipe_seq_baseline;
                    crate::tasks::PIPE_WAIT_QUEUE.lock().push_back(current);
                    let seq = crate::tasks::PIPE_WAKE_SEQ
                        .load(core::sync::atomic::Ordering::Relaxed);
                    if seq != baseline {
                        let cur = parked_handle.take().unwrap();
                        crate::tasks::remove_thread_from_wait_queue(&cur, &target);
                        cur.lock().pipe_seq_baseline = seq;
                        cur.lock().pending_block = None;
                        crate::sched_rq::clear_wake_pending(&cur);
                        install_current_atomic(cpu_slot.as_mut().unwrap(), Some(cur));
                        return current_stack_ptr;
                    }
                }
                crate::tasks::PendingBlock::SocketWait { id, events, .. } => {
                    // Per-socket poll park: register on the socket's own
                    // queue first, then re-check readiness against the
                    // caller's requested event mask (Linux `__poll_t` key:
                    // without the mask, a POLLIN waiter on a writable
                    // socket immediately unparks and busy-spins at 100%).
                    match crate::syscalls::net::socket_wq_lookup(id) {
                        Some(entry) => {
                            entry.q.lock().push_back(current);
                            let ready = crate::syscalls::net::sock_entry_events(&entry);
                            if (ready & events) != 0 {
                                // Pop only if still queued at the back: a
                                // racing wake_socket_id drain (no longer
                                // serialized by tick's SCHEDULER lock) may
                                // have claimed us already -- then pending
                                // is cleared and the fallthrough raced-wake
                                // path resumes us. (Previously this
                                // pop_back().unwrap() panicked on the drain.)
                                let mut q = entry.q.lock();
                                let still_ours = q.back().map_or(false, |t| {
                                    alloc::sync::Arc::ptr_eq(
                                        t,
                                        parked_handle.as_ref().unwrap(),
                                    )
                                });
                                if still_ours {
                                    let resumed = q.pop_back().unwrap();
                                    drop(q);
                                    resumed.lock().pending_block = None;
                                    crate::sched_rq::clear_wake_pending(&resumed);
                                    install_current_atomic(
                                        cpu_slot.as_mut().unwrap(),
                                        Some(resumed),
                                    );
                                    return current_stack_ptr;
                                }
                                drop(q);
                            }
                        }
                        None => {
                            crate::tasks::PIPE_WAIT_QUEUE.lock().push_back(current);
                        }
                    }
                }
                crate::tasks::PendingBlock::Futex { uaddr, expected, .. } => {
                    let mut wq = crate::tasks::FUTEX_WAIT_QUEUE.lock();
                    wq.push_back(current);
                    let changed = unsafe {
                        if uaddr < 0x8000_0000_0000 && uaddr & 3 == 0 {
                            core::ptr::read_volatile(uaddr as *const u32) != expected
                        } else {
                            false
                        }
                    };
                    if changed {
                        // Identity-checked pop (SocketWait-arm precedent):
                        // a peer CPU parking after us would otherwise hand
                        // us ITS handle while we resume on our own live
                        // frame -- installed-current/live-frame swap across
                        // CPUs (garbage-dispatch class). A waker-drained
                        // queue (back is gone) likewise falls through to
                        // the park outcome below.
                        let still_ours = wq.back().map_or(false, |t| {
                            alloc::sync::Arc::ptr_eq(
                                t,
                                parked_handle.as_ref().unwrap(),
                            )
                        });
                        if still_ours {
                            let resumed = wq.pop_back().unwrap();
                            drop(wq);
                            resumed.lock().pending_block = None;
                            crate::sched_rq::clear_wake_pending(&resumed);
                            install_current_atomic(cpu_slot.as_mut().unwrap(), Some(resumed));
                            return current_stack_ptr;
                        }
                    }
                }
                crate::tasks::PendingBlock::Input { reader, dev } => {
                    // Same lost-wakeup shape as Keyboard: register first,
                    // then re-check our own stream via try_lock.
                    let mut wq = crate::tasks::INPUT_WAIT_QUEUE.lock();
                    wq.push_back(current);
                    let has_event = crate::drivers::keyboard::input_pending_try(reader, dev)
                        .unwrap_or(false);
                    if has_event {
                        // Identity-checked pop (SocketWait-arm precedent):
                        // a peer CPU parking after us would otherwise hand
                        // us ITS handle while we resume on our own live
                        // frame -- installed-current/live-frame swap across
                        // CPUs (garbage-dispatch class). A waker-drained
                        // queue (back is gone) likewise falls through to
                        // the park outcome below.
                        let still_ours = wq.back().map_or(false, |t| {
                            alloc::sync::Arc::ptr_eq(
                                t,
                                parked_handle.as_ref().unwrap(),
                            )
                        });
                        if still_ours {
                            let resumed = wq.pop_back().unwrap();
                            drop(wq);
                            resumed.lock().pending_block = None;
                            crate::sched_rq::clear_wake_pending(&resumed);
                            install_current_atomic(cpu_slot.as_mut().unwrap(), Some(resumed));
                            return current_stack_ptr;
                        }
                    }
                    drop(wq);
                }
                // Sleep: park on FUTEX_WAIT_QUEUE; the per-tick sweep
                // (wake_expired_waiters) wakes us when now >= deadline.
                // No lost-wakeup check needed — the tick always fires.
                crate::tasks::PendingBlock::Sleep { .. } => {
                    crate::tasks::FUTEX_WAIT_QUEUE.lock().push_back(current);
                }
                // Stopped by terminal job control (SIGTTIN/SIGTTOU) or a
                // ptrace stop. Parks on PIPE_WAIT_QUEUE with the other
                // blocked readers and is released by `wake_parked_for_pid`
                // on SIGCONT/ptrace-resume.
                //
                // Register-then-recheck (lost-wakeup closure): push first,
                // then compare the wake sequence the park loop snapshotted
                // before testing its predicate. `wake_parked_for_pid` and
                // `wake_jobcontrol_waiters` bump `JOB_CONTROL_SEQ` before
                // sweeping, and a sweep that ran before this push found
                // nothing -- without the compare the wake would be lost
                // forever (`JobControl` has no deadline and no other
                // waker). Both wakers also clear a still-`current` mid-park
                // thread, covering the reverse interleaving.
                crate::tasks::PendingBlock::JobControl => {
                    let baseline = current.lock().job_seq_baseline;
                    let mut wq = crate::tasks::PIPE_WAIT_QUEUE.lock();
                    wq.push_back(current);
                    let seq = crate::tasks::JOB_CONTROL_SEQ
                        .load(core::sync::atomic::Ordering::Relaxed);
                    if seq != baseline {
                        // Identity-checked pop (SocketWait-arm precedent):
                        // a peer CPU parking after us would otherwise hand
                        // us ITS handle while we resume on our own live
                        // frame. A waker-drained queue (back is gone)
                        // likewise falls through to the park outcome below.
                        let still_ours = wq.back().map_or(false, |t| {
                            alloc::sync::Arc::ptr_eq(
                                t,
                                parked_handle.as_ref().unwrap(),
                            )
                        });
                        if still_ours {
                            let resumed = wq.pop_back().unwrap();
                            drop(wq);
                            resumed.lock().pending_block = None;
                            crate::sched_rq::clear_wake_pending(&resumed);
                            install_current_atomic(cpu_slot.as_mut().unwrap(), Some(resumed));
                            return current_stack_ptr;
                        }
                    }
                }
                // Syncobj: park on SYNCOBJ_WAIT_QUEUE with a lost-wakeup
                // re-check (signal may have landed between the ioctl's
                // fast-path check and this park). Signal path wakes via
                // wake_syncoff_waiters; deadline expiry via the tick sweep.
                crate::tasks::PendingBlock::Syncobj { file_id, handle, .. } => {
                    let mut wq = crate::tasks::SYNCOBJ_WAIT_QUEUE.lock();
                    wq.push_back(current);
                    // The block carries the DRM file id and the handle, so
                    // resolve the exact per-file table the wait came from.
                    // try-locks only: this runs under the wait queue, and a
                    // contended lock must never block here -- treat it as
                    // "not signaled" and let the signaller's wake find us
                    // queued above. A handle no table owns can never be
                    // signalled again: resume so the wait loop takes its
                    // EINVAL branch.
                    let signaled = match crate::drivers::drm::syncobj::lookup_file_try(file_id, handle) {
                        Some(Some(obj)) => {
                            obj.try_lock().map(|g| g.is_signaled()).unwrap_or(false)
                        }
                        Some(None) => true,
                        None => false,
                    };
                    if signaled {
                        // Identity-checked pop (SocketWait-arm precedent):
                        // a peer CPU parking after us would otherwise hand
                        // us ITS handle while we resume on our own live
                        // frame -- installed-current/live-frame swap across
                        // CPUs (garbage-dispatch class). A waker-drained
                        // queue (back is gone) likewise falls through to
                        // the park outcome below.
                        let still_ours = wq.back().map_or(false, |t| {
                            alloc::sync::Arc::ptr_eq(
                                t,
                                parked_handle.as_ref().unwrap(),
                            )
                        });
                        if still_ours {
                            let resumed = wq.pop_back().unwrap();
                            drop(wq);
                            resumed.lock().pending_block = None;
                            crate::sched_rq::clear_wake_pending(&resumed);
                            install_current_atomic(cpu_slot.as_mut().unwrap(), Some(resumed));
                            return current_stack_ptr;
                        }
                    }
                    drop(wq);
                }
                // VirtgpuFence: park on SYNCOBJ_WAIT_QUEUE with the same
                // register-then-recheck lost-wakeup closure as Syncobj.
                crate::tasks::PendingBlock::VirtgpuFence { fence_id, .. } => {
                    let mut wq = crate::tasks::SYNCOBJ_WAIT_QUEUE.lock();
                    wq.push_back(current);
                    let resolved =
                        crate::drivers::drm::virtgpu::fence_resolved_try(fence_id);
                    if resolved {
                        // Identity-checked pop (SocketWait-arm precedent):
                        // a peer CPU parking after us would otherwise hand
                        // us ITS handle while we resume on our own live
                        // frame -- installed-current/live-frame swap across
                        // CPUs (garbage-dispatch class). A waker-drained
                        // queue (back is gone) likewise falls through to
                        // the park outcome below.
                        let still_ours = wq.back().map_or(false, |t| {
                            alloc::sync::Arc::ptr_eq(
                                t,
                                parked_handle.as_ref().unwrap(),
                            )
                        });
                        if still_ours {
                            let resumed = wq.pop_back().unwrap();
                            drop(wq);
                            resumed.lock().pending_block = None;
                            crate::sched_rq::clear_wake_pending(&resumed);
                            install_current_atomic(cpu_slot.as_mut().unwrap(), Some(resumed));
                            return current_stack_ptr;
                        }
                    }
                    drop(wq);
                }
                // IoWait: kernel-worker park on its ring queue, with the
                // PipeWait lost-wakeup re-check (seq advanced since the
                // worker last looked → resume so it re-checks its queue).
                crate::tasks::PendingBlock::IoWait { .. } => {
                    // Register-then-recheck (seq lost-wakeup closure
                    // without SCHEDULER serialization): push first,
                    // then compare seq. A wake racing the push either
                    // drains us (claim; WAKE_PENDING consumed at the
                    // fallthrough) or bumps IO_WAKE_SEQ before our
                    // compare (resume here and re-check readiness).
                    let baseline = current.lock().pipe_seq_baseline;
                    crate::tasks::IO_WAIT_QUEUE.lock().push_back(current);
                    let seq = crate::tasks::IO_WAKE_SEQ
                        .load(core::sync::atomic::Ordering::Relaxed);
                    if seq != baseline {
                        let cur = parked_handle.take().unwrap();
                        crate::tasks::remove_thread_from_wait_queue(&cur, &target);
                        cur.lock().pipe_seq_baseline = seq;
                        cur.lock().pending_block = None;
                        crate::sched_rq::clear_wake_pending(&cur);
                        install_current_atomic(cpu_slot.as_mut().unwrap(), Some(cur));
                        return current_stack_ptr;
                    }
                }
                // Sleeping LinuxKPI mutex (`kpi_mutex_lock`): register on
                // MUTEX_WAIT_QUEUE first, then re-check the owner word
                // (register-then-recheck lost-wakeup closure, PipeWait
                // shape). An unlock racing the push either drains us in
                // `wake_kpi_mutex_waiters` (claim; WAKE_PENDING consumed
                // at the fallthrough) or releases the owner before our
                // probe (resume here; the hook loop retries its CAS).
                // `kpi_mutex_owner_free` is one atomic load: no lock
                // beyond the queue is taken here (§1: CPUS -> wait queue).
                crate::tasks::PendingBlock::KpiMutex { addr } => {
                    let mut wq = crate::tasks::MUTEX_WAIT_QUEUE.lock();
                    wq.push_back(current);
                    if crate::linuxkpi::hooks::kpi_mutex_owner_free(addr) {
                        let still_ours = wq.back().map_or(false, |t| {
                            alloc::sync::Arc::ptr_eq(
                                t,
                                parked_handle.as_ref().unwrap(),
                            )
                        });
                        if still_ours {
                            let resumed = wq.pop_back().unwrap();
                            drop(wq);
                            resumed.lock().pending_block = None;
                            crate::sched_rq::clear_wake_pending(&resumed);
                            install_current_atomic(cpu_slot.as_mut().unwrap(), Some(resumed));
                            return current_stack_ptr;
                        }
                    }
                }
            }

            // Parked: the match pushed `current` into its wait queue
            // and no recheck resumed it. The RUNNING->SLEEPING CAS is
            // DEFERRED to finish_switch (after `mov rsp` left this
            // thread's kernel stack): until then the thread stays
            // RUNNING, so a wake racing this park only sets
            // WAKE_PENDING (enqueue's RUNNING arm never links) and no
            // peer CPU can dispatch a stack this CPU still executes
            // on. finish_switch performs the sleep CAS, or requeues the
            // thread when a wake raced it.
            // Dead (exec purge raced) counts as raced: unqueue +
            // resume; the next tick's Dead-current check exits it.
            // A pending_block already cleared by a mid-park sweep
            // (without WAKE_PENDING) also counts as raced.
            if parked_handle.is_some() {
                let outcome = {
                    let h = parked_handle.as_ref().unwrap();
                    let st = crate::sched_rq::state_of(h);
                    if st == crate::sched_rq::ST_RUNNABLE {
                        2 // waker already linked it: dispatch below
                    } else if st == crate::sched_rq::ST_DEAD || h.lock().pending_block.is_none() {
                        1
                    } else {
                        // Park committed; sleep CAS happens post-switch.
                        0
                    }
                };
                if outcome == 1 {
                    let h = parked_handle.take().unwrap();
                    crate::tasks::remove_thread_from_wait_queue(&h, &target);
                    crate::sched_rq::clear_wake_pending(&h);
                    h.lock().pending_block = None;
                    install_current_atomic(cpu_slot.as_mut().unwrap(), Some(h));
                    return current_stack_ptr;
                }
                if outcome == 0 {
                    stash_park(cpu_id as usize, parked_handle.take().unwrap());
                }
                // outcome 2 (runnable, waker linked it): fall through to
                // dispatch. Not reachable through a live stack: enqueue
                // only links RUNNING under `preempt`, and every preempt
                // enqueue runs either from finish_switch (already off the
                // stack) or on a thread that is not executing. Kept as
                // before for the belt-and-suspenders case.
            }

            // Scope the guard: a scrutinee-temporary guard would live
            // through the whole body below and still be held when the
            // stack_ptr==0/None arms diverge into cpu_idle_loop —
            // leaking RQS[k] held into the idle loop (self-deadlock
            // on its first pick lock).
            let block_next = { crate::sched::RQS[cpu_id as usize].lock().pick_next() };
            if let Some(next) = block_next {
                crate::tasks::check_thread(&next.lock(), "block-pop");
                if !resume_frame_usable(&next) {
                    { next.lock().vruntime = crate::sched::MIN_VRUNTIME.load(core::sync::atomic::Ordering::Relaxed); crate::sched::rq_push(cpu_id as usize, &next, true); }
                    // AGENTS §16.16: this arm diverges into cpu_idle_loop
                    // without unwinding. The RQ now owns `next` (rq_self),
                    // so drop the local handle (and any outcome-2 park
                    // handle) instead of abandoning them on the dead frame.
                    drop(next);
                    drop(parked_handle);
                    install_current_atomic(cpu_slot.as_mut().unwrap(), None);
                    drop(cpu_slot);
                    // F11 park window: kernel CR3 + active-mm retire
                    // before entering idle (cpu_idle_loop keeps IF=0
                    // until RSP is on the private per-CPU idle stack).
                    switch_to_kernel_cr3();
                    cpu_idle_loop(cpu_id as usize);
                }

                // [DSP] block-pop dispatch (gated: fires per wakeup at desktop scale)
                if cfg!(feature = "dsp_verbose") {
                    let (ntid, npid, nsp, nktop) = {
                        let g = next.lock();
                        (g.id, g.process.lock().pid, g.stack_ptr, g.kernel_stack_top)
                    };
                    if crate::tasks::saved_frame_ptr_ok(nsp, nktop) {
                        // SAFETY: saved_frame_ptr_ok proved nsp is an
                        // 8-aligned saved CpuContext inside this thread's
                        // kernel stack.
                        let fctx = unsafe { &*(nsp as *const crate::tasks::CpuContext) };
                        crate::dprintln!(
                            "[DSP] block-pop tid={} pid={} sp={:#x} rip={:#x}",
                            ntid, npid, nsp, fctx.rip
                        );
                    } else {
                        crate::dprintln!(
                            "[DSP] block-pop tid={} pid={} sp={:#x} !!BADSP",
                            ntid, npid, nsp
                        );
                    }
                }

                // Switch to next thread
                // Scoped (AGENTS §16.16): the dispatch tails below can
                // diverge (exit_signal / cpu_idle_loop) without unwinding,
                // which would abandon this Process ref. switch_mm_locked
                // keeps its own in CpuLocal.active_proc.
                {
                    let next_proc = { let g = next.lock(); g.process.clone() };
                    switch_mm_locked(cpu_slot.as_mut().unwrap(), &next_proc);
                }
                unsafe {
                    crate::arch::x86_64::msr::wrmsr(crate::arch::x86_64::msr::IA32_FS_BASE, next.lock().fs_base);
                    crate::arch::x86_64::msr::wrmsr(crate::arch::x86_64::msr::IA32_KERNEL_GS_BASE, next.lock().gs_base);
                    let next_ktop = next.lock().kernel_stack_top;
                    crate::arch::x86_64::tss::set_rsp0(
                        &mut cpu_slot.as_mut().unwrap().tss,
                        next_ktop,
                    );
                    with_cpu_state(|state| state.kernel_stack = next_ktop);
                }
                // Deliver pending signals before returning to user mode.
                // Stash the process for fault-path demand paging: resume may
                // fault on user memory while SCHEDULER/CPUS are held, where
                // current_thread() would self-deadlock (see fault_process).
                // `None` = nothing left to dispatch (every remaining thread
                // belongs to a stopped process). It must NOT become sp=0:
                // the caller returns this straight to the naked handler, which
                // iretqs to it, so a zero RSP double-faults at address -8.
                crate::tasks::fault_stash_set(&next);
                let mut next_opt: Option<crate::tasks::ThreadHandle> = Some(next);
                let sp = loop {
                    let resume_res = {
                        let h = next_opt.as_ref().unwrap();
                        crate::tasks::resume_with_signals(&mut h.lock())
                    };
                    match resume_res {
                        Ok(sp) => {
                            break Some(sp);
                        }
                        Err(code) => {
                            if code == STOPPED {
                                // Stopped (SIGTSTP/SIGSTOP). Put it back so it
                                // keeps its saved kernel-stack frame, and try
                                // the next candidate. The per-thread cr3 /
                                // fs_base / rsp0 / syscall_stack setup below
                                // is redone for each candidate, because the
                                // loop can pick a thread from a different
                                // address space than the one just switched to.
                                //
                                // Move (not clone) back: `next_opt` is replaced
                                // by the next candidate below, or the loop
                                // breaks to idle with it safely queued.
                                crate::tasks::fault_stash_clear();
                                { let h = next_opt.take().unwrap(); crate::sched::rq_push(cpu_id as usize, &h, true); }
                                match { crate::sched::RQS[cpu_id as usize].lock().pick_next() } {
                                    Some(n) => {
                                        if !resume_frame_usable(&n) {
                                            { n.lock().vruntime = crate::sched::MIN_VRUNTIME.load(core::sync::atomic::Ordering::Relaxed); crate::sched::rq_push(cpu_id as usize, &n, true); }
                                            break None; // will idle
                                        }
                                        let n_proc = { let g = n.lock(); g.process.clone() };
                                        switch_mm_locked(cpu_slot.as_mut().unwrap(), &n_proc);
                                        unsafe {
                                            crate::arch::x86_64::msr::wrmsr(
                                                crate::arch::x86_64::msr::IA32_FS_BASE,
                                                n.lock().fs_base,
                                            );
                                            crate::arch::x86_64::msr::wrmsr(
                                                crate::arch::x86_64::msr::IA32_KERNEL_GS_BASE,
                                                n.lock().gs_base,
                                            );
                                            let n_ktop = n.lock().kernel_stack_top;
                                            crate::arch::x86_64::tss::set_rsp0(
                                                &mut cpu_slot.as_mut().unwrap().tss,
                                                n_ktop,
                                            );
                                            with_cpu_state(|state| {
                                                state.kernel_stack = n_ktop
                                            });
                                        }
                                        next_opt = Some(n);
                                        crate::tasks::fault_stash_set(next_opt.as_ref().unwrap());
                                        
                                        continue;
                                    }
                                    None => {
                                        crate::tasks::fault_stash_clear();
                                        break None; // will idle
                                    }
                                }
                            }
                            // SIG_DFL termination: drop locks, then exit this thread group.
                            let t = next_opt.take().unwrap();
                            crate::arch::x86_64::cpu::cli();
                            drop(cpu_slot);
                            crate::tasks::set_current_thread(Some(t));
                            // AGENTS §16.16: exit_signal/exit_current_thread
                            // diverge without unwinding this frame. A
                            // waker-raced park (outcome 2) leaves
                            // parked_handle live; its thread is already
                            // linked in the RQ, so drop the surplus handle
                            // instead of abandoning it here.
                            drop(parked_handle);
                            if code == PURGE_KILLED {
                                // Exec-purged running sibling died at
                                // its user boundary: thread-only exit,
                                // the exec'd leader must survive.
                                crate::tasks::exit_current_thread(128 + 9);
                            }
                            crate::tasks::exit_signal(code - 128);
                        }
                    }
                };
                match sp {
                    Some(new_rsp) => {
                        let next = next_opt.take().unwrap();
                        next.lock().fpu_restore();
                        // Hardware debug registers follow the THREAD
                        // (artifacts/frameq): stash the outgoing thread's DR
                        // state, load the incoming one's. IRQs are off here.
                        save_debug_regs_of_current(cpu_slot.as_ref().unwrap());
                        let ndr = next.lock().dr;
                        // SAFETY: IRQs disabled on the switch path; the CPU
                        // is about to run `next` exclusively.
                        unsafe {
                            crate::arch::x86_64::debug::write_hw_breakpoints(
                                ndr[0], ndr[1], ndr[2], ndr[3], ndr[4],
                            );
                        }
                        install_current_atomic(cpu_slot.as_mut().unwrap(), Some(next));
                        note_yield_target(cpu_id as usize, new_rsp, from_yield);
                        return new_rsp;
                    }
                    None => {
                        // Nothing runnable left on this core. The stopped
                        // thread is back on the run queue, so parking here is
                        // safe: SIGCONT clears the stopped flag and the idle
                        // loop picks it up again.
                        save_debug_regs_of_current(cpu_slot.as_ref().unwrap());
                        // SAFETY: IRQs disabled on the switch path; the idle
                        // context owns no watchpoints.
                        unsafe {
                            crate::arch::x86_64::debug::write_hw_breakpoints(0, 0, 0, 0, 0);
                        }
                        install_current_atomic(cpu_slot.as_mut().unwrap(), None);
                        drop(cpu_slot);
                        // AGENTS §16.16: cpu_idle_loop diverges without
                        // unwinding. next_opt is None here by construction
                        // (every break-None path took it), and a
                        // waker-raced park (outcome 2) leaves
                        // parked_handle live (thread already linked in the
                        // RQ). Drop both rather than abandon them on the
                        // dead frame.
                        drop(next_opt);
                        drop(parked_handle);
                        // F11 park window: kernel CR3 + active-mm retire
                        // before entering idle (cpu_idle_loop keeps IF=0
                        // until RSP is on the private per-CPU idle stack).
                        switch_to_kernel_cr3();
                        cpu_idle_loop(cpu_id as usize);
                    }
                }
            } else {
                // Nobody else to run — park this CPU into cpu_idle_loop
                install_current_atomic(cpu_slot.as_mut().unwrap(), None);
                drop(cpu_slot);
                // AGENTS §16.16: cpu_idle_loop diverges without unwinding;
                // a waker-raced park (outcome 2) leaves parked_handle live
                // (thread already linked in its RQ). Drop it rather than
                // abandon it on the dead frame.
                drop(parked_handle);
                // F11 park window: kernel CR3 + active-mm retire
                // before entering idle (cpu_idle_loop keeps IF=0
                // until RSP is on the private per-CPU idle stack).
                switch_to_kernel_cr3();
                cpu_idle_loop(cpu_id as usize);
            }
        } else {
            // Normal timer tick — CFS preemption
            let (is_zombie, curr_id, _schedin_vr, schedin_tsc, schedin_dl) = {
                let g = current.lock();
                let proc = g.process.clone();
                // try_lock (v99 FF deadlock): interrupted syscall
                // frame may hold proc.lock on this CPU across a slab
                // free; defer the zombie verdict a tick on contention.
                let z = proc.try_lock().map_or(false, |p| p.status == crate::tasks::ProcessStatus::Zombie);
                (z, g.id, g.vruntime_at_sched_in, g.last_sched_in_tsc, g.sched_deadline)
            };
            if !is_zombie {
                // Ferrite MIN_RUN gate (wakeup preemption granularity):
                // a thread dispatched <750us ago keeps the CPU unless a
                // queued candidate has strictly smaller vruntime than it
                // had at dispatch (only then is preemption worth the
                // switch cost). Avoids ping-pong thrash under wake storms.
                // Voluntary yields bypass the gate: the yielder explicitly
                // offered the CPU, so a <750us-old dispatch must not veto
                // the offer (RawSpinLock tail-yields starved the lock
                // holder this way: the gate re-dispatched the waiter
                // within 750us of every re-dispatch, ffh_v13).
                let min_run_tsc = (crate::prof::tsc_khz() * 750 / 1000).max(1);
                let ran_tsc = Current::cycles().wrapping_sub(schedin_tsc);
                if !from_yield && schedin_tsc != 0 && ran_tsc < min_run_tsc {
                    // EEVDF: preempt early only for a strictly earlier
                    // deadline than the runner's dispatch-time deadline
                    // (RUN_TO_PARITY shape); heap fallback compares
                    // vruntime against dispatch-time vruntime.
                    let local_dl = crate::sched::RQS[cpu_id as usize]
                        .lock()
                        .peek()
                        .map(|h| h.lock().sched_deadline);
                    // Heap fallback deleted (P3: the global heap no longer
                    // exists; enqueue goes to per-CPU RQs); the local
                    // candidate is the only preemption probe.
                    let better = matches!(local_dl, Some(dl) if dl < schedin_dl);
                    if !better {
                        // TEMP-DIAG: MIN_RUN livelock detector (v77:
                        // tid5 linked+usable yet never picked).
                        #[cfg(feature = "diag")]
                        if curr_id >= 90 {
                            static NMR: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                            if NMR.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 16 {
                                crate::dprintln!("[minrun-ret] tid={} ran_tsc={} local_dl={:?} schedin_dl={}", curr_id, ran_tsc, local_dl, schedin_dl);
                            }
                        }
                        // Slice-end arming (Ferrite set_slice_end): fire
                        // the next tick exactly at MIN_RUN expiry for
                        // this dispatch instead of relying on the <=4ms
                        // rearm clamp (AP rearm targets slice_end_tsc;
                        // CPU0 rearm takes the min with the wheel).
                        with_cpu_state(|st| st.slice_end_tsc = schedin_tsc + min_run_tsc);
                        install_current_atomic(cpu_slot.as_mut().unwrap(), Some(current));
                        return current_stack_ptr;
                    }
                }
                // Prev competes in place via pick_next_prev below
                // (inserted+erased inside that call under the rq
                // lock; gated on ST_RUNNING). No pre-link here:
                // linking prev across the pick window let peers
                // erase/steal it mid-flight (baseline deviation).
            }

            // Pick-and-dispatch loop.
            //
            // A candidate can turn out to be stopped (SIGTSTP/SIGSTOP) at
            // resume_with_signals time. That must NOT re-enter this function:
            // `queue` (SCHEDULER) and `cpu_slot` (CPUS[k]) are live across the
            // body, so a recursive call re-locks both non-reentrant spinlocks
            // on the same CPU -- an instant deadlock. This used to be exactly
            // that recursive call, and it fired on *every* same-thread tick
            // (not just stopped ones), which is why boot never reached
            // userspace. Loop here instead: put the stopped thread back and
            // pick the next candidate while the locks are already held.
            // Yield exclusion state: at most one forced re-pick
            // excluding `current` per yield tick (see same-thread arm
            // below). The re-pick's winner rides in `preset_next` so
            // it takes the same frame check / dispatch path as a
            // normal pick_next winner.
            let mut yield_excluded = false;
            let mut preset_next: Option<crate::tasks::ThreadHandle> = None;
            loop {
                // Scoped guard (see block-pop site): the None arm
                // diverges into cpu_idle_loop and must not carry the
                // RQS lock into it.
                let next = match preset_next.take() {
                    Some(p) => p,
                    None => {
                        // One RQ hold; for a yield executed at IF=0
                        // (`yield_from_cli`: the mm-lock controlled
                        // reschedule, which holds outer cli locks across
                        // this switch) prefer a thread whose saved frame
                        // resumes preemptible -- a kernel frame with IF=0
                        // can only give this CPU back voluntarily, so
                        // handing it the CPU while the yielder holds
                        // locks is the non-returning handoff of
                        // YIELD-WEDGE-RCA. See pick_yield_aware.
                        let picked = pick_yield_aware(
                            cpu_id as usize,
                            if crate::sched_rq::state_of(&current) == crate::sched_rq::ST_RUNNING { Some(&current) } else { None },
                            yield_from_cli,
                            &current,
                        );
                        match picked {
                            Some(n) => n,
                            None => {
                        // Nothing runnable: either the process died or
                        // every candidate belongs to a stopped process
                        // (pick skips those). Either way there is nothing
                        // to iretq into -- returning `current_stack_ptr`
                        // here would resume a thread the scheduler just
                        // refused to hand out. Park instead.
                        // TEMP-DIAG: prev-lost detector (step 3 handoff
                        // is the eventual fix for unlinked prev here).
                        #[cfg(feature = "diag")]
                        {
                            static NNL: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                            if NNL.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 12 {
                                crate::dprintln!("[tick-none] curr_tid={} state={}", curr_id, crate::sched_rq::state_of(&current));
                            }
                        }
                        // Finish-switch stash: prev competed
                        // virtually (unlinked); idle entry flushes
                        // the stash on the idle stack (post-switch).
                        stash_prev(cpu_id as usize, current.clone());
                        save_debug_regs_of_current(cpu_slot.as_ref().unwrap());
                        // SAFETY: IRQs disabled on the switch path; the idle
                        // context owns no watchpoints.
                        unsafe {
                            crate::arch::x86_64::debug::write_hw_breakpoints(0, 0, 0, 0, 0);
                        }
                        install_current_atomic(cpu_slot.as_mut().unwrap(), None);
                        drop(cpu_slot);
                        // AGENTS §16.16: diverging into the idle loop abandons
                        // this frame. PREV_DROP owns the thread now (finish_switch
                        // requeues it); drop the local handle rather than leak it.
                        drop(current);
                        // F11 park window: kernel CR3 + active-mm retire
                        // before entering idle (cpu_idle_loop keeps IF=0
                        // until RSP is on the private per-CPU idle stack).
                        switch_to_kernel_cr3();
                        cpu_idle_loop(cpu_id as usize);
                            }
                        }
                    }
                };
                crate::tasks::check_thread(&next.lock(), "cfs-pop");
                // TEMP-DIAG: did pick ever hand us tid5? (v77 bisect)
                #[cfg(feature = "diag")]
                if next.lock().id == 5 {
                    static NP5: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                    if NP5.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 16 {
                        crate::dprintln!("[pick-tid5] curr_tid={} from_yield={}", curr_id, from_yield);
                    }
                }
                if !resume_frame_usable(&next) {
                    if alloc::sync::Arc::ptr_eq(&next, &current) {
                        // No persistent resume frame exists yet, so the live
                        // frame on this kernel stack IS this thread's resume
                        // point. Keep it `current` and return; it must NOT stay
                        // in the run queue, or a thread that is both `current`
                        // and enqueued is double-owned the moment it parks.
                        install_current_atomic(cpu_slot.as_mut().unwrap(), Some(next));
                        return current_stack_ptr;
                    }
                    // Unreachable today: only the boot thread can lack a frame,
                    // and while it does it is always `current`. Re-queue and
                    // park rather than resume the wrong context.
                    { next.lock().vruntime = crate::sched::MIN_VRUNTIME.load(core::sync::atomic::Ordering::Relaxed); crate::sched::rq_push(cpu_id as usize, &next, true); }
                    // Finish-switch stash for prev (see None arm).
                    if !alloc::sync::Arc::ptr_eq(&next, &current) {
                        stash_prev(cpu_id as usize, current.clone());
                    }
                    install_current_atomic(cpu_slot.as_mut().unwrap(), None);
                    drop(cpu_slot);
                    // AGENTS §16.16: diverging into the idle loop abandons
                    // this frame. `next` is back on the RQ (rq_self) and
                    // `current` is either the same thread or stashed in
                    // PREV_DROP -- drop both local handles instead of leaking
                    // one Thread (and its Process) per park.
                    drop(next);
                    drop(current);
                    // F11 park window: kernel CR3 + active-mm retire
                    // before entering idle (cpu_idle_loop keeps IF=0
                    // until RSP is on the private per-CPU idle stack).
                    switch_to_kernel_cr3();
                    cpu_idle_loop(cpu_id as usize);
                }

                // If the scheduler picked the exact same thread, avoid context switch overhead
                if next.lock().id == curr_id && !is_zombie {
                    // Voluntary yield, first exclusion attempt: `next`
                    // IS current, already popped by pick_next above
                    // (Running, unlinked). One more pick therefore
                    // excludes it by construction. If another runnable
                    // thread exists, requeue current (Running->Runnable,
                    // preempt=true -- the same transition the enqueue
                    // above did) and dispatch the winner instead; the
                    // spinlock waiter's vruntime charge then makes the
                    // holder win within a round or two. If the queue
                    // held only current (or only stopped threads, which
                    // pick_next skips), resume current below -- the
                    // yield-to-self case, no idle spin. `yield_excluded`
                    // bounds this to one retry: after a STOPPED winner
                    // is requeued and we loop back here, current may
                    // legitimately resume.
                    if from_yield && !yield_excluded {
                        yield_excluded = true;
                        match pick_yield_aware(cpu_id as usize, None, yield_from_cli, &current) {
                            Some(other) => {
                                // No synchronous requeue: prev stays
                                // virtual this tick; the final dispatch
                                // tail stashes it for finish_switch.
                                preset_next = Some(other);
                                continue;
                            }
                            None => {}
                        }
                    }
                    // Deliver pending signals on the current thread's own frame.
                    // `next` IS that thread (it was just popped from the queue we
                    // enqueued `current` into, and `current.lock().stack_ptr` was set to
                    // `current_stack_ptr` above), so resume it directly.
                    //
                    // Must NOT call current_thread() here — cpu_slot is already held.
                    crate::tasks::fault_stash_set(&next);
                    let r = {
                        let mut g = next.lock();
                        crate::tasks::resume_with_signals(&mut g)
                    };
                    match r {
                        Ok(sp) => {
                            next.lock().fpu_restore();
                            install_current_atomic(cpu_slot.as_mut().unwrap(), Some(next));
                            return sp;
                        }
                        // Stopped: it stays in the run queue but pick_next now
                        // skips stopped processes, so it will not be dispatched
                        // again until SIGCONT clears the flag.
                        Err(STOPPED) => {
                            crate::tasks::fault_stash_clear();
                            crate::sched::rq_push(cpu_id as usize, &next, true);
                            continue;
                        }
                        // SIG_DFL termination: drop locks, then exit this thread group.
                        Err(code) => {
                            let t = next;
                            crate::arch::x86_64::cpu::cli();
                            drop(cpu_slot);
                            crate::tasks::set_current_thread(Some(t));
                            // AGENTS §16.16: exit_signal diverges without
                            // unwinding; the thread is installed in the slot
                            // above, so drop the (same-thread) local handle.
                            drop(current);
                            if code == PURGE_KILLED {
                                crate::tasks::exit_current_thread(128 + 9);
                            }
                            crate::tasks::exit_signal(code - 128);
                        }
                    }
                }

                // [DSP] cfs-switch dispatch diagnostics (dsp_verbose only).
                #[cfg(feature = "dsp_verbose")]
                {
                    // Hoist out of next.lock(): temps in one expression
                    // stay alive together (reentry), and a let-bound
                    // reference extends the guard temp's lifetime.
                    let (ntid, npid, nsp, nktop) = {
                        let g = next.lock();
                        (g.id, g.process.lock().pid, g.stack_ptr, g.kernel_stack_top)
                    };
                    if crate::tasks::saved_frame_ptr_ok(nsp, nktop) {
                        // SAFETY: saved_frame_ptr_ok proved nsp is an
                        // 8-aligned saved CpuContext inside this thread's
                        // kernel stack.
                        let fctx = unsafe { &*(nsp as *const crate::tasks::CpuContext) };
                        crate::dprintln!(
                            "[DSP] cfs tid={} pid={} sp={:#x} rip={:#x} rax={:#x} rbp={:#x} rsp={:#x} rcx={:#x} rflags={:#x}",
                            ntid, npid, nsp, fctx.rip, fctx.rax, fctx.rbp, fctx.rsp, fctx.rcx, fctx.rflags
                        );
                    } else {
                        crate::dprintln!(
                            "[DSP] cfs tid={} pid={} sp={:#x} !!BADSP",
                            ntid, npid, nsp
                        );
                    }
                }

                // Scoped (AGENTS §16.16): the dispatch tails below can
                // diverge (exit_signal / cpu_idle_loop) without unwinding,
                // which would abandon this Process ref. switch_mm_locked
                // keeps its own in CpuLocal.active_proc.
                {
                    let next_proc = { let g = next.lock(); g.process.clone() };
                    switch_mm_locked(cpu_slot.as_mut().unwrap(), &next_proc);
                }
                unsafe {
                    crate::arch::x86_64::msr::wrmsr(crate::arch::x86_64::msr::IA32_FS_BASE, next.lock().fs_base);
                    crate::arch::x86_64::msr::wrmsr(crate::arch::x86_64::msr::IA32_KERNEL_GS_BASE, next.lock().gs_base);
                    crate::arch::x86_64::tss::set_rsp0(
                        &mut cpu_slot.as_mut().unwrap().tss,
                        next.lock().kernel_stack_top,
                    );
                    let cur_rsp0 = core::ptr::addr_of!(cpu_slot.as_ref().unwrap().tss.previlege_stack_table[0]).read_unaligned();
                    let tss_ptr = core::ptr::addr_of!(cpu_slot.as_ref().unwrap().tss) as u64;
                    if cfg!(feature = "dsp_verbose") {
                        let (ntid, nkst) = {
                            let g = next.lock();
                            (g.id, g.kernel_stack_top)
                        };
                        crate::dprintln!(
                            "[RSP0W] cfs tid={} wrote={:#x} readback={:#x} tss_addr={:#x}",
                            ntid,
                            nkst,
                            cur_rsp0,
                            tss_ptr
                        );
                    }
                    let next_ktop = next.lock().kernel_stack_top;
                    with_cpu_state(|state| state.kernel_stack = next_ktop);
                }

                // Deliver pending signals before returning to user mode.
                // Stash for fault-path demand paging (see fault_process).
                crate::tasks::fault_stash_set(&next);
                let resume_res = {
                    let mut g = next.lock();
                    crate::tasks::resume_with_signals(&mut g)
                };
                let sp = match resume_res {
                    Ok(sp) => {
                        sp
                    }
                    // Stopped before it ever ran again. Put it back so it keeps
                    // its saved frame, and try the next candidate.
                    Err(STOPPED) => {
                        crate::sched::rq_push(cpu_id as usize, &next, true);
                        continue;
                    }
                    Err(code) => {
                        // Stash stays set for exit's clear_child_tid write;
                        // exit_group clears it afterwards.
                        // TEMP-DIAG: prev-lost detector for the Die
                        // diverge. Finish-enqueue prev before the
                        // exit path diverges: prev competed virtually
                        // (unlinked), and the exit funnel never
                        // returns here (v82 tick-die wedge).
                        if !alloc::sync::Arc::ptr_eq(&next, &current) {
                            #[cfg(feature = "diag")]
                            {
                                static NDL: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                                if NDL.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 12 {
                                    crate::dprintln!("[tick-die] prev_tid={} winner_tid={} code={}", current.lock().id, next.lock().id, code);
                                }
                            }
                            // Stash: consumed by the exit funnel's
                            // switch_to_stack_and_iretq hook.
                            stash_prev(cpu_id as usize, current.clone());
                        }
                        let t = next;
                        crate::arch::x86_64::cpu::cli();
                        drop(cpu_slot);
                        crate::tasks::set_current_thread(Some(t));
                        // AGENTS §16.16: exit_signal diverges without
                        // unwinding; `t` is installed in the slot and
                        // `current` was stashed above (or IS t), so drop the
                        // local prev handle rather than leak a Thread.
                        drop(current);
                        if code == PURGE_KILLED {
                            crate::tasks::exit_current_thread(128 + 9);
                        }
                        crate::tasks::exit_signal(code - 128);
                    }
                };

                let new_rsp = sp;
                let next_is_prev =
                    alloc::sync::Arc::ptr_eq(&next, &current);
                next.lock().fpu_restore();
                install_current_atomic(cpu_slot.as_mut().unwrap(), Some(next));
                // Switch-away: prev competed virtually (unlinked,
                // still ST_RUNNING). Stash it; finish_switch enqueues
                // it after the naked handler switches RSP to next's
                // stack, so it never becomes runnable while this CPU
                // still executes on prev's kernel stack.
                if !next_is_prev {
                    stash_prev(cpu_id as usize, current.clone());
                }
                note_yield_target(cpu_id as usize, new_rsp, from_yield);
                return new_rsp;
            }
        }
    } else {
        // No thread on this core. This is normal when a CPU is idle waiting for IRQs.
    }

    current_stack_ptr
}

/// Shared idle body used by both APs and the BSP when they have no current
/// thread.  Parks the core with `hlt` until the LAPIC timer (or any other
/// interrupt) wakes it, then re-checks the scheduler queue.
///
/// ## Lost-wakeup fix
///
/// The old design snapped `RUNNABLE_COUNT` outside the scheduler lock:
///
/// ```text
/// let last = RUNNABLE_COUNT.load();          // (1) snapshot
/// let next = RQS[cpu].lock().pick_next();     // (2) pop attempt (local RQ only)
/// // --- thread pushed here, count bumped ---
/// while RUNNABLE_COUNT.load() == last { hlt; }  // (3) races (2)→(3) window
/// ```
///
/// A thread pushed between (2) and (3) sets `RUNNABLE_COUNT = last+1`.  The
/// `while` comparison breaks on the *first poll after hlt*, so the wakeup is
/// not permanently lost — but there is still a window where the core sleeps
/// one timer tick unnecessarily and only wakes on the next interrupt.
///
/// The robust fix: take the lock, check empty, and only *then* record the
/// count baseline used to detect the next push.  This way:
///
/// * If the queue is non-empty → dispatch immediately (no sleep at all).
/// * If the queue is empty → baseline is recorded under the lock, so any
///   push that happens *after* we release the lock will either:
///   (a) increment RUNNABLE_COUNT above baseline → `hlt` is retired by the
///       next interrupt and the while-condition breaks, or
///   (b) happen before we enter `hlt` → the while-check fires and we skip hlt.
///
/// Either way the core picks up the work within one interrupt latency (~1 ms
/// LAPIC timer) rather than potentially sleeping forever.
///
/// Naked entry: switches RSP to this CPU's private idle stack before running
/// any Rust. Parking paths arrive on a parked thread's kernel stack; idling
/// there while another CPU resumes that thread shares one stack between two
/// live owners (mutual frame smashing → garbage RIPs, skipped swapgs, wild
/// returns). The private stack makes the idler disjoint by construction.
/// Established: smp.rs cpu_idle_loop (SMP mywima-era corruption).
///
/// The naked body lives in `arch::x86_64::cpu` (ARCH SEAM M0).
pub use crate::arch::x86_64::cpu::cpu_idle_loop;

/// current_cpu_id callable from the naked idle entry (newtype wrapper keeps
/// the naked `call` target a plain SysV symbol).
pub(crate) extern "C" fn current_cpu_id_for_idle() -> u64 {
    current_cpu_id() as u64
}

/// idle_stack_top for `cpu`. Lock-free: called with a live (borrowed) stack before switching RSP.
pub(crate) extern "C" fn idle_stack_top_for(cpu: u64) -> u64 {
    IDLE_STACK_TOPS[cpu as usize].load(Ordering::Relaxed)
}

pub(crate) fn cpu_idle_loop_inner(my_id: usize) -> ! {
    // Post-switch stash flush (idle stack): enqueue any prev the
    // tick stashed before diverging here.
    finish_switch();
    // Stash may survive a tick that diverged into idle (checked-
    // wrapper clear never ran); clear for idle-context lock tags.
    crate::tasks::fault_stash_clear();
    clear_active_mm(my_id);
    loop {
        // Deferred address-space teardown (queued by a Process Drop that
        // ran inside a read-held fault path). Idle context holds no locks,
        // so this is the safe place to take mm-WRITE and free the space.
        crate::memory::space::drain_deferred_address_space_destroy();
        // Liveness heartbeat (see CPU_HEARTBEATS): an idling CPU loops
        // at least once per LAPIC tick wake (~1 ms via the hlt below).
        CPU_HEARTBEATS[my_id].fetch_add(1, Ordering::Relaxed);
        // IRQs off for the whole body: with IF=1 a timer tick nesting inside
        // (e.g. while SCHEDULER/XHCI/WORK locks are held below) self-deadlocks
        // this core on the non-reentrant locks. sti() again before hlt/worker
        // continue further down; dispatch paths diverge with IF=0 as required.
        crate::arch::x86_64::cpu::cli();
        // Take the lock first so that the empty-queue check and the baseline
        // snapshot are atomic with respect to producers.
        let baseline = loop {
            // Per-CPU RQ first (steal-aware pick), then steal.
            let local_pick = {
                let mut rq = crate::sched::RQS[my_id].lock();
                rq.pick_next()
            };
            let t = match local_pick.or_else(|| { crate::sched::RQS[my_id].lock().pick_next() }) {
                Some(t) => t,
                None => match crate::sched::try_steal(my_id) {
                    Some(t) => t,
                    None => break RUNNABLE_COUNT.load(Ordering::Acquire),
                },
            };
            if !resume_frame_usable(&t) {
                {
                    t.lock().vruntime = crate::sched::MIN_VRUNTIME.load(Ordering::Relaxed);
                    crate::sched::rq_push(my_id, &t, true);
                }
                break RUNNABLE_COUNT.load(Ordering::Acquire);
            }
            // Locks dropped before dispatching.
            crate::tasks::check_thread(&t.lock(), "idle-pop");
            if run_thread_on_core(my_id, t) {
                // iretq'd into the thread; returns here only after a timer
                // tick parks it back on the RQ. Re-scan from the top.
                continue;
            }
            // The thread turned out to be stopped and has been re-queued by
            // run_thread_on_core. Keep scanning: the queue may still hold
            // runnable threads, and `baseline` is only meaningful once we
            // settle on one to park against.
        };

        // Check if there are background worker tasks to process
        if crate::worker::has_pending_work() {
            crate::worker::run_worker_tasks();
            crate::arch::x86_64::cpu::sti();
            continue;
        }

        // ponytail: deferred USB hotplug — scan_hotplug (timer IRQ) only sets
        // HOTPLUG_DIRTY; the alloc/broadcast/MMIO teardown runs here, process
        // context with no locks held (AGENTS.md §1-2). The flag check is one
        // atomic; the LAPIC tick wakes this loop every ~1ms anyway.
        crate::drivers::usb::xhci::service_hotplug();
        // ponytail: deferred input wakes from IRQ/device context. push_char /
        // input_push only set INPUT_WAKE_DIRTY (the caller may hold XHCI or a
        // data-queue lock); the SCHEDULER-acquiring wakes (input/pipe/keyboard)
        // run here, outside XHCI, so AGENTS.md §1 lock order is preserved and
        // USB/PS2 input cannot deadlock the kernel cross-core.
        crate::drivers::keyboard::service_keyboard_wakeups();
        // COM1 wakes deferred the same way: the IRQ handler only
        // drains the FIFO and flags COM1_WAKE_DIRTY; the
        // SCHEDULER-acquiring drains + signal dispatch run here.
        crate::interrupts::service_com1_wakeups();
        #[cfg(feature = "prof")]
        {
            static LAST_PROF: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
            let now_t = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed);
            let last = LAST_PROF.load(core::sync::atomic::Ordering::Relaxed);
            if now_t >= last + 8192 {
                LAST_PROF.store(now_t, core::sync::atomic::Ordering::Relaxed);
                crate::prof::dump();
            }
        }
        // TEMP-DIAG lost-thread scan (idle context): the tick-side
        // call is skipped whenever a CPU has no current (all-idle
        // wedge shape), so idle iterations run it too (time-gated
        // inside, deduped with the tick-side call).
        #[cfg(feature = "diag")]
        diag_scan_lost_threads(u64::MAX);
        // PROC-ARC-HUNT witness line: idle dispatches vs Process delta.
        #[cfg(feature = "diag")]
        crate::tasks::diag_proc_arc_line();
        #[cfg(feature = "diag")]
        {
            static LAST_DUMP: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
            let now_t = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed);
            let last = LAST_DUMP.load(core::sync::atomic::Ordering::Relaxed);
            if now_t >= last + 16384 {
                LAST_DUMP.store(now_t, core::sync::atomic::Ordering::Relaxed);
                crate::tasks::dump_thread_states("idle-periodic");
                // TEMP-DIAG: buddy live-accounting trajectory
                // (post-exit frame leak hunt; chromium v171 showed
                // ~1M pages live after process exit).
                if let Some(g) = crate::memory::FRAME_ALLOCATOR.try_lock() {
                    let (ac, dc) = g.alloc_stats();
                    crate::dprintln!("[buddy-live] alloc={} dealloc={} live={} free_blocks={}", ac, dc, ac.wrapping_sub(dc), g.free_count());
                }
                // TLB/PCID observability (PCID-COUNTERS.md): quiet unless
                // a counter changed; per-CPU lines only when laundering ran.
                dump_tlb_stats_if_changed();
            }
        }
        // Timed-wait expiry + POSIX timers + GPU fence reaping
        // (moved out of the CPU0 tick handler — see time.rs). Runs
        // with no locks held; cadence <=1ms via the hlt wake below
        // whenever a CPU idles, which is exactly when sleepers that
        // need waking are the only remaining work.
        crate::tasks::wake_expired_waiters(crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64);
        crate::time::expire_posix_timers(crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64);
        crate::drivers::drm::virtgpu::reap_gpu_fences();
        crate::drivers::drm::virtgpu::drain_deferred_submits();
        crate::drivers::usb::xhci::poll();
        crate::drivers::i2c_hid::poll();
        crate::drivers::acpi_ec::poll();
        crate::drivers::drm::periodic_flush();
        // IRQ-driven RX harvest (Ferrite-style): virtio-net INTx sets
        // the dirty flag; poll here in process context. Tick-cadence
        // net::poll remains as fallback when no IRQ is routed.
        if crate::net::NET_RX_DIRTY.swap(false, Ordering::Relaxed) {
            crate::net::poll();
        }
        crate::drivers::drm::kms::check_hotplug();

        // Enable interrupts so that C-state entry can retire, then park.
        // The LAPIC timer fires every ~1 ms, guaranteeing we re-check the
        // queue even if no other wakeup IPI is delivered.
        crate::sched::IDLE_CPUS.fetch_or(1u64 << my_id, Ordering::SeqCst);
        crate::arch::x86_64::cpu::sti();
        if RUNNABLE_COUNT.load(Ordering::Acquire) == baseline {
            // No runnable work appeared during the background pass —
            // enter a C-state whose depth scales with idle duration.
            let iterations =
                crate::arch::x86_64::power::cpuidle_inc_iterations(my_id);
            let cstate = crate::arch::x86_64::power::cpuidle_select_cstate(iterations);
            unsafe {
                crate::arch::x86_64::power::cpuidle_enter_cstate(cstate);
            }
        } else {
            // Work became available — reset the idle-depth counter so the
            // next idle period starts at C1.
            crate::arch::x86_64::power::cpuidle_reset_iterations(my_id);
        }
        crate::sched::IDLE_CPUS.fetch_and(!(1u64 << my_id), Ordering::AcqRel);
        // Loop re-checks the run queue after C-state exit.
    }
}

/// AP-specific entry point.  Delegates to the shared `cpu_idle_loop`.
fn ap_idle_loop() -> ! {
    let my_id = current_cpu_id() as usize;
    cpu_idle_loop(my_id)
}

/// Switches AP `my_id` into thread `t` (mirror of the BSP timer switch body for
/// the runnable path). Returns when `t` is preempted (its timer tick parks it
/// back on the RQ).
///
/// `t` was already removed from its RQ by the caller under the lock, so it
/// is exclusively owned here; installing it into `current` keeps it owned by
/// exactly this core until a later tick moves it back to the queue.
///
/// Returns `false` without dispatching when `t` turned out to be stopped (a
/// stop signal was already pending when the idle loop handed it out). The
/// caller must then re-enter the idle loop. `t` has been put back on the run
/// queue by this function, so it keeps its saved kernel-stack frame.
fn run_thread_on_core(my_id: usize, t: crate::tasks::ThreadHandle) -> bool {
    // IRQs off BEFORE any lock: callers arrive from the IF=1 idle loop, and a
    // timer tick nesting between CPUS-lock and the switch self-deadlocks this
    // core on the non-reentrant slot lock (nested tick spins forever).
    crate::arch::x86_64::cpu::cli();
    let mut cpu_slot = CPUS[my_id].lock();

    // [DSP] idle-pop dispatch (gated: fires per dispatch at desktop scale)
    if cfg!(feature = "dsp_verbose") {
        let (tid_, sp_, proc_, kstop_) = {
            let g = t.lock();
            (g.id, g.stack_ptr, g.process.clone(), g.kernel_stack_top)
        };
        let tpid = proc_.lock().pid;
        if crate::tasks::saved_frame_ptr_ok(sp_, kstop_) {
            // SAFETY: saved_frame_ptr_ok proved sp_ is an 8-aligned saved
            // CpuContext inside this thread's kernel stack.
            let fctx = unsafe { &*(sp_ as *const crate::tasks::CpuContext) };
            crate::dprintln!(
                "[DSP] idle-pop tid={} pid={} sp={:#x} rip={:#x}",
                tid_, tpid, sp_, fctx.rip
            );
        } else {
            crate::dprintln!(
                "[DSP] idle-pop tid={} pid={} sp={:#x} !!BADSP",
                tid_, tpid, sp_
            );
        }
    }

    // Switch cr3 / fs-base / rsp0 / syscall stack, then iretq into t.
    // IRQs already off (see fn top); they stay off across the whole switch so
    // no tick can observe a half-installed thread. Matches the IF=0 dispatch
    // paths in timer_tick_on_core.
    // Normalize GS bases for the iretq below. switch_to_stack_and_iretq swaps
    // exactly once for user frames, which pairs a (K,0) arrival (tick-park /
    // syscall / exit paths that bypassed their entry's exit-swap). A fresh
    // idle arrival is (0,K) and must be swapped once to (K,0) first — but a
    // post-park (K,0) arrival (kgs transiently 0) must NOT be swapped again,
    // or the thread's first syscall dies at `mov gs:[8]` (cr2=0x8).
    // Rule: swap iff GS_BASE != this CPU's CpuState ptr. The old
    // `active == 0` form missed the nonzero-user-GS leftover: a
    // previous thread with arch_prctl SET_GS leaves GS_BASE=user_gs
    // (!=0) in the idle loop; no swap -> wrmsr(KGS, t_gs) + helper
    // swapgs lands KGS=user_gs_prev instead of CpuState -> the
    // NEXT syscall swaps garbage/0 into GS and faults at gs:[8]
    // (ffh_v35_2/v42_2/v54 demand: cr2=8, gskgs=0). The (K,0)
    // post-park arrival (GS=CpuState, KGS=0) is untouched by this
    // rule (GS already correct; KGS overwritten by wrmsr below).
    unsafe {
        let active = crate::arch::x86_64::msr::rdmsr(crate::arch::x86_64::msr::IA32_GS_BASE);
        let expect = with_cpu_state_ref(|st| st as *const _ as u64);
        if active != expect {
            crate::arch::x86_64::cpu::swapgs();
        }
    }
    let (t_fs, t_gs, t_kstack, t_systack, t_tid) = {
        let g = t.lock();
        let v = (g.fs_base, g.gs_base, g.kernel_stack_top, g.kernel_stack_top, g.id);
        drop(g);
        v
    };
    // Scoped Process handle: switch_mm_locked keeps its own ref in
    // CpuLocal.active_proc (cleared at the next switch/idle), and this
    // frame later diverges through switch_to_stack_and_iretq, which
    // never unwinds. A function-scope `t_proc` local was therefore
    // abandoned undropped: +1 strong ref on every dispatched thread's
    // Process per idle dispatch, so any short-lived process ever run
    // from the idle loop could never reach Process::drop and its whole
    // address space leaked (PROC-ARC-HUNT: proc_delta grows one per
    // fork while thread_delta stays flat). AGENTS §16.16 holder rule.
    {
        let t_proc = { let g = t.lock(); g.process.clone() };
        switch_mm_locked(cpu_slot.as_mut().unwrap(), &t_proc);
    }
    unsafe {
        crate::arch::x86_64::msr::wrmsr(crate::arch::x86_64::msr::IA32_FS_BASE, t_fs);
        crate::arch::x86_64::msr::wrmsr(crate::arch::x86_64::msr::IA32_KERNEL_GS_BASE, t_gs);
        crate::arch::x86_64::tss::set_rsp0(
            &mut cpu_slot.as_mut().unwrap().tss,
            t_kstack,
        );
        if cfg!(feature = "dsp_verbose") {
            let cur_rsp0 = core::ptr::addr_of!(cpu_slot.as_ref().unwrap().tss.previlege_stack_table[0]).read_unaligned();
            let tss_ptr = core::ptr::addr_of!(cpu_slot.as_ref().unwrap().tss) as u64;
            crate::dprintln!(
                "[RSP0W] runc tid={} wrote={:#x} readback={:#x} tss_addr={:#x}",
                t_tid, t_kstack, cur_rsp0, tss_ptr
            );
        }
        with_cpu_state(|st| st.kernel_stack = t_systack);
    }
    // Stash for fault-path demand paging (see fault_process).
    // NOTE: intentionally NOT cleared on the Ok path (unlike the
    // STOPPED path below): the caller iretqs to user mode right after
    // this returns, and a first-instruction demand fault must still
    // resolve the process. Clearing here made fault_process() fall
    // back to CPUS try_lock — still held by this dispatch frame — and
    // return None, turning the fault UNRESOLVABLE (Firefox clone3
    // child threads died exactly this way). The timer-tick dispatch
    // paths already leave the stash set after a successful resume.
    crate::tasks::fault_stash_set(&t);
    let resume_res = {
        let mut g = t.lock();
        crate::tasks::resume_with_signals(&mut g)
    };
    let sp = match resume_res {
        Ok(sp) => sp,
        // Stopped before it ever ran again (a stop signal was already pending
        // when the idle loop handed it out). Put it back — it keeps its saved
        // frame and `pick_next` will skip it while stopped — and let the idle
        // loop find the next runnable thread.
        //
        // This must NOT fall through to exit_group: STOPPED is -1, and treating
        // it as a fatal signal killed the process outright instead of stopping
        // it, which surfaced as a double fault once the doomed thread's exit
        // path ran on a process the parent still considered stopped.
        Err(STOPPED) => {
            crate::sched::rq_push(my_id, &t, true);
            drop(cpu_slot);
            return false;
        }
        Err(code) => {
            // Stash stays set for exit's clear_child_tid write;
            // exit_current_thread clears it afterwards.
            install_current_atomic(cpu_slot.as_mut().unwrap(), Some(t));
            drop(cpu_slot);
            if code == PURGE_KILLED {
                crate::tasks::exit_current_thread(128 + 9);
            }
            crate::tasks::exit_signal(code - 128);
        }
    };
    { let g = t.lock(); g.fpu_restore(); }
    install_current_atomic(cpu_slot.as_mut().unwrap(), Some(t));
    drop(cpu_slot);
    // NOTE: do NOT sti() here. IF stays 0 through switch_to_stack_and_iretq;
    // the iretq re-enables interrupts atomically with entering user mode. An
    // sti before iretq opens a kernel-context IF=1 window with (0,K) GS state
    // in which a timer tick can redispatch a parked-in-kernel thread that
    // later faults at `mov rsp, gs:[8]` on its syscall return path.

    // PROC-ARC-HUNT witness: one idle-loop dispatch (the abandoned Process
    // handle above scaled with this). Compiled out without `diag`.
    crate::tasks::diag_note_idle_dispatch();
    assert_no_cpus_leak("run_thread_on_core");
    unsafe {
        crate::tasks::switch_to_stack_and_iretq(sp);
    }
    // Unreachable: switch_to_stack_and_iretq diverges. Present only so the
    // `bool` return type type-checks on the false path above.
}

pub fn assert_no_cpus_leak(at: &str) {
    let cpu_id = current_cpu_id() as u8;
    for (i, slot) in CPUS.iter().enumerate() {
        if slot.is_locked_by_current_cpu() {
            let line = slot.holder_line();
            let rip = slot.holder_rip();
            panic!(
                "LEAKED CPUS[{i}] by CPU {cpu_id} (acquired at line {line}, rip {:#x}) before {at}",
                rip
            );
        }
    }
}

/// Serializes concurrent shootdowns (Ferrite SHOOTDOWN_LOCK shape).
///
/// The shootdown state (ADDR/ALL/ACKS) is a single global slot. Without
/// serialization two initiators can interleave stores/IPIs and a target's
/// ack can satisfy the wrong initiator (or be wiped by the second reset).
/// RawSpinLock (IRQs stay enabled!) so two CPUs shooting down
/// concurrently can still service each other's IPIs without deadlock:
/// the previous AtomicBool spin preserved the caller's IF, and in a
/// page-fault handler (IF=0) two concurrent initiators masked each
/// other's IPIs, both timed out, and proceeded with stale TLBs —
/// the Firefox wild-write corruption class. shootdown_common also
/// sti's across acquire+wait and restores IF on exit; the IPI handler
/// never takes this lock, so the holder always makes progress.
/// Caller contract (audited at all flush sites): no IRQ-disabling
/// lock held across the call.
static TLB_SHOOTDOWN_LOCK: crate::sync::spinlock::RawSpinLock<()> =
    crate::sync::spinlock::RawSpinLock::new(());

/// Total spin budget per shootdown, and the resend interval within it.
/// A target core may sit in a long IF=0 section (e.g. spinning on
/// FRAME_ALLOCATOR during another core's fork copy — tens of ms); the
/// old 1M-spin budget (~a few ms) expired before such a core could ever
/// take the IPI. Resending periodically also covers a lost edge.
///
/// The wait runs with IRQs enabled (preemptible), so unlike the old
/// IF=0 spin a long wait does not freeze the initiator's kernel.
/// Budget is a wedge backstop only (Ferrite waits unbounded): legit
/// acks land within the first resend interval; hitting the backstop
/// means a target is wedged in an IF=0 section whose holder needs
/// this lock. At the backstop a confirmation window (continued
/// resends) gives a slow target one last chance to ack. If it still
/// does not, the decision is conservative (coherence audit F6):
/// proceed ONLY when every unacked target is positively halted -- it
/// cleared its own `CPU_ONLINE_MASK` bit in the panic handler
/// (panic.rs), the one piece of halt evidence available without
/// locks. A heartbeat-frozen target may be a live core in a long IF=0
/// section that will take the IPI when it resumes, so frozen is NOT
/// treated as dead; any unacked target still online panics with the
/// full per-CPU dump. Proceed returns false from `shootdown_common`
/// (audit H4): free-after-flush callers must leak their frames instead
/// of freeing them under a possibly-live stale entry on the halted CPU.
const TLB_SHOOTDOWN_MAX_SPINS: u64 = 500_000_000;
const TLB_SHOOTDOWN_RESEND_SPINS: u64 = 1_000_000;
/// Extra wait after the main budget expires before deciding: resends
/// continue and target heartbeats are re-sampled at the end (see the
/// timeout path in `shootdown_common`).
const TLB_SHOOTDOWN_CONFIRM_SPINS: u64 = 100_000_000;
/// Bounded wait for the recovery NMIs sent to unacked online targets:
/// long enough for an NMI to reach and run on a target (NMI delivery is
/// edge-latched even while the target sits in an IF=0 section; only
/// another NMI handler or SMM can delay it), short enough that a
/// genuinely wedged target still panics promptly.
const TLB_SHOOTDOWN_NMI_SPINS: u64 = 10_000_000;

fn send_ipi_mask(targets: u64, num_cpus: usize) {
    // Fixed delivery mode (DM=000), physical destination mode (bit 11 = 0),
    // edge trigger, level assert (bit 14 = 1), no shorthand.
    // Vector = TLB_SHOOTDOWN_IPI_ID (0xFE).
    let low_word = (crate::interrupts::TLB_SHOOTDOWN_IPI_ID as u32) | (1 << 14);
    for i in 0..num_cpus {
        if targets & (1u64 << i) == 0 {
            continue;
        }
        let lapic_id = CPU_APIC_IDS[i].load(Ordering::Relaxed);
        lapic_send_ipi(lapic_id, low_word);
    }
}

/// Retry budget for `sd_read_round`. A publish is a handful of stores
/// with IRQs masked; a sequence that stays odd for this many attempts
/// means the writer died mid-publish (panic/machine check), not that it
/// is slow -- bounded so an IRQ handler can never spin forever.
const TLB_SD_READ_RETRIES: u64 = 1_000_000;

/// One consistent snapshot of the shootdown payload (see TLB_SD_SEQ).
#[derive(Clone, Copy)]
pub struct SdRound {
    pub round: u64,
    pub addr: u64,
    pub all: bool,
    pub end: u64,
    pub pml4: u64,
    pub pcid: u16,
    pub generation: u64,
}

/// Publish a round payload and return its round id. Caller holds
/// TLB_SHOOTDOWN_LOCK (single writer) and must keep IRQs masked across
/// the call: a handler on THIS CPU would otherwise read the odd seq
/// while the interrupted writer cannot make progress (same-CPU
/// reader/writer livelock).
fn sd_publish(addr: u64, all: bool, end: u64, pml4: u64, pcid: u16, tgen: u64) -> u64 {
    let prev = TLB_SD_SEQ.load(Ordering::Relaxed);
    TLB_SD_SEQ.store(prev.wrapping_add(1), Ordering::Release); // odd: write in progress
    TLB_SHOOTDOWN_ADDR.store(addr, Ordering::Relaxed);
    TLB_SHOOTDOWN_ALL.store(all, Ordering::Relaxed);
    TLB_SD_END.store(end, Ordering::Relaxed);
    TLB_SD_PML4.store(pml4, Ordering::Relaxed);
    TLB_SD_PCID.store(pcid, Ordering::Relaxed);
    TLB_SD_GEN.store(tgen, Ordering::Relaxed);
    TLB_SHOOTDOWN_ACKS.store(0, Ordering::Relaxed);
    let round = prev.wrapping_add(2) >> 1;
    // Reset the ack word (tag = this round, no bits) BEFORE any IPI is
    // sent: a late handler from an older round sees the new tag and
    // drops its ack instead of satisfying this round.
    TLB_SHOOTDOWN_ACK_BITS.store(round << 32, Ordering::Release);
    TLB_SD_SEQ.store(prev.wrapping_add(2), Ordering::Release); // even: published
    round
}

/// Reader half of the seqlock: a snapshot whose fields all come from the
/// same round, retrying while a publish is in progress. The writer's
/// critical section is a handful of stores with IRQs masked, so on any
/// other CPU the retry is bounded. Never call this on the CPU currently
/// inside `sd_publish` (it keeps IRQs masked there). Returns `None` when
/// the sequence stayed odd for the whole retry budget: the writer died
/// mid-publish and the payload is unattributable -- the caller must
/// flush conservatively, mark no slot clean and ack nothing.
pub fn sd_read_round() -> Option<SdRound> {
    for _ in 0..TLB_SD_READ_RETRIES {
        let s1 = TLB_SD_SEQ.load(Ordering::Acquire);
        if s1 & 1 != 0 {
            core::hint::spin_loop();
            continue;
        }
        let addr = TLB_SHOOTDOWN_ADDR.load(Ordering::Relaxed);
        let all = TLB_SHOOTDOWN_ALL.load(Ordering::Relaxed);
        let end = TLB_SD_END.load(Ordering::Relaxed);
        let pml4 = TLB_SD_PML4.load(Ordering::Relaxed);
        let pcid = TLB_SD_PCID.load(Ordering::Relaxed);
        let generation = TLB_SD_GEN.load(Ordering::Relaxed);
        if TLB_SD_SEQ.load(Ordering::Acquire) == s1 {
            return Some(SdRound {
                round: s1 >> 1,
                addr,
                all,
                end,
                pml4,
                pcid,
                generation,
            });
        }
    }
    None
}

/// Ack bits collected this round: sticky per-CPU bits restricted to
/// targets, valid only while the word still carries this round's tag.
fn shootdown_ack_bits(round: u64, want_mask: u64) -> u64 {
    let w = TLB_SHOOTDOWN_ACK_BITS.load(Ordering::Acquire);
    if (w >> 32) != (round & 0xffff_ffff) {
        return 0;
    }
    w & want_mask
}

/// Acks collected this round (count of `shootdown_ack_bits`).
fn shootdown_acks(round: u64, want_mask: u64) -> usize {
    shootdown_ack_bits(round, want_mask).count_ones() as usize
}

// ── Shared V2 in-place TLB-shootdown service (IF=0 spin loops) ──────────────
// See artifacts/tlb-structural-rca/V2-DESIGN.md.

/// Polling cadence for unbounded IF=0 spin loops (0.011% of 600M budget).
pub const SD_SERVICE_INTERVAL_SPINS: u64 = 1 << 16;

/// Outcome of one in-place 0xFE service attempt.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum IpiService {
    /// Ran `serve_tlb_round(None, false)` for an unserved live round.
    Serviced,
    /// No work needed: IF=1, no IRR[0xFE] pending, writer dead (None), or round already served.
    Nothing,
    /// Deferred by guard: `IN_SD_SERVE[cpu]` or `NMI_ACTIVE[cpu]` was already set.
    Blocked,
}

/// Cumulative count of rounds serviced in place from IF=0 spin loops.
pub static SD_SERVED_INPLACE: AtomicU64 = AtomicU64::new(0);

/// Cumulative count of in-place service attempts blocked by reentrancy/NMI guards.
pub static SD_SERVICE_MISSED: AtomicU64 = AtomicU64::new(0);

static IN_SD_SERVE: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
static NMI_ACTIVE: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];

/// RAII guard for `IN_SD_SERVE[cpu]`.
pub struct InSdServeGuard(usize);

impl Drop for InSdServeGuard {
    fn drop(&mut self) {
        if self.0 < MAX_CPUS {
            IN_SD_SERVE[self.0].store(false, Ordering::Release);
        }
    }
}

/// Enter the per-CPU `IN_SD_SERVE` guard; returns `None` if already active.
#[inline]
pub fn try_enter_sd_serve(cpu: usize) -> Option<InSdServeGuard> {
    if cpu >= MAX_CPUS {
        return None;
    }
    if IN_SD_SERVE[cpu].swap(true, Ordering::AcqRel) {
        return None;
    }
    Some(InSdServeGuard(cpu))
}

/// RAII guard for `NMI_ACTIVE[cpu]`.
pub struct NmiActiveGuard(usize);

impl Drop for NmiActiveGuard {
    fn drop(&mut self) {
        if self.0 < MAX_CPUS {
            NMI_ACTIVE[self.0].store(false, Ordering::Release);
        }
    }
}

/// Mark `cpu` as inside `nmi_handler` until the returned guard drops.
#[inline]
pub fn enter_nmi_active(cpu: usize) -> NmiActiveGuard {
    if cpu < MAX_CPUS {
        NMI_ACTIVE[cpu].store(true, Ordering::Release);
    }
    NmiActiveGuard(cpu)
}

/// xAPIC IRR pending check for vector 0xFE.
/// Prerequisite if x2APIC is ever enabled: route through an `apic::irr_pending(vector)`
/// helper reading MSR `0x820..0x827` instead of MMIO.
#[inline]
pub fn shootdown_ipi_pending() -> bool {
    const LAPIC_IRR_BASE: u64 = 0x200;
    const LAPIC_REG_STRIDE: u64 = 0x10;
    let vec = crate::interrupts::TLB_SHOOTDOWN_IPI_ID as u32;
    let off = LAPIC_IRR_BASE + (vec / 32) as u64 * LAPIC_REG_STRIDE;
    // SAFETY: the LAPIC is an MMIO window mapped through HHDM for the life of
    // the kernel (apic.rs::lapic_base_virt); volatile 32-bit xAPIC read with
    // no side effects on IF, IDT, or kernel memory.
    let word = unsafe {
        core::ptr::read_volatile(
            (crate::arch::x86_64::apic::lapic_base_virt().0 + off) as *const u32,
        )
    };
    word & (1u32 << (vec % 32)) != 0
}

/// Service a pending 0xFE TLB shootdown directly from an IF=0 spin loop.
/// Executes no `int`, issues no EOI, takes no locks, and allocates nothing.
#[inline(never)]
pub fn service_shootdown_inplace() -> IpiService {
    if Current::irq_enabled() {
        return IpiService::Nothing;
    }
    let cpu = current_cpu_id() as usize;
    if cpu >= MAX_CPUS || NMI_ACTIVE[cpu].load(Ordering::Acquire) {
        return IpiService::Blocked;
    }
    if !shootdown_ipi_pending() {
        return IpiService::Nothing;
    }
    let sd = match sd_read_round() {
        Some(sd) => sd,
        None => return IpiService::Nothing,
    };
    if sd_served_round(cpu) >= sd.round {
        return IpiService::Nothing;
    }
    let _guard = match try_enter_sd_serve(cpu) {
        Some(g) => g,
        None => return IpiService::Blocked,
    };
    crate::interrupts::serve_tlb_round(None, /* eoi = */ false);
    SD_SERVED_INPLACE.fetch_add(1, Ordering::Relaxed);
    IpiService::Serviced
}

/// Decode the packed `sched_state` word for the timeout dump (Ferrite
/// shape: low byte = task state, next byte = on_cpu).
fn sched_state_name(st: u32) -> &'static str {
    match st & 0xff {
        crate::sched_rq::ST_NEW => "new",
        crate::sched_rq::ST_RUNNABLE => "runnable",
        crate::sched_rq::ST_RUNNING => "running",
        crate::sched_rq::ST_SLEEPING => "sleeping",
        crate::sched_rq::ST_DEAD => "dead",
        _ => "unknown",
    }
}

fn sched_on_cpu_name(st: u32) -> &'static str {
    match (st >> 8) & 0xff {
        crate::sched_rq::OC_OFF => "off",
        crate::sched_rq::OC_ON => "on",
        crate::sched_rq::OC_WAKE_PENDING => "wake-pending",
        _ => "unknown",
    }
}

/// Per-CPU evidence for a shootdown timeout, printed on BOTH decision
/// branches (the proceed branch used to print none -- coherence audit
/// F6). Never blocks: the CPUS slot and the target process are
/// try_lock only, because a target is exactly the CPU that may be
/// wedged holding them. Per target:
///  - `acked`/`unacked`: did this round's round-tagged ack bit arrive
///    ("took the IPI") or not ("never ran the handler"),
///  - `hb` now, `+since IPI send`, `+since confirmation window opened`:
///    a moving heartbeat proves the CPU ran; a frozen one proves only
///    that it took no ticks (IF=0 section, halt, or wedge) -- it is
///    not halt evidence,
///  - `served`: last round whose flush step ran on this CPU
///    (SD_SERVED_ROUND). `served < round` with `sd_taken` advancing
///    means the IPIs taken were all for older rounds -- delivery for
///    this round is blocked; `served == round` with an unacked bit
///    would mean the ack itself was lost (should be unreachable),
///  - `online`: `CPU_ONLINE_MASK` bit; 0 means the panic handler ran
///    on it (the only clearer) and it is halting forever,
///  - `sched`: packed sched_state of its current thread, if the CPUS
///    slot is free (atomic word; decoded state,on_cpu),
///  - `cr3`: the PML4 mirrored in `CpuLocal.active_proc`, if both the
///    CPUS slot and the process lock are free.
#[allow(unused_assignments)]
fn dump_shootdown_targets(
    targets: u64,
    acked: u64,
    online: u64,
    hb_at_send: &[u64; MAX_CPUS],
    hb_window: &[u64; MAX_CPUS],
    num_cpus: usize,
) {
    for cpu in 0..num_cpus {
        if targets & (1u64 << cpu) == 0 {
            continue;
        }
        let hb = CPU_HEARTBEATS[cpu].load(Ordering::Relaxed);
        let acked_cpu = acked & (1u64 << cpu) != 0;
        let online_cpu = online & (1u64 << cpu) != 0;
        // Yield-path evidence (YIELD-WEDGE-RCA): age of the last int
        // 0x81 entry, where the yielder was, and what it handed the CPU
        // to. u64::MAX age = no yield since boot. `wait_on` is the
        // SpinLock address the CPU is spinning on, if any (0 = none).
        let yield_tick = YIELD_ENTER_TICK[cpu].load(Ordering::Relaxed);
        let yield_age = if yield_tick == u64::MAX {
            u64::MAX
        } else {
            (crate::time::TICKS.load(Ordering::Relaxed) as u64).saturating_sub(yield_tick)
        };
        let yield_rip = YIELD_ENTER_RIP[cpu].load(Ordering::Relaxed);
        let yield_to = YIELD_TARGET_RIP[cpu].load(Ordering::Relaxed);
        let wait_on = crate::sync::spinlock::SPIN_WAIT_ON[cpu.min(15)]
            .load(Ordering::Relaxed);
        let mut tid: Option<u64> = None;
        let mut st: u32 = u32::MAX;
        let mut cr3: u64 = 0;
        let mut cr3_note = " none";
        match CPUS[cpu].try_lock() {
            Some(slot) => {
                let local = slot.as_ref();
                if let Some(t) = local.and_then(|c| c.current.as_ref()) {
                    // SAFETY: the CPUS slot holds a strong ref to the
                    // thread for the guard's lifetime; `id` is immutable
                    // after construction and `sched_state` is only ever
                    // touched atomically, so this racy read of
                    // non-racy data is never a data race.
                    unsafe {
                        let tp = t.data_ptr();
                        tid = Some((*tp).id);
                        st = (*tp).sched_state.load(Ordering::Relaxed);
                    }
                }
                if let Some(pa) = local.and_then(|c| c.active_proc.as_ref()) {
                    match pa.try_lock() {
                        Some(p) => {
                            cr3 = p.cr3.0;
                            cr3_note = "";
                        }
                        None => cr3_note = " (proc locked)",
                    }
                } else {
                    cr3_note = " (no active_proc)";
                }
            }
            None => cr3_note = " (CPUS locked)",
        }
        crate::dprintln!(
            "  [shootdown-timeout] cpu{} {} {} hb={} (+{} send,+{} win) served={} yield_age={} yield_rip={:#x} yield_to={:#x} wait_on={:#x} wait_name={} last_sd_rip={:#x} sched={:#x}({},{}) tid={:?} cr3={:#x}{}",
            cpu,
            if acked_cpu { "acked" } else { "unacked" },
            if online_cpu { "online" } else { "HALTED" },
            hb,
            hb.wrapping_sub(hb_at_send[cpu]),
            hb.wrapping_sub(hb_window[cpu]),
            sd_served_round(cpu),
            yield_age,
            yield_rip,
            yield_to,
            wait_on,
            crate::sync::spinlock::spin_wait_name(cpu),
            crate::interrupts::LAST_SD_RIP[cpu.min(crate::smp::MAX_CPUS - 1)]
                .load(core::sync::atomic::Ordering::Relaxed),
            st,
            sched_state_name(st),
            sched_on_cpu_name(st),
            tid,
            cr3,
            cr3_note,
        );
    }
}

/// True iff every target acked. False = halted-target TIMEOUT-PROCEED:
/// an unacked target may still hold a stale entry, so a caller about
/// to free frames must leak them (audit H4). For mm-targeted flushes
/// the gen was already bumped by `shootdown_others`, so a resuming CPU
/// takes a flushing load at its next switch to this mm; leaking covers
/// the direct-resume window before any such switch.
fn shootdown_common(
    targets: u64,
    pml4: u64,
    pcid: u16,
    tgen: u64,
    addr: u64,
    end: u64,
    all: bool,
) -> bool {
    let num_cpus = CPU_COUNT.load(Ordering::Relaxed).min(MAX_CPUS);
    // Never target a CPU that never came online (see CPU_ONLINE_MASK):
    // legacy all-cores masks derive from CPU_COUNT, which includes
    // APs `boot_aps` marked unusable. Filtered-out CPUs run no user
    // Mm, and a late-coming AP loads fresh tables on first dispatch,
    // so excluding them cannot leave a stale entry in play.
    let targets = {
        let online = CPU_ONLINE_MASK.load(Ordering::SeqCst);
        if online == 0 { targets } else { targets & online }
    };

    // IRQs on across acquire+wait (see lock comment); IF restored below.
    let saved_irqs = Current::irq_enabled();
    with_cpu_state(|st| st.no_preempt += 1);
    crate::arch::x86_64::cpu::sti();
    // Acquire keeping interrupts ENABLED while waiting. A peer CPU can be
    // waiting for this same lock inside SpinLock::lock (IF=0); if this CPU
    // also waited with IF=0, neither could take the other's TLB-shootdown
    // IPI, both would look heartbeat-frozen, and the timeout path would
    // free frames while live stale entries remain (observed:
    // "TIMEOUT-PROCEED init_cpu=2 ... frozen=0x1"). try_lock restores IF
    // on failure, so the loop services IPIs between attempts; the timer
    // cannot switch away (no_preempt above).
    let _sd_guard = loop {
        if let Some(g) = TLB_SHOOTDOWN_LOCK.try_lock() {
            break g;
        }
        crate::arch::x86_64::cpu::sti();
        core::hint::spin_loop();
    };
    let _sd_span = crate::prof::span(crate::prof::P::TlbShootdown);

    // Publish under IRQs off: the seqlock reader must never run on the
    // same CPU as an interrupted writer (see sd_publish).
    crate::arch::x86_64::cpu::cli();
    let round = sd_publish(addr, all, end, pml4, pcid, tgen);
    // The payload is current from here until the tail clears this while
    // still holding TLB_SHOOTDOWN_LOCK: an NMI can attribute it exactly
    // (see nmi_shootdown_recover). Set before any IPI is sent.
    SD_IN_FLIGHT.store(round, Ordering::Release);
    crate::arch::x86_64::cpu::sti();
    TLB_SHOOTDOWN_EXPECTED.store(targets.count_ones() as usize, Ordering::Relaxed);

    TLB_SHOOTDOWN_COUNT.fetch_add(1, Ordering::Relaxed);
    TLB_SHOOTDOWN_PAGES.fetch_add(1, Ordering::Relaxed);

    send_ipi_mask(targets, num_cpus);

    // Heartbeat samples for the timeout evidence dump (see
    // dump_shootdown_targets): one at IPI send, one when the
    // confirmation window opens. Diagnostic only -- never the decision.
    let mut hb_at_send = [0u64; MAX_CPUS];
    for cpu in 0..num_cpus {
        hb_at_send[cpu] = CPU_HEARTBEATS[cpu].load(Ordering::Relaxed);
    }

    let want = targets.count_ones() as usize;
    let mut completed = true;
    let mut spins: u64 = 0;
    let mut since_send: u64 = 0;
    while shootdown_acks(round, targets) < want {
        core::hint::spin_loop();
        spins += 1;
        since_send += 1;
        if since_send >= TLB_SHOOTDOWN_RESEND_SPINS {
            since_send = 0;
            // Sticky per-CPU ack bits accumulate across resends (see
            // TLB_SHOOTDOWN_ACK_BITS): a CPU acking twice still
            // contributes one bit, and the round tag makes an ack from
            // any other round invisible to this wait.
            send_ipi_mask(targets, num_cpus);
        }
        if spins > TLB_SHOOTDOWN_MAX_SPINS {
            TLB_SHOOTDOWN_TIMEOUTS.fetch_add(1, Ordering::Relaxed);
            // Confirmation window (ffh_v12b diagnosis): a peer may be
            // panicking (cli+hlt/poweroff) while this shootdown waits
            // for it, and an unconditional panic here would fire as a
            // SECOND panic, masking the primary. Keep resending for a
            // bounded window: a merely slow target (about to leave an
            // IF=0 section) gets one last chance to ack.
            let mut hb_window = [0u64; MAX_CPUS];
            for cpu in 0..num_cpus {
                hb_window[cpu] = CPU_HEARTBEATS[cpu].load(Ordering::Relaxed);
            }
            let mut cspins: u64 = 0;
            let mut csince: u64 = 0;
            while shootdown_acks(round, targets) < want
                && cspins < TLB_SHOOTDOWN_CONFIRM_SPINS
            {
                core::hint::spin_loop();
                cspins += 1;
                csince += 1;
                if csince >= TLB_SHOOTDOWN_RESEND_SPINS {
                    csince = 0;
                    send_ipi_mask(targets, num_cpus);
                }
            }
            spins += cspins;
            if shootdown_acks(round, targets) >= want {
                break;
            }
            // ── Evidence first, decision second (coherence audit F6) ──
            // The dump runs on BOTH branches; the old proceed branch
            // printed none. Classification:
            //   acked     = took this round's IPI; excluded from the
            //               decision (its handler does not bump the
            //               heartbeat, so a frozen value there means
            //               nothing),
            //   halted    = unacked AND left CPU_ONLINE_MASK: the panic
            //               handler clears its own bit before halting
            //               forever (panic.rs) -- positive halt evidence,
            //   uncertain = unacked AND still online: a frozen heartbeat
            //               is NOT halt proof (a live core in a long IF=0
            //               section reads frozen and will take the IPI
            //               when it resumes), and a ticking one may be
            //               wedged with IF=1. Proceed only when every
            //               unacked target is positively halted;
            //               otherwise panic as before.
            let acked = shootdown_ack_bits(round, targets);
            let unacked = targets & !acked;
            let online = CPU_ONLINE_MASK.load(Ordering::SeqCst);
            let halted = unacked & !online;
            let uncertain = unacked & online;
            crate::dprintln!(
                "[SMP] TLB shootdown TIMEOUT-DECIDE round={} init_cpu={} targets={:#x} acked={:#x} unacked={:#x} halted={:#x} uncertain={:#x}",
                round, current_cpu_id(), targets, acked, unacked, halted, uncertain);
            dump_shootdown_targets(targets, acked, online, &hb_at_send, &hb_window, num_cpus);
            // Which CPUs ever took the 0xFE IPI, and their last vector:
            // distinguishes 'delivery blocked (IF=0)' from 'handler lost the
            // ack' in the panic itself (IF0-WEDGE-RCA H1).
            crate::interrupts::dump_ipi_evidence();
            if uncertain == 0 {
                // TIMEOUT-PROCEED: every unacked target is positively
                // halted, so it may still hold entries for this round's
                // Mm but can never run again. Flag its PCID dirty anyway
                // so no later round's handler can mark the slot clean
                // until a switch performs the flushing load
                // (TLB_SD_DIRTY) -- harmless for a truly halted CPU and
                // debt-preserving if one somehow resumes.
                for cpu in 0..num_cpus {
                    if unacked & (1u64 << cpu) != 0 {
                        sd_dirty_set(cpu, pcid);
                    }
                }
                crate::dprintln!(
                    "[SMP] TLB shootdown {} addr={:#x}: TIMEOUT-PROCEED round={} acks={}/{} bits={:#x} targets={:#x} unacked={:#x} halted={:#x} raw_acks={} frame_lock={} pt_lock={}",
                    if all { "all-cores" } else { "page" }, addr, round,
                    shootdown_acks(round, targets), want, acked, targets, unacked,
                    halted, TLB_SHOOTDOWN_ACKS.load(Ordering::Relaxed),
                    crate::memory::FRAME_ALLOCATOR.is_locked(),
                    crate::memory::space::any_ptl_locked());
                crate::println!(
                    "[SMP] TLB shootdown TIMEOUT-PROCEED init_cpu={} addr={:#x} round={} acks={}/{} bits={:#x} targets={:#x} unacked={:#x} halted={:#x} sched_locked={}",
                    current_cpu_id(), addr, round,
                    shootdown_acks(round, targets), want, acked, targets, unacked,
                    halted, crate::tasks::SCHEDULER.is_locked());
                completed = false;
                break;
            }
            // ── NMI handoff (IF0-WEDGE-RCA H3) ─────────────────────
            // Every unacked online target may be stuck in a long IF=0
            // section: the fixed 0xFE IPI is blocked by IF, NMI is not.
            // The NMI handler on the target flushes its running context
            // and marks this round's PCID dirty there (see
            // nmi_shootdown_recover); it advances NMI_SEEN only after
            // both steps, so advancement is the evidence we wait on.
            let mut nmi_before = [0u64; MAX_CPUS];
            for cpu in 0..num_cpus {
                if uncertain & (1u64 << cpu) != 0 {
                    nmi_before[cpu] = NMI_SEEN[cpu].load(Ordering::Relaxed);
                    lapic_send_nmi(CPU_APIC_IDS[cpu].load(Ordering::Relaxed));
                    NMI_SHOOTDOWN_SENT.fetch_add(1, Ordering::Relaxed);
                }
            }
            let mut nspins: u64 = 0;
            loop {
                let acked_now = shootdown_ack_bits(round, targets);
                let mut pending = 0u64;
                for cpu in 0..num_cpus {
                    if uncertain & (1u64 << cpu) != 0
                        && acked_now & (1u64 << cpu) == 0
                        && NMI_SEEN[cpu].load(Ordering::Acquire) == nmi_before[cpu]
                    {
                        pending |= 1u64 << cpu;
                    }
                }
                if pending == 0 || nspins >= TLB_SHOOTDOWN_NMI_SPINS {
                    break;
                }
                core::hint::spin_loop();
                nspins += 1;
            }
            spins += nspins;
            // Every target may have acked during the NMI wait: then the round
            // completed normally and nothing is owed (no leak needed).
            if shootdown_acks(round, targets) >= want {
                break;
            }
            // Final classification after the bounded wait: a target is
            // covered iff it acked in the meantime or its NMI ran.
            let acked_final = shootdown_ack_bits(round, targets);
            let mut nmi_missing = 0u64;
            for cpu in 0..num_cpus {
                if uncertain & (1u64 << cpu) != 0
                    && acked_final & (1u64 << cpu) == 0
                    && NMI_SEEN[cpu].load(Ordering::Acquire) == nmi_before[cpu]
                {
                    nmi_missing |= 1u64 << cpu;
                }
            }
            if nmi_missing == 0 {
                // H4: proceed, but as a leak. The NMI flush cleaned the
                // running context and the dirty mark keeps the round's
                // PCID out of NOFLUSH until its own flushing load -- yet
                // a target could still touch entries cached before the
                // flush, so frames are never freed under this decision.
                for cpu in 0..num_cpus {
                    if uncertain & (1u64 << cpu) != 0 {
                        sd_dirty_set(cpu, pcid);
                    }
                }
                NMI_SHOOTDOWN_RECOVERED.fetch_add(1, Ordering::Relaxed);
                crate::dprintln!(
                    "[shootdown-nmi] RECOVERED round={} init_cpu={} addr={:#x} targets={:#x} nmi_targets={:#x} acks={}/{} -> proceeding; PCID slots dirty, frames leak (H4)",
                    round, current_cpu_id(), addr, targets, uncertain,
                    shootdown_acks(round, targets), want);
                // Serial is best-effort only (try_print_serial): the target
                // may hold COM1_PORT in its IF=0 section.
                try_print_serial(format_args!(
                    "[shootdown-nmi] RECOVERED round={} init_cpu={} addr={:#x} nmi_targets={:#x} acks={}/{}\n",
                    round, current_cpu_id(), addr, uncertain,
                    shootdown_acks(round, targets), want));
                completed = false;
                break;
            }
            NMI_SHOOTDOWN_PANICKED.fetch_add(1, Ordering::Relaxed);
            crate::dprintln!(
                "[shootdown-nmi] UNRECOVERED round={} init_cpu={} addr={:#x} nmi_missing={:#x}",
                round, current_cpu_id(), addr, nmi_missing);
            for cpu in 0..num_cpus {
                if nmi_missing & (1u64 << cpu) != 0 {
                    let f = NMI_ENTER_FLAGS[cpu].load(Ordering::Relaxed);
                    crate::dprintln!(
                        "  [shootdown-nmi] cpu{} nmi_seen={} nmi_rip={:#x} nmi_flags={:#x} if={}",
                        cpu,
                        NMI_SEEN[cpu].load(Ordering::Relaxed),
                        NMI_ENTER_RIP[cpu].load(Ordering::Relaxed),
                        f,
                        (f >> 9) & 1);
                }
            }
            dump_nmi_shootdown_stats("UNRECOVERED");
            crate::dprintln!(
                "[SMP] TLB shootdown {} addr={:#x}: TIMEOUT round={} acks={}/{} bits={:#x} targets={:#x} unacked={:#x} uncertain={:#x} raw_acks={} frame_lock={} pt_lock={}",
                if all { "all-cores" } else { "page" }, addr, round,
                shootdown_acks(round, targets), want, acked, targets, unacked,
                uncertain, TLB_SHOOTDOWN_ACKS.load(Ordering::Relaxed),
                crate::memory::FRAME_ALLOCATOR.is_locked(),
                crate::memory::space::any_ptl_locked());
            panic!(
                "TLB SHOOTDOWN TIMEOUT acks={}/{} addr={:#x} targets={:#x} unacked={:#x} online={:#x}",
                shootdown_acks(round, targets),
                want,
                addr,
                targets,
                unacked,
                online
            );
        }
    }
    TLB_SPIN_TOTAL.fetch_add(spins, Ordering::Relaxed);
    // Clear while still holding the lock: an NMI that observes a non-zero
    // marker knows the payload cannot be republished underneath it.
    SD_IN_FLIGHT.store(0, Ordering::Release);
    drop(_sd_guard);
    with_cpu_state(|st| st.no_preempt -= 1);
    if !saved_irqs {
        crate::arch::x86_64::cpu::cli();
    }
    completed
}

/// Ferrite `shootdown_others`: bump the address space's generation,
/// refresh this CPU's pcid_gen slot, and IPI only CPUs currently running
/// it. No-op when no other CPU runs it (the common case).
/// False only on the halted-target timeout path (see
/// `shootdown_common`); the gen bump above has already happened, so
/// non-freeing callers (mprotect/fork) are covered by the next
/// switch's flushing load and may ignore the result.
pub fn shootdown_others(proc: &ProcArc, start: u64, end: u64) -> bool {
    if CPU_COUNT.load(Ordering::Relaxed).min(MAX_CPUS) <= 1 {
        return true;
    }
    let my_cpu = current_cpu_id() as usize;
    // Bump the shared AsTlb's generation and snapshot its active mask
    // under ONE process lock: the switch side pairs bit-set before
    // gen-read with this gen-bump before mask-read through the SeqCst
    // total order (see switch_mm_locked), and an exec detaches the
    // Process from its AsTlb under this same lock, so bump and mask
    // always name one object.
    let (phys, pcid, new_gen, targets) = {
        let p = proc.lock();
        let tlb = p.as_tlb.clone();
        let g = tlb.tlb_gen.fetch_add(1, Ordering::SeqCst) + 1;
        (
            p.cr3.0,
            tlb.pcid,
            g,
            tlb.active_cpus.load(Ordering::SeqCst) & !(1u64 << my_cpu),
        )
    };
    if pcid != 0 {
        with_cpu_state(|st| {
            // A dirty PCID owes a flush from a timed-out round: do not
            // refresh the slot even for our own local invalidation --
            // the missed range was not flushed here and only a switch's
            // flushing load clears the debt (TLB_SD_DIRTY).
            if st.active_mm_cr3 == phys && !sd_dirty_test(my_cpu, pcid) {
                st.pcid_gen[(pcid as usize) & 63] =
                    ((pcid as u64) << 48) | (new_gen & 0x0000_ffff_ffff_ffff);
            }
        });
    }
    if targets == 0 {
        return true;
    }
    shootdown_common(targets, phys, pcid, new_gen, start, end, false)
}

/// Flush one page of `proc`'s address space everywhere it runs.
pub fn flush_tlb_page_mm(proc: &ProcArc, addr: u64) -> bool {
    // invlpg never faults; flushing one local page is always valid.
    Current::flush_page(shared::memory::address::VirtAddr(addr));
    shootdown_others(proc, addr, addr + 4096)
}

/// Flush the whole of `proc`'s address space everywhere it runs.
pub fn flush_tlb_all_mm(proc: &ProcArc) -> bool {
    shootdown_others(proc, 0, USER_END)
}

fn all_others_mask() -> u64 {
    let my_cpu = current_cpu_id() as usize;
    let num_cpus = CPU_COUNT.load(Ordering::Relaxed).min(MAX_CPUS);
    if num_cpus == 0 {
        0
    } else {
        (((1u64 << num_cpus) - 1) & !(1u64 << my_cpu)) as u64
    }
}

/// Flush the TLB entry for a single page on all cores (legacy, no Mm
/// targeting: used when no process is at hand, e.g. kernel mappings).
///
/// Used after COW or demand-paging changes so that stale TLB translations
/// don't let a core keep writing to a page that has been marked read-only or
/// unmapped. Sends a cross-core IPI to every other active core and waits for
/// acknowledgment before returning.
pub fn flush_tlb_page(addr: u64) -> bool {
    let num_cpus = CPU_COUNT.load(Ordering::Relaxed).min(MAX_CPUS);
    // invlpg never faults; flushing one local page is always valid.
    Current::flush_page(shared::memory::address::VirtAddr(addr));
    if num_cpus <= 1 {
        return true;
    }
    shootdown_common(all_others_mask(), 0, 0, 0, addr, addr + 4096, false)
}

/// Flush a kernel VA range on every core: local `invlpg` per page, then
/// ONE cross-core shootdown for the whole range (the 0xFE handler flushes
/// per page up to `TLB_SINGLE_PAGE_CEILING`, then reloads CR3). Used by the
/// vmap-stack arena free path, where a slot is a handful of pages and one
/// round beats one round per page.
pub fn flush_tlb_range(start: u64, end: u64) -> bool {
    let num_cpus = CPU_COUNT.load(Ordering::Relaxed).min(MAX_CPUS);
    let mut a = start;
    while a < end {
        // invlpg never faults; flushing local pages is always valid.
        Current::flush_page(shared::memory::address::VirtAddr(a));
        a += shared::memory::address::PAGE_SIZE;
    }
    if num_cpus <= 1 {
        return true;
    }
    shootdown_common(all_others_mask(), 0, 0, 0, start, end, false)
}

/// Flush the entire TLB on all cores (legacy, no Mm targeting).
///
/// Used after `fork_address_space` changes page-table entries across a wide
/// range. Sends a cross-core IPI to every other active core and waits for
/// acknowledgment before returning.
pub fn flush_tlb_all_cores() -> bool {
    let num_cpus = CPU_COUNT.load(Ordering::Relaxed).min(MAX_CPUS);
    // Reload of the running CR3 with its own PCID tag; a masked
    // read_cr3() reload flushes only PCID 0 and misses this CPU's
    // tagged context (coordinator H1 helper, used for consistency).
    Current::flush_all();
    if num_cpus <= 1 {
        return true;
    }
    shootdown_common(all_others_mask(), 0, 0, 0, 0, 0, true)
}

/// Diag-only A/B knob for DSOCACHE-RCA finding #1 (see
/// `artifacts/ffsym/PCID-COUNTERS.md`): built with `DSO_EVICT_FLUSH=1`,
/// [`dso_evict_flush`] performs a full all-cores TLB flush before the DSO
/// cache frees an evicted frame. Default OFF = current behaviour.
/// `option_env!` follows the existing compile-time knob pattern
/// (`DRAGOS_TICK_US`, `DRAGOS_SCANOUT_OFF`): BootInfo carries no kernel
/// cmdline yet.
pub fn dso_evict_flush_enabled() -> bool {
    option_env!("DSO_EVICT_FLUSH").map(|v| v == "1").unwrap_or(false)
}

/// A/B helper for `dsocache::evict_and_free` (`memory/dsocache.rs` is not
/// part of this round; the exact call site is in PCID-COUNTERS.md):
///
/// ```ignore
/// let frames = evict_lru(n);
/// if !frames.is_empty() {
///     let safe = crate::smp::dso_evict_flush(); // no-op `true` when knob OFF
///     let mut alloc = crate::memory::FRAME_ALLOCATOR.lock();
///     for fr in &frames {
///         if safe { alloc.dealloc_pages(*fr, 1); } // else leak: stale entry may remain
///     }
/// }
/// ```
///
/// Call contract: no IRQ-disabling lock (`FRAME_ALLOCATOR`, `DSO_CACHE`,
/// `process.lock()`, ...) may be held -- `shootdown_common` keeps IRQs
/// enabled and waits for acks. Returns true when it is safe to free: the
/// knob is off (current behaviour) or every target acked the flush.
pub fn dso_evict_flush() -> bool {
    if !dso_evict_flush_enabled() {
        return true;
    }
    flush_tlb_all_cores()
}

// ── V1-vs-V2 in-place shootdown acceptance probe (`cfg(feature = "diag")`) ──
// Driven via `/proc/v2shoot_diag` (fs/procfs.rs) and `initrd/v2shoot_probe.c`.
// Runs a bounded IF=0 spin loop inside hardware-IRQ vector 0xDF on a target
// CPU while another CPU calls the real shootdown initiator.
#[cfg(feature = "diag")]
mod v2shoot_diag {
    use super::*;

    /// Default bounded spin budget (~900M iterations > 500M+100M initiator
    /// timeout+confirm budget, so the negative control reaches NMI recovery).
    pub const DEFAULT_MAX_SPINS: u64 = 900_000_000;

    static MODE: AtomicU64 = AtomicU64::new(0); // 0=idle, 1=serviced, 2=negctrl
    static MAX_SPINS: AtomicU64 = AtomicU64::new(DEFAULT_MAX_SPINS);
    static IRQ_ENTERED_MASK: AtomicU64 = AtomicU64::new(0);
    static IRQ_ACTIVE_MASK: AtomicU64 = AtomicU64::new(0);
    static DONE: AtomicBool = AtomicBool::new(false);
    static LAST_SPINS: AtomicU64 = AtomicU64::new(0);
    static LAST_SVC_CALLS: AtomicU64 = AtomicU64::new(0);
    static LAST_SVC_SERVICED: AtomicU64 = AtomicU64::new(0);
    static LAST_ACK_BITS: AtomicU64 = AtomicU64::new(0);
    static LAST_COMPLETED: AtomicBool = AtomicBool::new(false);
    static LAST_TARGET_CPU: AtomicU64 = AtomicU64::new(u64::MAX);
    static LAST_INIT_CPU: AtomicU64 = AtomicU64::new(u64::MAX);

    pub fn reset() {
        MODE.store(0, Ordering::Release);
        MAX_SPINS.store(DEFAULT_MAX_SPINS, Ordering::Release);
        IRQ_ENTERED_MASK.store(0, Ordering::Release);
        IRQ_ACTIVE_MASK.store(0, Ordering::Release);
        DONE.store(false, Ordering::Release);
        LAST_SPINS.store(0, Ordering::Relaxed);
        LAST_SVC_CALLS.store(0, Ordering::Relaxed);
        LAST_SVC_SERVICED.store(0, Ordering::Relaxed);
        LAST_ACK_BITS.store(0, Ordering::Relaxed);
        LAST_COMPLETED.store(false, Ordering::Relaxed);
        LAST_TARGET_CPU.store(u64::MAX, Ordering::Relaxed);
        LAST_INIT_CPU.store(u64::MAX, Ordering::Relaxed);
    }

    pub fn trigger_spin(serviced: bool, max_spins: u64) {
        let cpu = current_cpu_id() as usize;
        let spins = if max_spins == 0 {
            DEFAULT_MAX_SPINS
        } else {
            max_spins
        };
        LAST_TARGET_CPU.store(cpu as u64, Ordering::Relaxed);
        DONE.store(false, Ordering::Release);
        MAX_SPINS.store(spins, Ordering::Release);
        MODE.store(if serviced { 1 } else { 2 }, Ordering::Release);

        // Fixed-delivery self-IPI on V2SHOOT_DIAG_VECTOR (0xDF) with level
        // assert (bit 14). Syscall body runs with IF=1, so the CPU enters
        // `v2shoot_diag_irq_handler` with IF=0 and ISR[0xDF]=1.
        let apic_id = if cpu < MAX_CPUS {
            CPU_APIC_IDS[cpu].load(Ordering::Relaxed)
        } else {
            crate::arch::x86_64::apic::lapic_id()
        };
        let low_word = (crate::interrupts::V2SHOOT_DIAG_VECTOR as u32) | (1 << 14);
        lapic_send_ipi(apic_id, low_word);
        // Yield a few cycles so the self-IPI is taken before returning to user.
        let bit = if cpu < 64 { 1u64 << cpu } else { 0 };
        for _ in 0..10_000u64 {
            if IRQ_ENTERED_MASK.load(Ordering::Acquire) & bit != 0 {
                break;
            }
            core::hint::spin_loop();
        }
    }

    /// Invoked exclusively from `v2shoot_diag_irq_handler` (IF=0, ISR[0xDF]=1).
    pub fn run_in_irq() {
        let cpu = current_cpu_id() as usize;
        let bit = if cpu < 64 { 1u64 << cpu } else { 0 };
        let mode = MODE.load(Ordering::Acquire);
        let max_spins = MAX_SPINS.load(Ordering::Acquire);
        IRQ_ENTERED_MASK.fetch_or(bit, Ordering::Release);
        IRQ_ACTIVE_MASK.fetch_or(bit, Ordering::Release);

        let mut svc: u64 = 0;
        let mut calls: u64 = 0;
        let mut serviced: u64 = 0;
        while svc < max_spins && !DONE.load(Ordering::Acquire) {
            svc = svc.wrapping_add(1);
            if mode == 1 && (svc & (SD_SERVICE_INTERVAL_SPINS - 1)) == 0 {
                calls = calls.wrapping_add(1);
                if service_shootdown_inplace() == IpiService::Serviced {
                    serviced = serviced.wrapping_add(1);
                }
            }
            core::hint::spin_loop();
        }

        LAST_SPINS.store(svc, Ordering::Relaxed);
        LAST_SVC_CALLS.store(calls, Ordering::Relaxed);
        LAST_SVC_SERVICED.store(serviced, Ordering::Relaxed);
        IRQ_ACTIVE_MASK.fetch_and(!bit, Ordering::Release);
    }

    pub fn shoot(addr: u64) -> bool {
        let cpu = current_cpu_id() as usize;
        LAST_INIT_CPU.store(cpu as u64, Ordering::Relaxed);
        let ok = if addr != 0 {
            flush_tlb_page(addr)
        } else {
            flush_tlb_all_cores()
        };
        let ack_bits = TLB_SHOOTDOWN_ACK_BITS.load(Ordering::Acquire);
        LAST_ACK_BITS.store(ack_bits, Ordering::Release);
        LAST_COMPLETED.store(ok, Ordering::Release);
        DONE.store(true, Ordering::Release);
        ok
    }

    pub fn status() -> alloc::string::String {
        use alloc::format;
        format!(
            "mode={} entered_mask={:#x} active_mask={:#x} done={} target_cpu={} init_cpu={} spins={} svc_calls={} svc_serviced={} completed={} ack_bits={:#x} nmi_sent={} nmi_seen={} nmi_recovered={} nmi_panicked={} sd_served_inplace={}\n",
            MODE.load(Ordering::Acquire),
            IRQ_ENTERED_MASK.load(Ordering::Acquire),
            IRQ_ACTIVE_MASK.load(Ordering::Acquire),
            if DONE.load(Ordering::Acquire) { 1 } else { 0 },
            LAST_TARGET_CPU.load(Ordering::Relaxed),
            LAST_INIT_CPU.load(Ordering::Relaxed),
            LAST_SPINS.load(Ordering::Relaxed),
            LAST_SVC_CALLS.load(Ordering::Relaxed),
            LAST_SVC_SERVICED.load(Ordering::Relaxed),
            if LAST_COMPLETED.load(Ordering::Acquire) { 1 } else { 0 },
            LAST_ACK_BITS.load(Ordering::Acquire),
            NMI_SHOOTDOWN_SENT.load(Ordering::Relaxed),
            NMI_SHOOTDOWN_SEEN.load(Ordering::Relaxed),
            NMI_SHOOTDOWN_RECOVERED.load(Ordering::Relaxed),
            NMI_SHOOTDOWN_PANICKED.load(Ordering::Relaxed),
            SD_SERVED_INPLACE.load(Ordering::Relaxed),
        )
    }
}

#[cfg(feature = "diag")]
pub fn v2shoot_diag_reset() {
    v2shoot_diag::reset();
}

#[cfg(feature = "diag")]
pub fn v2shoot_diag_trigger_spin(serviced: bool, max_spins: u64) {
    v2shoot_diag::trigger_spin(serviced, max_spins);
}

#[cfg(feature = "diag")]
pub fn v2shoot_diag_run_in_irq() {
    v2shoot_diag::run_in_irq();
}

#[cfg(feature = "diag")]
pub fn v2shoot_diag_shoot(addr: u64) -> bool {
    v2shoot_diag::shoot(addr)
}

#[cfg(feature = "diag")]
pub fn v2shoot_diag_status() -> alloc::string::String {
    v2shoot_diag::status()
}
