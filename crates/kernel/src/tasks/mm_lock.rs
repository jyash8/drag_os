//! Per-process mm read/write lock — DragOS's analogue of Linux's
//! `mmap_lock`.
//!
//! Serializes page-table walks/mutations against each other across
//! the threads sharing an address space:
//!   * **Readers** (shared): page-fault installation paths
//!     (`cow_write_fault`, demand paging, stack growth) — faults on
//!     sibling threads must be atomic w.r.t. the writers below.
//!   * **Writers** (exclusive): `fork` table copy, `execve`/`exit`
//!     address-space teardown, `munmap` unmapping, `mprotect`
//!     PTE updates.
//!
//! Without this (the previous state), fork copied PTEs with no
//! exclusion while sibling threads faulted COW pages with multi-store
//! PTE updates — torn entries and COW-count desync were reachable.
//!
//! Locking discipline: `mm_lock` is the OUTERMOST mm lock. Order:
//! `mm_lock` → `process.lock()` → `FRAME_ALLOCATOR` →
//! `COW_COUNTS`/`DSO_CACHE` (fault paths take `process.lock()`
//! only briefly via try_lock for VMA lookups AFTER taking mm read;
//! fork takes mm write before its existing process+frame locks).
//!
//! Implementation: a tiny spin RW-lock. The *wait* loops are IF-aware
//! (F12): a waiter that entered with IF=1, or that holds no known cli
//! lock, spins with interrupts ENABLED. This is deliberate: such a
//! waiter must never spin with IF=0, because the holder may be a
//! preempted thread on the same core -- masking the timer would
//! starve it forever (the same lesson as the TLB shootdown lock in
//! smp.rs). A waiter that entered with IF=0 while holding a cli lock
//! never enables IF (that would make the lock holder preemptible and
//! freeze every peer spinning on it): it spins IF=0 and makes progress
//! three ways, in order of preference: (1) it services a pending
//! TLB-shootdown IPI in place by running the IPI handler synchronously
//! (`int 0xFE`, IF still 0; that handler is lock-free), so a masked IPI
//! cannot outlive the shootdown budget because of this loop; (2) every
//! bounded number of rounds it requests a controlled reschedule
//! (`int 0x81`, IF still 0) when the held lock does not intersect the
//! reschedule path; (3) if neither has worked for a much longer bound
//! it panics with the named IF0-WEDGE signature instead of silently
//! wedging the machine. State changes are guarded by a short-lived
//! SpinLock so the counter updates are atomic; the wait itself holds
//! nothing.
//!
//! Writer preference: once a writer queues, new readers wait
//! (except a thread that already holds a read re-entering, see
//! below), so a fork cannot starve under a fault storm.
//!
//! Reentrancy: read-acquire by a thread that already holds a read
//! succeeds immediately and increments that thread's reader-table
//! entry (nested faults during fault
//! handling, e.g. stack growth inside validate called from a fault
//! path already holding read). Write-acquire by the write owner
//! increments a nesting count. Any other reentry (reader→writer
//! upgrade) would self-deadlock and is a caller bug.

use crate::sync::spinlock::SpinLock;
use crate::tasks::ThreadHandle;
use alloc::sync::Arc;

/// One attributed read holder: a thread identity plus how many read
/// holds it currently owns on this mm.
///
/// Identity is the ThreadHandle Arc when one could be captured at
/// acquire time (the normal case); `tid` is the fault-stash tid, or
/// the holder's own id when the stash was 0 (io_uring owner-override
/// regions). Matching prefers Arc identity and falls back to `tid`
/// only for entries recorded without an Arc -- tids come from a
/// monotonic allocator (`next_pid`), so a tid cannot alias a newer
/// thread in practice, and the Arc record is authoritative whenever
/// present. `site`/`line`/`rsp` describe THIS holder's outermost
/// (count 0->1) acquire and are never overwritten by nested acquires.
struct ReaderEntry {
    tid: u64,
    holder: Option<ThreadHandle>,
    count: u32,
    site: &'static str,
    line: u32,
    rsp: u64,
}

/// Bound on simultaneously attributed distinct readers per mm. The
/// table is inline (no allocation under the state lock); acquires
/// beyond the bound are counted in `readers_overflow` unattributed.
/// `readers` (the total used for writer exclusion) stays exact either
/// way -- only upgrade/self attribution degrades past the bound.
const MAX_READER_TABLE: usize = 16;

struct MmLockState {
    /// Total read holds: sum of entry counts + `readers_overflow`.
    readers: u32,
    /// Read holds beyond the attributed-table bound (see above).
    readers_overflow: u32,
    /// Per-thread reader table, indexed by slot; `None` is a free slot.
    /// An entry's ThreadHandle is dropped only by the caller after
    /// releasing the state lock (see `acquire_reader` return value and
    /// `read_release`): dropping it here could run Thread::drop (stack
    /// free through the heap) under the spinlock.
    reader_table: [Option<ReaderEntry>; MAX_READER_TABLE],
    writer: bool,
    writers_waiting: u32,
    write_owner: u64,
    write_count: u32,
    /// Bumped whenever the reader population changes (entry created
    /// or removed), so a writer's wait loop can throttle the
    /// (PROCESS_TABLE-walking) dead-holder scan to a bounded number
    /// of attempts per population instead of once per spin.
    read_gen: u64,
}

pub struct MmLock {
    state: SpinLock<MmLockState>,
}

pub struct MmReadGuard<'a> {
    lock: &'a MmLock,
    /// Identity captured at acquire time (the same key the reader
    /// table was updated under). Drop releases by this stored key and
    /// never recomputes it from `current_thread()`/`my_tid()`: a
    /// recompute can transiently resolve to None/0 (tick window,
    /// fault-stash override) and would then decrement the wrong
    /// partition -- or no partition -- leaking the entry's count
    /// while dropping the total (invariant:
    /// `readers == sum(entry counts) + readers_overflow`).
    tid: u64,
    holder: Option<ThreadHandle>,
}

pub struct MmWriteGuard<'a> {
    lock: &'a MmLock,
}

/// Does `entry` belong to the caller identified by (`tid`, `holder`)?
/// Arc identity decides when the caller resolved a handle; the tid
/// fallback covers entries recorded while `current_thread()` was
/// transiently None (tick take/install window) and callers that could
/// not resolve a handle themselves.
fn entry_matches(entry: &ReaderEntry, tid: u64, holder: Option<&ThreadHandle>) -> bool {
    match holder {
        Some(h) => {
            entry
                .holder
                .as_ref()
                .map_or(false, |x| Arc::ptr_eq(x, h))
                || (entry.holder.is_none() && tid != 0 && entry.tid == tid)
        }
        None => tid != 0 && entry.tid == tid,
    }
}

fn find_reader(
    table: &[Option<ReaderEntry>],
    tid: u64,
    holder: Option<&ThreadHandle>,
) -> Option<usize> {
    table
        .iter()
        .position(|entry| entry.as_ref().map_or(false, |e| entry_matches(e, tid, holder)))
}

/// The tid a reader entry is keyed by: the fault-stash tid when
/// nonzero, else the current thread's own id (io_uring regions stash
/// FAULT_TID as 0 while `current_thread()` still names the worker).
fn effective_tid(tid: u64, holder: Option<&ThreadHandle>) -> u64 {
    if tid != 0 {
        return tid;
    }
    match holder {
        // SAFETY: `h` is a strong reference keeping the Thread live
        // for this call; `id` is immutable after construction.
        Some(h) => unsafe { (*h.data_ptr()).id },
        None => 0,
    }
}

fn current_rsp() -> u64 {
    // Reads the stack pointer only.
    crate::arch::x86_64::cpu::read_rsp()
}

/// Attribute one read acquire to (`tid`, `holder`) under the state
/// lock: increment the caller's entry, or create one recording this
/// acquire as that holder's outermost. Returns the holder Arc when it
/// was NOT stored (entry already had one, table overflow, or a
/// defensive unreachable path) so the caller can drop it after
/// releasing the state lock -- never drop a ThreadHandle under it.
fn acquire_reader(
    s: &mut MmLockState,
    tid: u64,
    holder: Option<ThreadHandle>,
    caller: &'static core::panic::Location<'static>,
) -> Option<ThreadHandle> {
    s.readers += 1;
    if let Some(idx) = find_reader(&s.reader_table, tid, holder.as_ref()) {
        return match &mut s.reader_table[idx] {
            Some(entry) => {
                entry.count += 1;
                if entry.holder.is_none() {
                    // Arc captured late (acquire-time current_thread
                    // was None); storing replaces None, drops nothing.
                    entry.holder = holder;
                    None
                } else {
                    holder
                }
            }
            // Unreachable: find_reader only returns occupied slots.
            None => {
                s.readers_overflow += 1;
                holder
            }
        };
    }
    if let Some(slot) = s.reader_table.iter_mut().find(|slot| slot.is_none()) {
        *slot = Some(ReaderEntry {
            tid,
            holder,
            count: 1,
            site: caller.file(),
            line: caller.line(),
            rsp: current_rsp(),
        });
        s.read_gen = s.read_gen.wrapping_add(1);
        return None;
    }
    s.readers_overflow += 1;
    holder
}

fn my_tid() -> u64 {
    // Stash-aware: current_thread() blocking-locks CPUS[me], which is
    // held across resume_with_signals — a fault there must not re-enter.
    crate::tasks::fault_tid()
}

/// Spin hints per wait round (the historical 1000-iteration budget).
const WAIT_ROUND_SPINS: u32 = 1000;

/// In the IF=0 wait branch, rounds between controlled reschedules
/// (1 round = `WAIT_ROUND_SPINS` spin hints, so 1000 rounds = 1M spins).
const WAIT_ROUNDS_PER_YIELD: u64 = 1000;

/// In the IF=0 wait branch, rounds between TLB-shootdown IPI service
/// polls (64 rounds = 64_000 spin hints).
///
/// The shootdown initiator gives a wedged target
/// `TLB_SHOOTDOWN_MAX_SPINS` (500M) + `TLB_SHOOTDOWN_CONFIRM_SPINS`
/// (100M) = 600M spin hints before it decides (smp.rs). Both loops count
/// `spin_loop()` hints, so the ratio is exact regardless of how fast a
/// hint retires: a pending IPI is picked up within
/// 64_000/600_000_000 = 0.0107% of the shootdown budget -- and, using
/// the "1M spins ~ a few ms" estimate from the shootdown comment in
/// smp.rs, within ~0.3 ms, less than one timer tick (1 tick = 1 ms).
/// The resend interval (1M hints), one yield interval (1M hints) and the
/// whole confirmation window (100M hints) are ~15.6x, ~15.6x and
/// ~1562.5x larger than one service poll period.
const IF0_SERVICE_ROUNDS: u64 = 64;

/// In the IF=0 branch, rounds an unserved pending shootdown IPI may stay
/// pending before the waiter panics with the named IPI-STARVED signature.
/// 50_000 rounds = 50M spin hints = half of the confirmation window
/// (`TLB_SHOOTDOWN_CONFIRM_SPINS`), so the panic names the wedge before
/// the initiator's own timeout can fire. This clock runs only while the
/// IPI cannot be serviced in place (interrupt in service: the waiter is
/// inside another IRQ handler); the normal case is bounded far tighter
/// by `IF0_SERVICE_ROUNDS`.
const IF0_IPI_STARVE_ROUNDS: u64 = 50_000;

/// In the IF=0 branch, rounds tolerated with no IPI service and no
/// reschedule before the waiter panics with the named IF0-WEDGE
/// signature. 1_000_000 rounds = 1B spin hints (seconds) -- far past any
/// legitimate mm critical section (a fork copy of a large address space
/// is tens of ms), so reaching it means the caller holds a scheduler
/// lock across an mm wait and the mm holder cannot run (an AGENTS.md §1
/// order violation), the one state this branch cannot leave on its own.
const IF0_WEDGE_ROUNDS: u64 = 1_000_000;

/// Longest IF=0 mm wait observed this boot, in timer ticks (1 tick =
/// 1 ms; `time::TICKS` is advanced by CPU0's timer). Diagnostic only:
/// TICKS does not advance on a CPU that is itself IF=0, so when the
/// waiter is CPU0 the value is a lower bound; on an AP it is exact as
/// long as CPU0 keeps ticking. Printed in [mm-wait] lines.
static MM_WAIT_IF0_TICKS_MAX: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

fn if0_now_ticks() -> u64 {
    crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64
}

/// Fold `now - start` into the boot-wide IF=0 maximum; returns the
/// elapsed interval (`now - start`) in ticks.
fn if0_record(start: u64) -> u64 {
    use core::sync::atomic::Ordering;
    let d = if0_now_ticks().saturating_sub(start);
    let mut cur = MM_WAIT_IF0_TICKS_MAX.load(Ordering::Relaxed);
    while d > cur {
        match MM_WAIT_IF0_TICKS_MAX.compare_exchange_weak(
            cur,
            d,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => break,
            Err(c) => cur = c,
        }
    }
    d
}

/// In-place TLB-shootdown services executed from an IF=0 mm wait
/// (`int 0xFE` with interrupts still masked). Measurement only: nonzero
/// proves the wait loop converted a pending shootdown IPI into a
/// flush+ack without an IF=1 window; zero over a boot that hit a
/// shootdown timeout means the service never ran where it was needed.
pub use crate::smp::{SD_SERVED_INPLACE, SD_SERVICE_MISSED};
use crate::smp::{IpiService, service_shootdown_inplace, shootdown_ipi_pending};

/// xAPIC register layout (mirrors apic.rs; `lapic_read` there is private,
/// the base is public).
/// Prerequisite if x2APIC is ever enabled: route through an `apic::irr_pending(vector)`
/// helper reading MSR `0x820..0x827` instead of MMIO.
const LAPIC_ISR_BASE: u64 = 0x100;
const LAPIC_REG_STRIDE: u64 = 0x10;

#[inline]
fn lapic_word(base: u64, vector: u32) -> u32 {
    let off = base + (vector / 32) as u64 * LAPIC_REG_STRIDE;
    // SAFETY: the LAPIC is an MMIO window mapped through HHDM for the
    // life of the kernel (apic.rs::lapic_base_virt); this is a volatile
    // 32-bit register read at a documented xAPIC offset with no effect
    // on IF, the IDT, or kernel memory.
    unsafe {
        core::ptr::read_volatile(
            (crate::arch::x86_64::apic::lapic_base_virt().0 + off) as *const u32,
        )
    }
}

/// True while any interrupt is in service (ISR nonempty). Diagnostic only under V2
/// (`service_shootdown_inplace` never EOIs).
fn interrupt_in_service() -> bool {
    (0..8u32).any(|w| lapic_word(LAPIC_ISR_BASE, w * 32) != 0)
}

#[inline]
fn service_shootdown_ipi() -> IpiService {
    service_shootdown_inplace()
}

// Bit flags for `outer_holder_mask`: the cli locks whose holder tags
// this file can observe without taking any lock. This is NOT a general
// held-lock registry -- a lock not listed here is invisible (there is
// no per-CPU held-lock depth counter; adding one would live in
// arch/sync/spinlock.rs, outside this unit).
const OUTER_FRAME_ALLOCATOR: u32 = 1 << 0;
const OUTER_SCHEDULER: u32 = 1 << 1;
const OUTER_PROCESS_TABLE: u32 = 1 << 2;
const OUTER_CPUS_ME: u32 = 1 << 3;
const OUTER_RQS_ME: u32 = 1 << 4;
const OUTER_DSO_CACHE: u32 = 1 << 5;
const OUTER_KBD_WQ: u32 = 1 << 6;
const OUTER_CHILD_WQ: u32 = 1 << 7;
const OUTER_PIPE_WQ: u32 = 1 << 8;
const OUTER_FUTEX_WQ: u32 = 1 << 9;
const OUTER_INPUT_WQ: u32 = 1 << 10;

/// Locks that forbid an `int 0x81` reschedule while held: the
/// scheduler queue, this CPU's slot, this CPU's run queue, and the wait
/// queues its wake/expiry paths can reach (PROCESS_TABLE is included
/// conservatively). FRAME_ALLOCATOR is included too, for a different
/// reason: the exit funnel asserts it empty before diverging
/// (`tasks.rs` exit-funnel check), so rescheduling while holding it
/// could turn a diagnostic into a false-positive panic if the picked
/// thread exits. DSO_CACHE is the only probed lock for which a
/// reschedule is attempted today; any new probe must be classified
/// here explicitly.
const YIELD_UNSAFE: u32 = OUTER_SCHEDULER
    | OUTER_PROCESS_TABLE
    | OUTER_CPUS_ME
    | OUTER_RQS_ME
    | OUTER_FRAME_ALLOCATOR
    | OUTER_KBD_WQ
    | OUTER_CHILD_WQ
    | OUTER_PIPE_WQ
    | OUTER_FUTEX_WQ
    | OUTER_INPUT_WQ;

/// Is `l` held by the CPU with index `cpu`? Plain atomic loads only.
/// `cpu` is passed in so a multi-lock probe reads the LAPIC id once.
/// Best-effort by nature (holder tags are diagnostics): a lock acquired
/// by another CPU in the window between its `is_locked` CAS and its
/// `holder_cpu` store can read a stale holder -- the same race the
/// per-lock `is_locked_by_current_cpu` has always had.
#[inline]
fn held_by_me<T>(l: &SpinLock<T>, cpu: u8) -> bool {
    l.is_locked() && l.holder_cpu() == cpu
}

/// Snapshot of the cli locks held by THIS CPU that this file can see.
/// Used twice: by the debug/diag order probe at acquire entry, and once
/// per wait (IF=0 caller only) by the wait policy. Must be called with
/// no lock held that could make `current_cpu_id` ambiguous -- it takes
/// nothing (plain atomic loads; LAPIC id read).
fn outer_holder_mask(my_tid: u64) -> u32 {
    let cpu = crate::smp::current_cpu_id() as usize;
    let cpu8 = cpu as u8;
    let mut m = 0u32;
    // FRAME_ALLOCATOR is a RawSpinLock: its holder restores IF after
    // acquiring and can therefore be descheduled. A holder on THIS CPU may
    // be a different thread -- then it is not an outer lock of ours (the mm
    // corollary only forbids taking mm under a lock WE hold), and letting
    // the wait reschedule is exactly what lets that holder run and release
    // it. Compare holder_tid (mm-wedge-rca §5.1); fall back to the
    // conservative CPU check only when our identity is unknown.
    let frame_is_mine = if my_tid != 0 {
        // tid identity is stronger than the CPU check: a peer thread's hold
        // on this CPU must not count as ours.
        crate::memory::FRAME_ALLOCATOR.is_locked()
            && crate::memory::FRAME_ALLOCATOR.holder_tid() == my_tid
    } else {
        // Unknown identity: stay conservative.
        crate::memory::FRAME_ALLOCATOR.is_locked_by_current_cpu()
    };
    if frame_is_mine {
        m |= OUTER_FRAME_ALLOCATOR;
    }
    if held_by_me(&crate::tasks::SCHEDULER, cpu8) {
        m |= OUTER_SCHEDULER;
    }
    if held_by_me(&crate::tasks::PROCESS_TABLE, cpu8) {
        m |= OUTER_PROCESS_TABLE;
    }
    if crate::smp::CPUS
        .get(cpu)
        .map_or(false, |l| held_by_me(l, cpu8))
    {
        m |= OUTER_CPUS_ME;
    }
    if crate::sched::RQS
        .get(cpu)
        .map_or(false, |l| held_by_me(&**l, cpu8))
    {
        m |= OUTER_RQS_ME;
    }
    if crate::memory::dsocache::DSO_CACHE.is_locked_by_current_cpu() {
        m |= OUTER_DSO_CACHE;
    }
    if held_by_me(&crate::tasks::KEYBOARD_WAIT_QUEUE, cpu8) {
        m |= OUTER_KBD_WQ;
    }
    if held_by_me(&crate::tasks::CHILD_WAIT_QUEUE, cpu8) {
        m |= OUTER_CHILD_WQ;
    }
    if held_by_me(&crate::tasks::PIPE_WAIT_QUEUE, cpu8) {
        m |= OUTER_PIPE_WQ;
    }
    if held_by_me(&crate::tasks::FUTEX_WAIT_QUEUE, cpu8) {
        m |= OUTER_FUTEX_WQ;
    }
    if held_by_me(&crate::tasks::INPUT_WAIT_QUEUE, cpu8) {
        m |= OUTER_INPUT_WQ;
    }
    m
}

/// Voluntary `int 0x81` reschedule with IF still 0.
///
/// The IDT gate is an interrupt gate, so the handler runs with IF=0 and
/// the saved RFLAGS restores IF=0 when this thread resumes: the caller's
/// outer cli locks are never held in a preemptible state. The thread
/// stays Runnable (this is a yield, not a park), so it is guaranteed to
/// be scheduled again without any waker -- a bounded,
/// waker-independent reschedule in the AGENTS.md §16.16 sense.
///
/// Before yielding, charge this thread's own vruntime (the RawSpinLock
/// wait precedent) so the scheduler prefers the descheduled mm holder
/// over the yielding waiter. try_lock only: this runs under arbitrary
/// outer locks, so it must never block on the Thread lock.
fn reschedule_under_lock(round: u64) {
    if let Some(me) = crate::tasks::current_thread() {
        if let Some(mut g) = me.try_lock() {
            g.vruntime = g.vruntime.saturating_add(4096u64 << round.min(6));
        }
    }
    // SAFETY: 0x81 is the kernel's voluntary-yield vector (IDT interrupt
    // gate, DPL 0); the handler saves and restores this thread's full
    // frame, and the asm makes no register or memory assumption.
    unsafe {
        crate::arch::x86_64::cpu::yield_now_keep_if();
    }
}

/// Wait-loop state for `read()`/`write()`: the outer-holder snapshot is
/// taken lazily (only an IF=0 caller pays for it) and reused for every
/// round, plus the counters that drive IPI service, the reschedule
/// cadence, the wedge bound and the diagnostic.
struct WaitPolicy {
    was_enabled: bool,
    /// Waiting thread identity, diagnostics only.
    tid: u64,
    outer: Option<u32>,
    rounds: u64,
    /// TICKS at the first IF=0 round. Never reset: IF is never enabled in
    /// this branch, so the whole wait is one IF=0 interval.
    if0_start: Option<u64>,
    /// Round at which an unserved pending IPI was first seen while the
    /// in-place service was blocked (interrupt in service); None while
    /// no such IPI is waiting. This is the explicit cumulative bound on
    /// pending-IPI time (see IF0_IPI_STARVE_ROUNDS).
    pending_since: Option<u64>,
    /// Round of the last successful service or reschedule, for the wedge
    /// bound.
    last_progress_round: u64,
    /// TICKS of the last [mm-wait] report (rate limit).
    last_report_tick: u64,
}

impl WaitPolicy {
    fn new(was_enabled: bool, tid: u64) -> Self {
        Self {
            was_enabled,
            tid,
            outer: None,
            rounds: 0,
            if0_start: None,
            pending_since: None,
            last_progress_round: 0,
            last_report_tick: 0,
        }
    }

    /// One wait step. Two branches, each with its own liveness argument:
    ///
    /// * **Preemptible wait** (`was_enabled || outer == 0`): unchanged
    ///   behavior -- IF is enabled around the spin. Deadlock-free because
    ///   a holder preempted on this core can be scheduled by the timer,
    ///   and no known cli lock is held (or the caller was already
    ///   preemptible, e.g. a RawSpinLock holder, which restores IF after
    ///   acquiring).
    /// * **IF=0 wait under a cli lock** (`!was_enabled && outer != 0`):
    ///   `spin_if0` -- IF is never enabled here.
    fn wait(&mut self) {
        let was_enabled = self.was_enabled;
        let outer = match self.outer {
            Some(m) => m,
            None => {
                let m = if was_enabled { 0 } else { outer_holder_mask(self.tid) };
                self.outer = Some(m);
                m
            }
        };
        self.rounds = self.rounds.wrapping_add(1);
        if was_enabled || outer == 0 {
            if !was_enabled {
                crate::interrupts::enable_interrupts();
            }
            for _ in 0..WAIT_ROUND_SPINS {
                core::hint::spin_loop();
            }
            if !was_enabled {
                crate::interrupts::disable_interrupts();
            }
            return;
        }
        self.spin_if0(outer);
    }

    /// The IF=0 wait branch (F12): IF is never enabled while a probed cli
    /// lock is held. Enabling it would make this thread preemptible while
    /// it holds `outer`'s locks; every peer spinning on those stays IF=0
    /// and freezes its heartbeat (F12), the precondition for a TLB
    /// shootdown TIMEOUT-PROCEED and for outliving the holder.
    ///
    /// The bound that matters for the shootdown is the *pending-IPI* time,
    /// not the cumulative IF=0 time: an IPI is serviced the moment it can
    /// be run in place, however long the wait lasts. Progress, in order of
    /// preference, at every `IF0_SERVICE_ROUNDS` checkpoint:
    ///  1. Service a pending shootdown IPI in place (`int 0xFE`, IF
    ///     still 0): bounded by one poll period, 64k spin hints =
    ///     0.0107% of the 600M-hint shootdown budget.
    ///  2. If an unserved IPI is pending but cannot be serviced (ISR
    ///     busy: inside another handler), the pending clock runs and the
    ///     IPI-STARVED panic names it after `IF0_IPI_STARVE_ROUNDS`
    ///     (50M hints, half the confirmation window).
    ///  3. If the held mask is YIELD-safe, the controlled `int 0x81`
    ///     reschedule runs every `WAIT_ROUNDS_PER_YIELD` rounds, so a
    ///     holder preempted on this core can get the CPU back without
    ///     ever exposing the outer lock to an asynchronous preemption.
    ///     A reschedule is a service *opportunity*, not a service: the
    ///     pending clock above does not stop for it.
    ///  4. If no reschedule is possible at all (`YIELD_UNSAFE`) and no IPI
    ///     can be serviced for `IF0_WEDGE_ROUNDS`, panic with the named
    ///     IF0-WEDGE signature: the caller holds a lock the reschedule
    ///     path needs, and the mm holder cannot run.
    ///
    /// The service (step 1) runs before the YIELD_SAFE/YIELD_UNSAFE split
    /// below, so BOTH branches reach it -- verified in
    /// artifacts/coherence-audit/MM-WAIT-IPI2.md §1.
    fn spin_if0(&mut self, outer: u32) {
        if self.if0_start.is_none() {
            self.if0_start = Some(if0_now_ticks());
            self.last_progress_round = self.rounds;
        }
        for _ in 0..WAIT_ROUND_SPINS {
            core::hint::spin_loop();
        }
        if self.rounds % IF0_SERVICE_ROUNDS != 0 {
            return;
        }
        let waited = if0_record(self.if0_start.unwrap_or_else(if0_now_ticks));
        // 1. In-place IPI service, shared by both branches below.
        match service_shootdown_ipi() {
            IpiService::Serviced => {
                self.last_progress_round = self.rounds;
                self.pending_since = None;
                return;
            }
            IpiService::Blocked => {
                let first = self.pending_since.is_none();
                let start = *self.pending_since.get_or_insert(self.rounds);
                if first {
                    SD_SERVICE_MISSED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                }
                if self.rounds.wrapping_sub(start) >= IF0_IPI_STARVE_ROUNDS {
                    panic!(
                        "[mm-wait] IPI-STARVED tid={} rounds={} pending_rounds={} outer={:#x} if0_ticks={} mm_wait_if0_ticks_max={} sd_served_inplace={} sd_service_missed={} -- TLB-shootdown IPI pending but not serviceable (inside another interrupt handler); the initiator is about to time out",
                        self.tid,
                        self.rounds,
                        self.rounds.wrapping_sub(start),
                        outer,
                        waited,
                        MM_WAIT_IF0_TICKS_MAX.load(core::sync::atomic::Ordering::Relaxed),
                        SD_SERVED_INPLACE.load(core::sync::atomic::Ordering::Relaxed),
                        SD_SERVICE_MISSED.load(core::sync::atomic::Ordering::Relaxed),
                    );
                }
            }
            IpiService::Nothing => {
                self.pending_since = None;
            }
        }
        if outer & YIELD_UNSAFE == 0 {
            if self.rounds % WAIT_ROUNDS_PER_YIELD == 0 {
                reschedule_under_lock(self.rounds / WAIT_ROUNDS_PER_YIELD);
                self.last_progress_round = self.rounds;
            }
        } else {
            // The reschedule path itself takes a lock this thread holds:
            // the documented mm-outermost violation.
            let stuck = self.rounds.wrapping_sub(self.last_progress_round);
            if stuck >= IF0_WEDGE_ROUNDS {
                panic!(
                    "[mm-wait] IF0-WEDGE tid={} rounds={} outer={:#x} if0_ticks={} mm_wait_if0_ticks_max={} isr_busy={} pending_ipi={} sd_served_inplace={} sd_service_missed={} -- IF=0 wait with no reschedule path and no IPI service; caller holds an outer cli lock across mm acquire (AGENTS.md \u{00a7}1)",
                    self.tid,
                    self.rounds,
                    outer,
                    waited,
                    MM_WAIT_IF0_TICKS_MAX.load(core::sync::atomic::Ordering::Relaxed),
                    interrupt_in_service(),
                    shootdown_ipi_pending(),
                    SD_SERVED_INPLACE.load(core::sync::atomic::Ordering::Relaxed),
                    SD_SERVICE_MISSED.load(core::sync::atomic::Ordering::Relaxed),
                );
            }
        }
        if waited >= self.last_report_tick.saturating_add(50) {
            self.last_report_tick = waited;
            static REPORTED: core::sync::atomic::AtomicU32 =
                core::sync::atomic::AtomicU32::new(0);
            if REPORTED.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 8 {
                crate::dprintln!(
                    "[mm-wait] tid={} rounds={} outer={:#x} if0_ticks={} mm_wait_if0_ticks_max={} yield_safe={} pending_ipi={} sd_served_inplace={} sd_service_missed={} -- IF=0 wait on mm (mm holder must release)",
                    self.tid,
                    self.rounds,
                    outer,
                    waited,
                    MM_WAIT_IF0_TICKS_MAX.load(core::sync::atomic::Ordering::Relaxed),
                    outer & YIELD_UNSAFE == 0,
                    shootdown_ipi_pending(),
                    SD_SERVED_INPLACE.load(core::sync::atomic::Ordering::Relaxed),
                    SD_SERVICE_MISSED.load(core::sync::atomic::Ordering::Relaxed),
                );
            }
        }
    }

    /// End-of-wait audit, called once the mm guard is acquired. A wait
    /// that leaves with an unserved shootdown IPI still pending pushes
    /// the service obligation onto the next IF=0 section (the hardware
    /// cannot deliver while IF stays 0), so make one last in-place
    /// attempt here -- the caller is still IF=0 and holds no state lock.
    /// Only waits that actually entered `spin_if0` pay the IRR read.
    fn finish(&mut self) {
        if self.if0_start.is_none() || !shootdown_ipi_pending() {
            return;
        }
        match service_shootdown_ipi() {
            IpiService::Serviced | IpiService::Nothing => {}
            IpiService::Blocked => {
                SD_SERVICE_MISSED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            }
        }
    }
}

/// Best-effort F12 order probe for mm read/write acquire; compiled only
/// into debug or `diag` builds.
///
/// An mm acquire under a cli lock can make the caller preemptible
/// mid-critical-section in the preemptible wait branch: peer cores then
/// spin IF=0 on that lock and freeze their heartbeats. The only cheap
/// signal that *some* lock is held is IF=0 -- but IF=0 alone proves
/// nothing and must not be asserted on: interrupt-gate entry (page
/// fault, timer) starts with IF=0 and the fault path is this lock's
/// main legitimate caller; several syscall helpers also return with
/// IF=0 after dropping their lock (`with_current_process` ends with
/// `cli()`). What is checked here instead is this CPU's holder tag on
/// the specific locks whose acquisition before mm would be a documented
/// order violation (AGENTS.md §1 -- mm_lock is outermost: never under
/// FRAME_ALLOCATOR, SCHEDULER, CPUS[k] or PROCESS_TABLE).
///
/// `outer_holder_mask` also feeds the wait policy (see `WaitPolicy`),
/// which is why it additionally probes RQS[this], DSO_CACHE and the wait
/// queues -- those do not assert here, they only decide whether an IF=0
/// wait may reschedule.
///
/// Limits: any lock not in `outer_holder_mask` is invisible -- there is
/// no per-CPU held-lock registry, so only a lock-depth counter inside
/// `spinlock.rs` could make this complete; and once a wait has entered
/// the preemptible branch, even the IF=0 hint is gone.
#[cfg(any(debug_assertions, feature = "diag"))]
fn mm_acquire_order_probe(what: &str, caller: &core::panic::Location<'static>, my_tid: u64) {
    let m = outer_holder_mask(my_tid);
    const ORDER: u32 =
        OUTER_FRAME_ALLOCATOR | OUTER_SCHEDULER | OUTER_PROCESS_TABLE | OUTER_CPUS_ME;
    if m & ORDER != 0 {
        let cpu = crate::smp::current_cpu_id() as usize;
        crate::dprintln!(
            "[mm-order] mm {} acquire at {}:{} cpu={} if={} held_by_this_cpu: FRAME_ALLOCATOR={} SCHEDULER={} PROCESS_TABLE={} CPUS[{}]={}",
            what,
            caller.file(),
            caller.line(),
            cpu,
            crate::interrupts::interrupts_enabled(),
            m & OUTER_FRAME_ALLOCATOR != 0,
            m & OUTER_SCHEDULER != 0,
            m & OUTER_PROCESS_TABLE != 0,
            cpu,
            m & OUTER_CPUS_ME != 0
        );
        debug_assert!(false, "mm acquire under an outer cli lock (see [mm-order])");
    }
}

/// Never-blocking mirror of the saved-frame shape gate in
/// `smp::resume_frame_usable` (which takes the holder's Thread lock and
/// is therefore unusable from the mm-wait dump). Verdict only -- no
/// lock, no side effect. Kept separate so drift here can mislabel a
/// diagnostic line, never a dispatch decision.
#[cfg(feature = "diag")]
fn diag_frame_shape_usable(sp: u64) -> bool {
    if sp == 0 || sp & 7 != 0 || sp < 0xffff_8000_0000_0000 {
        return false;
    }
    // SAFETY: sp passed the kernel-pointer + alignment gate exactly as
    // in smp::resume_frame_usable; diag-only read of the saved frame.
    let ctx = unsafe { &*(sp as *const crate::tasks::CpuContext) };
    match ctx.cs {
        cs if cs == crate::arch::x86_64::gdt::KERNEL_CODE_SELECTOR as u64 => {
            ctx.rip >= 0xffff_ffff_8000_0000
        }
        cs if cs == crate::arch::x86_64::gdt::USER_CODE_SELECTOR as u64 => {
            ctx.rip != 0
                && ctx.rsp < 0x0000_8000_0000_0000
                && ctx.ss == crate::arch::x86_64::gdt::USER_DATA_SELECTOR as u64
        }
        _ => false,
    }
}

/// Bounded liveness-scan attempts per holder record in `write()`'s wait
/// loop: the scan walks PROCESS_TABLE, so it is retried only a fixed number
/// of times for one recorded holder.
const RECLAIM_TRIES: u32 = 64;

/// A holder is provably dead only when BOTH hold:
///   * its packed sched state is ST_DEAD -- the enqueue CAS gate refuses a
///     Dead task, so it can never run again; and
///   * no PROCESS_TABLE process still lists it -- every reference that could
///     still make it runnable (or that would tear it down) is gone.
/// A merely parked thread is Sleeping, never Dead, so it is never reclaimed.
///
/// Must be called with the mm state lock NOT held: it takes PROCESS_TABLE,
/// then one process lock at a time (the documented mm_lock -> process.lock
/// order, in the same brief-table-lock-then-scan shape exit_current_thread
/// uses). `h` is a strong reference, so the Thread allocation stays live
/// across the check.
fn holder_provably_dead(h: &ThreadHandle) -> bool {
    if crate::sched_rq::state_of(h) != crate::sched_rq::ST_DEAD {
        return false;
    }
    // try_lock only, never a blocking acquire: this runs from the mm wait
    // loop, which may be IF=0 under arbitrary outer locks. A blocking
    // PROCESS_TABLE/process acquire here is an unbounded IF=0 section in
    // which a pending shootdown IPI cannot be serviced -- exactly the
    // delivery-block shape the wait-loop service exists to prevent
    // (artifacts/coherence-audit/MM-WAIT-IPI2.md §3). Busy means "not
    // provably dead": the caller keeps waiting and retries on a later
    // pass, so only the reclaim is delayed, never the liveness decision.
    let procs: alloc::vec::Vec<_> = match crate::tasks::PROCESS_TABLE.try_lock() {
        Some(t) => t.values().cloned().collect(),
        None => return false,
    };
    for p in procs {
        let threads: alloc::vec::Vec<_> = match p.try_lock() {
            Some(t) => t.threads.values().cloned().collect(),
            None => return false,
        };
        for t in threads {
            if Arc::ptr_eq(&t, h) {
                return false;
            }
        }
    }
    true
}

impl MmLock {
    pub const fn new() -> Self {
        Self {
            state: SpinLock::new(MmLockState {
                readers: 0,
                readers_overflow: 0,
                reader_table: [
                    None, None, None, None, None, None, None, None, None, None, None, None,
                    None, None, None, None,
                ],
                writer: false,
                writers_waiting: 0,
                write_owner: 0,
                write_count: 0,
                read_gen: 0,
            }),
        }
    }

    /// (acquire RSP, acquire file, acquire line) of the CALLING
    /// thread's outermost read hold, or (0, "", 0) if it holds none.
    pub fn read_acquire_info(&self) -> (u64, &'static str, u32) {
        let holder = crate::tasks::current_thread();
        let tid = effective_tid(my_tid(), holder.as_ref());
        let s = self.state.lock();
        match find_reader(&s.reader_table, tid, holder.as_ref()) {
            Some(idx) => match &s.reader_table[idx] {
                Some(e) => (e.rsp, e.site, e.line),
                None => (0, "", 0),
            },
            None => (0, "", 0),
        }
    }

    /// True when the CALLING thread already holds this lock for read.
    /// Exact per-thread attribution (reader table), never inferred
    /// from a single global owner: a thread that dropped its read is
    /// not accused just because a sibling still holds one.
    pub fn self_holds_read(&self) -> bool {
        let holder = crate::tasks::current_thread();
        let tid = effective_tid(my_tid(), holder.as_ref());
        let s = self.state.lock();
        find_reader(&s.reader_table, tid, holder.as_ref()).is_some()
    }

    /// Release ALL read holds attributed to `tid` (thread-exit
    /// cleanup). A thread that dies holding read guards leaks them
    /// forever: its stack is abandoned without unwinding, so the
    /// guards' Drops never run and every later writer on the mm
    /// wedges. Nested holds are the same entry's count, so one
    /// removal releases the thread's total -- an earlier depth-1-only
    /// decrement leaked the remainder with no attribution left to
    /// reclaim it. Callers pass the exiting thread's tid; the current
    /// thread's Arc (the dying thread itself, in the exit funnel) is
    /// used as the identity match when resolvable.
    pub fn release_read_hold_of(&self, tid: u64) {
        if tid == 0 {
            return;
        }
        // current_thread() is safe here: the only caller is
        // exit_thread_internal before set_current_thread(None), with no
        // CPUS slot held. Taken BEFORE the state lock (never under it).
        let me = crate::tasks::current_thread();
        self.release_reads(tid, me.as_ref());
    }

    /// Release ALL read holds attributed to thread `h`, matched by Arc
    /// identity. For paths that know the dying thread's handle but
    /// never run it again -- the Dead-class purge in tasks/wait.rs,
    /// which erases the thread from every queue without an exit
    /// funnel pass.
    pub fn release_read_hold_of_handle(&self, h: &ThreadHandle) {
        let tid = effective_tid(0, Some(h));
        self.release_reads(tid, Some(h));
    }

    fn release_reads(&self, tid: u64, holder: Option<&ThreadHandle>) {
        let (released, remaining, old) = {
            let mut s = self.state.lock();
            match find_reader(&s.reader_table, tid, holder) {
                Some(idx) => match s.reader_table[idx].take() {
                    Some(entry) => {
                        s.readers -= entry.count;
                        s.read_gen = s.read_gen.wrapping_add(1);
                        (entry.count, s.readers, entry.holder)
                    }
                    // Unreachable: find_reader only returns occupied slots.
                    None => (0, s.readers, None),
                },
                None => (0, s.readers, None),
            }
        };
        // Outside the state lock: this may be the Thread's last reference.
        drop(old);
        if released > 0 {
            crate::dprintln!(
                "[mm-lock] released abandoned read hold tid={} released={} remaining={}",
                tid, released, remaining
            );
        }
    }

    #[track_caller]
    pub fn read(&self) -> MmReadGuard<'_> {
        let caller = core::panic::Location::caller();
        let tid = my_tid();
        let was_enabled = crate::interrupts::interrupts_enabled();
        let mut wait = WaitPolicy::new(was_enabled, tid);
        #[cfg(any(debug_assertions, feature = "diag"))]
        mm_acquire_order_probe("read", caller, tid);
        // TEMP-DIAG: lost-holder watchdog (v71 FORKCOW wedge: all CPUs
        // spinning in read()). Prints owner tids after ~3000 failed
        // iterations; distinguishes lost WRITE holder (writer=true)
        // from lost READ holder behind writer preference. Diag builds
        // only (F13): it inspects foreign locks and must not exist in a
        // production kernel.
        #[cfg(feature = "diag")]
        let mut diag_iter: u32 = 0;
        loop {
            // Resolve the caller's identity BEFORE the state lock.
            // `current_thread()` is the atomic fast path (try_lock
            // fallback), so this stays brief; the lock itself is
            // held only for the table update.
            let holder = crate::tasks::current_thread();
            let eff_tid = effective_tid(tid, holder.as_ref());
            // The guard carries this acquire's identity for Drop (see
            // MmReadGuard); clone before `holder` moves into the table.
            let guard_holder = holder.clone();
            let mut spare: Option<ThreadHandle> = None;
            let acquired = {
                let mut s = self.state.lock();
                let nested =
                    find_reader(&s.reader_table, eff_tid, holder.as_ref()).is_some();
                if !s.writer && (s.writers_waiting == 0 || nested) {
                    spare = acquire_reader(&mut s, eff_tid, holder, caller);
                    true
                } else if s.writer && s.write_owner == eff_tid {
                    // Writer re-entering as reader (e.g. fault during
                    // fork copy on the forking thread): attribute the
                    // hold like any other, so its Drop and the exit
                    // funnel release find it by the same key.
                    spare = acquire_reader(&mut s, eff_tid, holder, caller);
                    true
                } else {
                    false
                }
            };
            // Outside the state lock: an Arc the table did not store.
            drop(spare);
            if acquired {
                // Last-chance IPI service before leaving the wait with
                // IF still 0 (see WaitPolicy::finish).
                wait.finish();
                return MmReadGuard {
                    lock: self,
                    tid: eff_tid,
                    holder: guard_holder,
                };
            }
            #[cfg(feature = "diag")]
            {
                diag_iter += 1;
                if diag_iter >= 3000 {
                    diag_iter = 0;
                    static NDG: core::sync::atomic::AtomicU32 =
                        core::sync::atomic::AtomicU32::new(0);
                    // Rate limit per boot: 16 dumps then silence.
                    if NDG.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 16 {
                        self.diag_dump_read_waiter(tid);
                    }
                }
            }
            wait.wait();
        }
    }

    #[track_caller]
    pub fn write(&self) -> MmWriteGuard<'_> {
        let tid = my_tid();
        // Caller of this acquire, for the read->write upgrade panic below.
        let caller = core::panic::Location::caller();
        let was_enabled = crate::interrupts::interrupts_enabled();
        let mut wait = WaitPolicy::new(was_enabled, tid);
        #[cfg(any(debug_assertions, feature = "diag"))]
        mm_acquire_order_probe("write", caller, tid);
        // TEMP-DIAG: see read() watchdog.
        let mut diag_iter: u32 = 0;
        // Owner-death recovery throttle (see reclaim_if_dead): the liveness
        // scan walks PROCESS_TABLE, so it runs a bounded number of times per
        // reader population, not once per spin.
        let mut reclaim_gen: u64 = 0;
        let mut reclaim_tries: u32 = 0;
        // Resolve the caller's identity once, before any state lock:
        // upgrade detection below matches the caller's own reader-table
        // entry by Arc identity (tid fallback only when no handle).
        let holder = crate::tasks::current_thread();
        let eff_tid = effective_tid(tid, holder.as_ref());
        {
            let mut s = self.state.lock();
            if s.writer && s.write_owner == eff_tid {
                s.write_count += 1;
                return MmWriteGuard { lock: self };
            }
            s.writers_waiting += 1;
        }
        loop {
            let mut upgrade: Option<(u32, &'static str, u32, Option<ThreadHandle>, bool)> = None;
            {
                let mut s = self.state.lock();
                if s.writer && s.write_owner == eff_tid {
                    s.writers_waiting -= 1;
                    s.write_count += 1;
                    drop(s);
                    // Last-chance IPI service before leaving the wait
                    // with IF still 0 (see WaitPolicy::finish).
                    wait.finish();
                    return MmWriteGuard { lock: self };
                }
                // H5a detector (mm-lock read->write upgrade): a thread
                // holding mm READ that asks for WRITE can never make
                // progress -- write requires readers == 0, which
                // includes the caller's own holds. The doc calls this
                // a caller bug; make it loud instead of a silent
                // spin-deadlock (the frame-corruption investigation's
                // H5a hypothesis).
                //
                // Genuine means the CALLER has its own reader-table
                // entry. Other threads' holds (s.readers > 0 with no
                // caller entry) are the normal wait case and must
                // never fire this: the old single-owner record accused
                // the outermost reader after it had already dropped,
                // while a nested sibling still held.
                if !s.writer {
                    if let Some(idx) =
                        find_reader(&s.reader_table, eff_tid, holder.as_ref())
                    {
                        let (site, line, entry_holder, by_arc) =
                            match &s.reader_table[idx] {
                                Some(e) => (
                                    e.site,
                                    e.line,
                                    e.holder.clone(),
                                    match (&e.holder, &holder) {
                                        (Some(eh), Some(ch)) => {
                                            Arc::ptr_eq(eh, ch)
                                        }
                                        _ => false,
                                    },
                                ),
                                // Unreachable: find_reader only returns
                                // occupied slots.
                                None => ("", 0, None, false),
                            };
                        // Matched by Arc identity, or by tid against an
                        // entry recorded without one (tids are monotonic
                        // -- see entry_matches): either way the caller
                        // itself is the holder.
                        let same_thread = by_arc || eff_tid != 0;
                        upgrade = Some((s.readers, site, line, entry_holder, same_thread));
                    } else if s.readers == 0 {
                        s.writers_waiting -= 1;
                        s.writer = true;
                        s.write_owner = eff_tid;
                        s.write_count = 1;
                        drop(s);
                        // Last-chance IPI service before leaving the wait
                        // with IF still 0 (see WaitPolicy::finish).
                        wait.finish();
                        return MmWriteGuard { lock: self };
                    }
                }
            }
            if let Some((readers, site, line, holder, same_thread)) = upgrade {
                // Owner-death recovery takes precedence over the panic: a
                // recycled tid on a provably-dead holder is a leaked read,
                // not an upgrade (the old raw-pointer record could not tell
                // them apart). Only a genuinely live holder panics.
                let reclaimed = match &holder {
                    Some(h) => self.reclaim_if_dead(h),
                    None => false,
                };
                if reclaimed {
                    continue;
                }
                self.panic_upgrade(eff_tid, caller, readers, site, line, holder.as_ref(), same_thread);
            }
            diag_iter += 1;
            if diag_iter >= 3000 {
                diag_iter = 0;
                // Throttled dead-holder recovery for the non-upgrade
                // case: a dead thread's abandoned holds would
                // otherwise wedge every writer forever. Bounded
                // attempts per reader population (read_gen); the scan
                // walks PROCESS_TABLE, so it must never run per spin.
                // Any attributed dead entry qualifies, not just a
                // single recorded owner.
                let (holders, generation) = {
                    let s = self.state.lock();
                    if s.writer || s.readers == 0 {
                        (alloc::vec::Vec::new(), 0)
                    } else {
                        (
                            s.reader_table
                                .iter()
                                .filter_map(|e| {
                                    e.as_ref().and_then(|e| e.holder.clone())
                                })
                                .collect::<alloc::vec::Vec<_>>(),
                            s.read_gen,
                        )
                    }
                };
                if generation != reclaim_gen {
                    reclaim_gen = generation;
                    reclaim_tries = 0;
                }
                let mut reclaimed_any = false;
                for h in &holders {
                    if reclaim_tries >= RECLAIM_TRIES {
                        break;
                    }
                    reclaim_tries += 1;
                    if self.reclaim_if_dead(h) {
                        reclaimed_any = true;
                        break;
                    }
                }
                if reclaimed_any {
                    continue;
                }
                #[cfg(feature = "diag")]
                {
                    static NDGW: core::sync::atomic::AtomicU32 =
                        core::sync::atomic::AtomicU32::new(0);
                    if NDGW.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 16 {
                        // try_lock only: this runs in the wait path, never
                        // block on the state lock (F13). Copy out, then
                        // print with no lock held.
                        let snap = self.state.try_lock().map(|s| {
                            (s.write_owner, s.writer, s.readers, s.writers_waiting)
                        });
                        match snap {
                            Some((wo, wr, rd, ww)) => crate::dprintln!(
                                "[mmwait-write] my_tid={} write_owner={} writer={} readers={} writers_waiting={}",
                                tid, wo, wr, rd, ww
                            ),
                            None => crate::dprintln!(
                                "[mmwait-write] my_tid={} <mm state busy>",
                                tid
                            ),
                        }
                    }
                }
            }
            wait.wait();
        }
    }

    /// Lost-holder dump for `read()`'s watchdog (diag builds only).
    ///
    /// Runs from the mm wait path, where the caller may hold arbitrary
    /// outer locks (AGENTS.md §1), so it must never block on a foreign
    /// lock: every lock below is `try_lock`-ed, a busy one is reported
    /// as `<busy>` and skipped, and no guard is held across a
    /// `dprintln!`. The blocking version this replaces could deadlock
    /// against the very contention it was diagnosing (F13,
    /// artifacts/coherence-audit/REPORT.md).
    #[cfg(feature = "diag")]
    fn diag_dump_read_waiter(&self, my_tid: u64) {
        let (wo, wr, rd, ww) = match self.state.try_lock() {
            Some(s) => (s.write_owner, s.writer, s.readers, s.writers_waiting),
            None => {
                crate::dprintln!("[mmwait-read] my_tid={} <mm state busy>", my_tid);
                return;
            }
        };
        crate::dprintln!(
            "[mmwait-read] my_tid={} write_owner={} writer={} readers={} writers_waiting={}",
            my_tid, wo, wr, rd, ww
        );
        if wo == 0 {
            return;
        }
        // PROCESS_TABLE and each process lock: try_lock only. Blocking
        // here would invert against every holder currently waiting on
        // this mm.
        let procs: alloc::vec::Vec<_> = match crate::tasks::PROCESS_TABLE.try_lock() {
            Some(t) => t.values().cloned().collect(),
            None => {
                crate::dprintln!("[mmwait-holder] tid={} <PROCESS_TABLE busy>", wo);
                return;
            }
        };
        let mut skipped = 0usize;
        for p in procs {
            let threads: alloc::vec::Vec<_> = match p.try_lock() {
                Some(t) => t.threads.values().cloned().collect(),
                None => {
                    skipped += 1;
                    continue;
                }
            };
            for h in threads {
                // SAFETY: diag only, holder is lost/frozen; plain field
                // reads via data_ptr (no lock).
                let g = unsafe { &*h.data_ptr() };
                if g.id != wo {
                    continue;
                }
                let raw = g.sched_state.load(core::sync::atomic::Ordering::Relaxed);
                let mut cur_on: i32 = -1;
                for ci in 0..crate::smp::MAX_CPUS {
                    // try_lock: never wait on a per-CPU slot.
                    let Some(slot) = crate::smp::CPUS[ci].try_lock() else {
                        continue;
                    };
                    if let Some(c) = slot.as_ref().and_then(|cl| cl.current.as_ref()) {
                        let cg = unsafe { &*c.data_ptr() };
                        if cg.id == wo {
                            cur_on = ci as i32;
                        }
                    }
                }
                crate::dprintln!(
                    "[mmwait-holder] tid={} state={} oc={} in_tree={} pending_block={} stack_ptr={:#x} current_on={} vruntime={} last_cpu={}",
                    wo, raw & 0xff, (raw >> 8) & 0xff, g.rb.in_tree,
                    g.pending_block.is_some(), g.stack_ptr, cur_on,
                    g.vruntime, g.last_cpu.load(core::sync::atomic::Ordering::Relaxed)
                );
                // Saved frame + shape verdict. `resume_frame_usable`
                // blocks on the holder's own Thread lock, so mirror its
                // gate read-only (diag_frame_shape_usable).
                {
                    let sp = g.stack_ptr;
                    if sp != 0 && sp & 7 == 0 && sp >= 0xffff_8000_0000_0000 {
                        // SAFETY: sp passed the same kernel-pointer +
                        // alignment gate resume_frame_usable applies
                        // before reading the frame; diag-only read.
                        let ctx = unsafe { &*(sp as *const crate::tasks::CpuContext) };
                        crate::dprintln!(
                            "[mmwait-frame] tid={} usable={} rip={:#x} cs={:#x} rsp={:#x} ss={:#x}",
                            wo, diag_frame_shape_usable(sp), ctx.rip, ctx.cs, ctx.rsp, ctx.ss
                        );
                    } else {
                        crate::dprintln!(
                            "[mmwait-frame] tid={} usable=false sp_bad={:#x}",
                            wo, sp
                        );
                    }
                }
                // Which tree (if any) reaches this node + stopped flag.
                // Every lock try_lock; print only what was obtained.
                let stopped_txt = match g.process.try_lock() {
                    Some(p) => alloc::format!(
                        "{}",
                        p.stopped.load(core::sync::atomic::Ordering::Relaxed)
                    ),
                    None => alloc::string::String::from("<thread busy>"),
                };
                let mut in_rq_mask: u32 = 0;
                let mut valid_mask: u32 = 0;
                let mut busy_mask: u32 = 0;
                let mut rq_lines: alloc::vec::Vec<alloc::string::String> =
                    alloc::vec::Vec::new();
                for ci in 0..crate::smp::MAX_CPUS {
                    let Some(rq) = crate::sched::RQS[ci].try_lock() else {
                        busy_mask |= 1 << ci;
                        continue;
                    };
                    if rq.debug_validate() {
                        valid_mask |= 1 << ci;
                    }
                    let snap = rq.snapshot_handles();
                    if snap.iter().any(|h| {
                        let hg = unsafe { &*h.data_ptr() };
                        hg.id == wo
                    }) {
                        in_rq_mask |= 1 << ci;
                        // Structural position + keys ahead of holder.
                        let mut line = alloc::string::String::new();
                        let mut idx: i64 = -1;
                        for (i, h) in snap.iter().enumerate() {
                            let hg = unsafe { &*h.data_ptr() };
                            if hg.id == wo {
                                idx = i as i64;
                            }
                            if i < 8 {
                                line.push_str(&alloc::format!(
                                    "({},{},s{}) ",
                                    hg.id,
                                    hg.vruntime,
                                    hg.sched_state.load(core::sync::atomic::Ordering::Relaxed)
                                        & 0xff
                                ));
                            }
                        }
                        rq_lines.push(alloc::format!(
                            "[mmwait-holder3] tid={} rq{} idx={} len={} MIN_VR={} head={}",
                            wo,
                            ci,
                            idx,
                            snap.len(),
                            crate::sched::MIN_VRUNTIME.load(core::sync::atomic::Ordering::Relaxed),
                            line
                        ));
                    }
                }
                for line in rq_lines {
                    crate::dprintln!("{}", line);
                }
                crate::dprintln!(
                    "[mmwait-holder2] tid={} stopped={} in_rq_mask={:#b} valid_mask={:#b} busy_mask={:#b} owner={:#x}",
                    wo, stopped_txt, in_rq_mask, valid_mask, busy_mask, g.rb.owner
                );
                // Sustained identical lost-holder signature (Runnable+
                // linked, current nowhere, frozen vruntime) means the
                // holder may never run. Report it loudly instead of
                // panicking: the old fail-fast panic ran under arbitrary
                // caller locks and could kill the machine from its own
                // diagnostic (F13). A debug build keeps the fail-fast
                // for developers, where halting at the dump is
                // acceptable; release/test builds only log.
                {
                    static LAST_SIG: core::sync::atomic::AtomicU64 =
                        core::sync::atomic::AtomicU64::new(0);
                    static SAME_N: core::sync::atomic::AtomicU32 =
                        core::sync::atomic::AtomicU32::new(0);
                    let sig = wo.wrapping_mul(0x9e37_79b9_7f4a_7c15)
                        ^ g.vruntime.wrapping_mul(0xbf58_476d_1ce4_e5b9)
                        ^ (((raw & 0xff) as u64) << 56)
                        ^ ((in_rq_mask as u64) << 48)
                        ^ ((valid_mask as u64) << 40)
                        ^ (((cur_on + 1) as u64) << 32);
                    if cur_on < 0
                        && LAST_SIG.load(core::sync::atomic::Ordering::Relaxed) == sig
                    {
                        let n =
                            SAME_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) + 1;
                        if n % 12 == 0 {
                            crate::dprintln!(
                                "[mmwait] LOST MM HOLDER tid={} state={} vr={} in_rq={:#b} (sustained identical signature x{}; see [mmwait-holder] dumps)",
                                wo, raw & 0xff, g.vruntime, in_rq_mask, n
                            );
                            #[cfg(debug_assertions)]
                            panic!(
                                "[mmwait] LOST MM HOLDER tid={} state={} vr={} in_rq={:#b} (sustained identical signature x{}; debug fail-fast, see [mmwait-holder] dumps)",
                                wo, raw & 0xff, g.vruntime, in_rq_mask, n
                            );
                        }
                    } else {
                        LAST_SIG.store(sig, core::sync::atomic::Ordering::Relaxed);
                        SAME_N.store(0, core::sync::atomic::Ordering::Relaxed);
                    }
                }
                // Who is current where? Collect under try-held guards,
                // print after every guard is dropped.
                let mut cpu_lines: alloc::vec::Vec<(usize, Option<alloc::string::String>)> =
                    alloc::vec::Vec::new();
                for ci in 0..crate::smp::MAX_CPUS {
                    match crate::smp::CPUS[ci].try_lock() {
                        Some(slot) => {
                            let txt = slot
                                .as_ref()
                                .and_then(|cl| cl.current.as_ref())
                                .map(|c| {
                                    let cg = unsafe { &*c.data_ptr() };
                                    let craw = cg.sched_state.load(
                                        core::sync::atomic::Ordering::Relaxed,
                                    );
                                    alloc::format!(
                                        "cur_tid={} state={} oc={} vr={} in_tree={} pending={} stack_ptr={:#x}",
                                        cg.id, craw & 0xff, (craw >> 8) & 0xff, cg.vruntime,
                                        cg.rb.in_tree, cg.pending_block.is_some(), cg.stack_ptr
                                    )
                                });
                            cpu_lines.push((ci, txt));
                        }
                        None => cpu_lines.push((
                            ci,
                            Some(alloc::string::String::from("<busy>")),
                        )),
                    }
                }
                for (ci, txt) in cpu_lines {
                    match txt {
                        Some(t) => crate::dprintln!("[mmwait-cpu] cpu{} {}", ci, t),
                        None => crate::dprintln!("[mmwait-cpu] cpu{} cur=None", ci),
                    }
                }
                return;
            }
        }
        if skipped == 0 {
            crate::dprintln!(
                "[mmwait-holder] tid={} NOT FOUND in any process threads",
                wo
            );
        } else {
            crate::dprintln!(
                "[mmwait-holder] tid={} not found in scanned processes ({} process lock(s) busy)",
                wo, skipped
            );
        }
    }

    /// Dead-holder recovery: reclaim ALL of `h`'s abandoned read holds
    /// iff `h` is provably dead, removing its reader-table entry (its
    /// whole count) at once. Must be called WITHOUT the state lock
    /// held (the liveness check walks PROCESS_TABLE and takes process
    /// locks); the entry is re-verified under the lock before any
    /// counter is touched, so a concurrent release or a second
    /// writer's reclaim can win at most once.
    fn reclaim_if_dead(&self, h: &ThreadHandle) -> bool {
        if !holder_provably_dead(h) {
            return false;
        }
        let dead_tid = effective_tid(0, Some(h));
        let (released, site, line, remaining, old) = {
            let mut s = self.state.lock();
            if s.writer || s.readers == 0 {
                return false;
            }
            // Re-verify AFTER the liveness scan: the entry may have
            // been released or replaced while the state lock was
            // dropped. Arc identity (not tid) is the check -- a
            // recycled tid cannot alias.
            match find_reader(&s.reader_table, dead_tid, Some(h)) {
                Some(idx) => match s.reader_table[idx].take() {
                    Some(entry) => {
                        s.readers -= entry.count;
                        s.read_gen = s.read_gen.wrapping_add(1);
                        let site = entry.site;
                        let line = entry.line;
                        let holder = entry.holder;
                        (entry.count, site, line, s.readers, holder)
                    }
                    // Unreachable: find_reader only returns occupied slots.
                    None => return false,
                },
                None => return false,
            }
        };
        // Outside the state lock: this may be the Thread's last reference.
        drop(old);
        crate::dprintln!(
            "[mm-lock] reclaimed abandoned read holder_tid={} released={} remaining={} site={}:{} (holder provably dead: absent from PROCESS_TABLE and sched_state=Dead)",
            dead_tid, released, remaining, site, line
        );
        true
    }

    /// Panic for a genuine read->write upgrade: the caller itself
    /// holds a read entry (matched in write() by Arc identity, or by
    /// tid against an Arc-less entry), so no amount of waiting or
    /// dead-holder reclaim can progress it. Reports the holder's REAL
    /// state from the strong reference instead of a raw pointer plus a
    /// liveness scan, and the holder's own outermost acquire site.
    /// No blocking lock is taken here (try_lock only, in the dump).
    fn panic_upgrade(
        &self,
        tid: u64,
        caller: &'static core::panic::Location<'static>,
        readers: u32,
        site: &'static str,
        line: u32,
        holder: Option<&ThreadHandle>,
        same_thread: bool,
    ) -> ! {
        let (h_id, h_state, h_pending, h_stack, h_cpu) = match holder {
            Some(h) => {
                // SAFETY: `h` is a strong reference held by the caller for
                // this whole call, so the Thread allocation is live; `id` is
                // immutable and `sched_state`/`running_cpu` are atomics.
                let g = unsafe { &*h.data_ptr() };
                let raw = g.sched_state.load(core::sync::atomic::Ordering::Relaxed);
                // Plain fields only under try_lock: a blocking lock in the
                // panic path could re-enter on the caller's own Thread lock.
                let (pending, sp) = match h.try_lock() {
                    Some(t) => (t.pending_block.is_some(), t.stack_ptr),
                    None => (false, 0),
                };
                (
                    g.id,
                    raw & 0xff,
                    pending,
                    sp,
                    g.running_cpu.load(core::sync::atomic::Ordering::Relaxed),
                )
            }
            None => (tid, 0, false, 0, u8::MAX),
        };
        panic!(
            "[mm-lock] READ->WRITE UPGRADE tid={} readers={} at {}:{} (read held since {}:{}) holder_tid={} holder_state={} holder_alive={} holder_pending={} holder_stack={:#x} holder_cpu={} same_thread={} (self-deadlock; caller bug, see tasks/mm_lock.rs)",
            tid,
            readers,
            caller.file(),
            caller.line(),
            site,
            line,
            h_id,
            h_state,
            h_state != crate::sched_rq::ST_DEAD,
            h_pending,
            h_stack,
            h_cpu,
            same_thread,
        );
    }

    fn read_release(&self, tid: u64, holder: Option<&ThreadHandle>) {
        // `tid`/`holder` are the identity stored in the guard at
        // acquire time -- exact by construction, never recomputed.
        // Fallbacks, in order, all before touching any counter:
        // identity match, then tid-only (entry recorded without an
        // Arc, or this guard's Arc was the transiently-None case),
        // then the unattributable (0, None) entry shape.
        let mut unattributed = false;
        let old = {
            let mut s = self.state.lock();
            let idx = find_reader(&s.reader_table, tid, holder)
                .or_else(|| {
                    s.reader_table.iter().position(|e| {
                        e.as_ref().map_or(false, |e| tid != 0 && e.tid == tid)
                    })
                })
                .or_else(|| {
                    s.reader_table.iter().position(|e| {
                        e.as_ref()
                            .map_or(false, |e| tid == 0 && holder.is_none() && e.tid == 0 && e.holder.is_none())
                    })
                });
            match idx {
                Some(idx) => {
                    let count_after = match &mut s.reader_table[idx] {
                        Some(e) => {
                            e.count -= 1;
                            e.count
                        }
                        // Unreachable: the searches above only return
                        // occupied slots.
                        None => 0,
                    };
                    s.readers -= 1;
                    if count_after == 0 {
                        s.read_gen = s.read_gen.wrapping_add(1);
                        match s.reader_table[idx].take() {
                            Some(entry) => entry.holder,
                            None => None,
                        }
                    } else {
                        None
                    }
                }
                None if s.readers_overflow > 0 => {
                    // Table-overflow acquire: counted in the overflow
                    // partition, released from it. Entry counts and
                    // their sum are untouched.
                    s.readers_overflow -= 1;
                    s.readers -= 1;
                    None
                }
                None => {
                    // Defensive (unreachable with guard-stored
                    // identity): no entry and no overflow partition to
                    // charge. Touch NO counter -- decrementing
                    // `readers` here would strand a live entry's count
                    // in the sum and underflow a later release.
                    // Logged after unlocking (below); reclaim by Arc
                    // identity can still recover an attributed entry.
                    unattributed = true;
                    None
                }
            }
        };
        // Outside the state lock: this may be the Thread's last reference
        // (Thread::drop frees stacks through the heap allocator).
        drop(old);
        if unattributed {
            crate::dprintln!(
                "[mm-lock] read_release unattributed tid={} (no entry, no overflow) -- leaking hold, counters untouched",
                tid
            );
        }
    }

    fn write_release(&self) {
        let mut s = self.state.lock();
        s.write_count -= 1;
        if s.write_count == 0 {
            s.writer = false;
            s.write_owner = 0;
        }
    }
}

impl Drop for MmReadGuard<'_> {
    fn drop(&mut self) {
        self.lock.read_release(self.tid, self.holder.as_ref());
    }
}

impl Drop for MmWriteGuard<'_> {
    fn drop(&mut self) {
        self.lock.write_release();
    }
}
