use core::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize};

use crate::arch::{Arch, Current};
use crate::sync::spinlock::SpinLock;
use crate::drivers::rtc::DateTime;

// This will increment 1000 times a second
pub static TICKS: AtomicUsize = AtomicUsize::new(0);

// ---- Global deadline wheel (Ferrite time.rs shape) ----
// Threads parked with a deadline register (deadline, seq) -> handle
// (block_current_thread). CPU0's tick pops due entries under this
// lock, DROPS it, then wakes each thread whose pending_block still
// shows an expired deadline — no wait-queue scans and no locks held
// across wakes in tick context. Stale entries (woken by other paths
// first) are skipped by the pending_block recheck; a thread that
// re-parked with a later deadline is likewise skipped (its current
// pending deadline governs). GLOBAL_NEXT_TICKS mirrors the wheel
// minimum for tickless rearm.
struct TimerWheel {
    map: alloc::collections::BTreeMap<(u64, u64), crate::tasks::ThreadHandle>,
    seq: u64,
}
static TIMER_WHEEL: SpinLock<TimerWheel> = SpinLock::named(
    "TIMER_WHEEL",
    TimerWheel { map: alloc::collections::BTreeMap::new(), seq: 0 },
);
pub static GLOBAL_NEXT_TICKS: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(u64::MAX);

/// TSC of the last rate-limited CPU0 wake IPI (see register_wait_deadline).
/// 0 = none sent yet. CAS-claimed by the single sender that wins each
/// >=1ms window, so AP park storms emit at most one wake IPI per ms.
static LAST_CPU0_WAKE_TSC: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

pub fn register_wait_deadline(t: &crate::tasks::ThreadHandle, deadline: u64) {
    if deadline == u64::MAX {
        return;
    }
    let mut w = TIMER_WHEEL.lock();
    w.seq += 1;
    let seq = w.seq;
    w.map.insert((deadline, seq), t.clone());
    let next = w.map.keys().next().map(|k| k.0).unwrap_or(u64::MAX);
    let prev = GLOBAL_NEXT_TICKS.swap(next, core::sync::atomic::Ordering::AcqRel);
    drop(w);
    // Ferrite update_global_next (ferrite-ref time.rs:107-118): an
    // earlier wheel minimum wakes CPU0 to arm its LAPIC for the new
    // deadline instead of waiting out the <=4ms rearm clamp.
    if next >= prev {
        return;
    }
    if crate::smp::current_cpu_id() == 0 {
        // Ferrite reprogram_local arm, no IPI/handler entry: program
        // this CPU's LAPIC earlier directly. lapic_timer_rearm's
        // TSC-deadline guard skips the MSR write when an earlier
        // deadline is already armed; cap by the slice end (same math
        // as the tick rearm below) so the count-register path can
        // never stretch a nearer preemption slice.
        let now_ticks = TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64;
        let delta_us = next
            .saturating_sub(now_ticks)
            .saturating_mul(1000)
            .clamp(50, 4000);
        let slice_end = crate::smp::with_cpu_state_ref(|st| st.slice_end_tsc);
        let now_tsc = Current::cycles();
        let period_us = if slice_end > now_tsc {
            let khz = crate::prof::tsc_khz().max(1);
            let rem_us = ((slice_end - now_tsc) * 1000 / khz).clamp(50, 4000);
            delta_us.min(rem_us)
        } else {
            delta_us
        };
        // arch-seam: takes microsecond period_us directly, not Arch::timer_arm deadline_ticks.
        crate::arch::x86_64::apic::lapic_timer_rearm(period_us as u32);
        return;
    }
    // AP sender: rate-limited IPI to CPU0. Re-enabled (was disabled in
    // a29c431 after a GPF, selector 0x5820 cpu0 pid0, right after
    // clone3 bursts) with the storm bounded:
    //
    // The timer vector IS the LAPIC tick vector (interrupts.rs:55,
    // :88-89), so delivery to CPU0 is hardware-identical to a LAPIC
    // timer tick: same IDT gate, same IF masking, same naked
    // handler -> timer_rust_handler. CPU0 already takes that handler
    // at LAPIC cadence (>=1ms; 50us floor near slice ends) from
    // arbitrary IF=1 points in passing IPI-off runs, and
    // expire_timers is try_lock (never blocks on the wheel holder),
    // pre-EOI work stays try_lock-only, and the AGENTS section 3
    // EOI -> rearm -> schedule order is untouched. The ICR encoding
    // matches the production TLB-shootdown IPI (smp.rs send_ipi_mask)
    // and CPU_APIC_IDS[0] is populated by detect_cpu_count before APs
    // park threads, ruling out encoding/stale-id as the GPF cause.
    // What the unbounded version added was frequency: one full tick
    // (vdso + expire + net poll + timer_tick_on_core stack switch)
    // per earlier-minimum insert, back-to-back at clone-burst park
    // rates, correlated with the very park/switch windows on CPU0.
    // The CAS claim below caps wake IPIs at one per 1ms system-wide
    // (the LAPIC's own baseline cadence), so worst-case entry rate
    // is ~2x the tick rate CPU0 already survives. Residual risk,
    // stated plainly: this bounds frequency, it does not prove a
    // hypothetical single-entry unsafe window impossible; if the
    // a29c431 GPF recurs at this cadence, fall back to flag-only
    // (dirty bit checked in the tick/idle paths) and keep the <=4ms
    // clamp as the latency bound.
    // SAFETY: _rdtsc is a bare register read.
    let now_tsc = Current::cycles();
    let per_ms = crate::prof::tsc_khz().max(1) as u64;
    let mut last = LAST_CPU0_WAKE_TSC.load(core::sync::atomic::Ordering::Relaxed);
    loop {
        if last != 0 && now_tsc.wrapping_sub(last) < per_ms {
            return;
        }
        match LAST_CPU0_WAKE_TSC.compare_exchange_weak(
            last,
            now_tsc,
            core::sync::atomic::Ordering::AcqRel,
            core::sync::atomic::Ordering::Relaxed,
        ) {
            Ok(_) => break,
            Err(v) => last = v,
        }
    }
    let apic0 = crate::smp::CPU_APIC_IDS[0].load(core::sync::atomic::Ordering::Relaxed);
    // arch-seam: explicit LAPIC ICR level/assert bit (1 << 14) not exposed on Arch::send_ipi.
    crate::arch::x86_64::apic::lapic_send_ipi(
        apic0,
        (crate::interrupts::TIMER_INTERRUPT_ID as u32) | (1 << 14),
    );
}

/// CPU0 tick: pop all due wheel entries (one short lock), then wake
/// lock-free. Returns woken count.
pub fn expire_timers(now: u64) -> usize {
    let due: alloc::vec::Vec<crate::tasks::ThreadHandle> = {
        // Tick context (pre-EOI): NEVER block on the wheel lock — the
        // interrupted thread on this CPU may hold it (register path);
        // a blocking acquire self-deadlocks the CPU0 tick and freezes
        // TICKS globally (observed at clone/park storms). Contention
        // defers expiry to the next tick (entries stay queued).
        let Some(mut w) = TIMER_WHEEL.try_lock() else { return 0 };
        let mut due = alloc::vec::Vec::new();
        loop {
            let first = w.map.keys().next().copied();
            match first {
                Some(k) if k.0 <= now => {
                    if let Some(h) = w.map.remove(&k) {
                        due.push(h);
                    }
                }
                _ => break,
            }
        }
        let next = w.map.keys().next().map(|k| k.0).unwrap_or(u64::MAX);
        GLOBAL_NEXT_TICKS.store(next, core::sync::atomic::Ordering::Release);
        due
    };
    let mut woken = 0;
    for h in &due {
        let expired = match h.try_lock() {
            Some(mut g) => {
                let ex = matches!(&g.pending_block, Some(pb) if pb.deadline().map_or(false, |d| d <= now));
                if ex {
                    g.pending_block = None;
                }
                ex
            }
            None => false,
        };
        if expired {
            crate::sched::wake_to_local(h, 4);
            woken += 1;
        }
    }
    if woken > 0 {
        crate::tasks::FD_ACTIVITY_GEN.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    }
    woken
}

/// TSC of the last whole-ms boundary accounted into TICKS (tickless
/// jump accounting: handler entries no longer imply exactly 1ms).
static LAST_TICK_TSC: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

// ponytail: TEMP-DIAG tick-cost census accumulators (rdtsc cycles), only
// compiled with `dsp_verbose` feature to keep the hot path lean.
#[cfg(feature = "dsp_verbose")]
static TICK_NS_SUM: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
#[cfg(feature = "dsp_verbose")]
static TICK_COUNT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
#[cfg(feature = "dsp_verbose")]
static TICK_MAX: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Nanoseconds since boot (1 tick = 1 ms = 1_000_000 ns).
pub static BOOT_REALTIME_NS: AtomicI64 = AtomicI64::new(0);
/// TICKS value captured when `BOOT_REALTIME_NS` was set, so realtime can be
/// advanced by `TICKS - BOOT_TICKS` ticks.
pub static BOOT_TICKS: AtomicUsize = AtomicUsize::new(0);

/// Initializes the realtime clock base from the CMOS RTC. Call once during
/// kernel init, before any user program can call `clock_gettime`.
pub fn init_realtime_clock() {
    let dt = crate::drivers::rtc::read_datetime();
    let secs = datetime_to_unix_seconds(&dt);
    BOOT_REALTIME_NS.store(secs.saturating_mul(1_000_000_000), core::sync::atomic::Ordering::Relaxed);
    BOOT_TICKS.store(TICKS.load(core::sync::atomic::Ordering::Relaxed), core::sync::atomic::Ordering::Relaxed);
}

fn is_leap(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

/// Converts a `DateTime` (UTC) to seconds since the Unix epoch (1970-01-01).
pub fn datetime_to_unix_seconds(dt: &DateTime) -> i64 {
    let y = dt.year as i64;
    let m = dt.month as i64;
    let d = dt.day as i64;
    let h = dt.hours as i64;
    let mi = dt.minutes as i64;
    let s = dt.seconds as i64;

    let mut days: i64 = 0;
    for yy in 1970..y {
        days += if is_leap(yy) { 366 } else { 365 };
    }
    let month_days = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    for mm in 1..m {
        days += month_days[(mm - 1) as usize];
        if mm == 2 && is_leap(y) {
            days += 1;
        }
    }
    days += d - 1;
    days * 86_400 + h * 3_600 + mi * 60 + s
}

/// Returns the current monotonic time in nanoseconds since boot.
pub fn monotonic_nanos(ticks: usize) -> u128 {
    (ticks as u128) * 1_000_000
}

// ---------------------------------------------------------------------------
// Sub-tick monotonic clock (TSC interpolation of the tick clock)
// ---------------------------------------------------------------------------
//
// TICKS advances in whole milliseconds (CPU0's tick, tickless-accounted from
// the TSC), so the tick clock is a 1 ms staircase. The TSC itself counts at
// `tsc_khz` and is readable on every CPU. CPU0's tick therefore publishes an
// anchor pairing the whole-ms TSC boundary it advanced to with the new TICKS
// value, and readers interpolate between anchors. The anchor is a seqlock:
// one writer (CPU0's tick -- an interrupt gate, so it cannot nest), many
// readers (any CPU, any context).

static MONO_SEQ: AtomicU64 = AtomicU64::new(0);
static MONO_ANCHOR_TSC: AtomicU64 = AtomicU64::new(0);
static MONO_ANCHOR_NS: AtomicU64 = AtomicU64::new(0);

/// Publish `(tsc, ns)` as the new anchor. CPU0's tick only (single writer).
///
/// Monotonicity across rewrites: the tickless accounting advances
/// `LAST_TICK_TSC` by `elapsed_ms * tsc_khz` and TICKS by exactly
/// `elapsed_ms`, so consecutive anchors differ by `(d * khz, d * 1e6)` for
/// an integer d -- the same TSC->ns line. For any TSC x,
/// `ns + (x - tsc) * 1e6 / khz` is therefore identical before and after the
/// rewrite, so a reader that catches an old anchor still computes the true
/// value at x (no back-jump across ticks or CPUs).
fn publish_mono_anchor(tsc: u64, ns: u64) {
    let seq = MONO_SEQ.load(core::sync::atomic::Ordering::Relaxed);
    MONO_SEQ.store(seq.wrapping_add(1), core::sync::atomic::Ordering::Relaxed);
    core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
    MONO_ANCHOR_TSC.store(tsc, core::sync::atomic::Ordering::Relaxed);
    MONO_ANCHOR_NS.store(ns, core::sync::atomic::Ordering::Relaxed);
    core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
    MONO_SEQ.store(seq.wrapping_add(2), core::sync::atomic::Ordering::Release);
}

/// Seqlock read of the anchor; `None` before the first tick published one.
/// The TSC must be read *after* this returns (the anchor is always in the
/// past), which is what keeps the interpolation non-negative.
fn read_mono_anchor() -> Option<(u64, u64)> {
    loop {
        let s1 = MONO_SEQ.load(core::sync::atomic::Ordering::Acquire);
        if s1 == 0 {
            return None;
        }
        if s1 & 1 != 0 {
            core::hint::spin_loop();
            continue;
        }
        core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
        let tsc = MONO_ANCHOR_TSC.load(core::sync::atomic::Ordering::Relaxed);
        let ns = MONO_ANCHOR_NS.load(core::sync::atomic::Ordering::Relaxed);
        core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
        if MONO_SEQ.load(core::sync::atomic::Ordering::Relaxed) == s1 {
            return Some((tsc, ns));
        }
    }
}

/// Nanoseconds between two TSC values, using the calibrated TSC frequency.
#[inline]
fn tsc_delta_ns(now: u64, then: u64) -> u64 {
    let khz = crate::prof::tsc_khz().max(1) as u128;
    ((now.saturating_sub(then) as u128) * 1_000_000 / khz) as u64
}

/// Monotonic nanoseconds since boot with TSC resolution: the tick clock
/// interpolated between anchors (equal to `TICKS * 1e6` at an anchor, and
/// never smaller than it between anchors).
pub fn monotonic_nanos_precise() -> u64 {
    match read_mono_anchor() {
        Some((tsc, ns)) => ns.saturating_add(tsc_delta_ns(Current::cycles(), tsc)),
        None => monotonic_nanos(TICKS.load(core::sync::atomic::Ordering::Relaxed)) as u64,
    }
}

/// Wall-clock nanoseconds since the epoch with TSC resolution: the anchor's
/// tick value mapped through the realtime base (exactly `realtime_nanos`'s
/// formula) plus the same TSC interpolation.
pub fn realtime_nanos_precise() -> i64 {
    match read_mono_anchor() {
        Some((tsc, ns)) => {
            let base = BOOT_REALTIME_NS.load(core::sync::atomic::Ordering::Relaxed);
            let boot = BOOT_TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64;
            let anchor_ticks = ns / 1_000_000;
            let rt_at_anchor = base.saturating_add(
                anchor_ticks.saturating_sub(boot).saturating_mul(1_000_000) as i64,
            );
            rt_at_anchor.saturating_add(tsc_delta_ns(Current::cycles(), tsc) as i64)
        }
        None => realtime_nanos(),
    }
}

// ---------------------------------------------------------------------------
// CPU-time clocks (CLOCK_PROCESS_CPUTIME_ID / CLOCK_THREAD_CPUTIME_ID)
// ---------------------------------------------------------------------------
//
// Process CPU time is already accounted in `Process::utime`/`stime` (1 ms
// ticks charged by `sched::sched_account` from the tick; `stime` is never
// incremented, so kernel time is folded into `utime`). Thread CPU time is
// not stored on `Thread`, so this module keeps a fixed-size, allocation-free
// direct-mapped table (slot = tid & (N-1)) fed from each CPU's tick: the TSC
// delta since that CPU's previous sample is charged to the thread that ran
// across it. A live thread's slot is never overwritten, so its clock never
// runs backwards; a thread colliding with a live occupant reads 0 until the
// occupant is pruned. Slots are pruned from a THREAD_CPUTIME query (syscall
// context, never from the tick) against PROCESS_TABLE, keeping memory
// bounded without adding locks to the tick path.

const THREAD_CPU_SLOTS: usize = 1024;

#[derive(Clone, Copy)]
struct ThreadCpuSlot {
    tid: u64,
    ns: u64,
}

struct ThreadCpuTable {
    slots: [ThreadCpuSlot; THREAD_CPU_SLOTS],
}

static THREAD_CPU_TABLE: SpinLock<ThreadCpuTable> = SpinLock::named(
    "THREAD_CPU_TABLE",
    ThreadCpuTable { slots: [ThreadCpuSlot { tid: 0, ns: 0 }; THREAD_CPU_SLOTS] },
);

/// Earliest TICKS value at which the thread table may be pruned again.
static THREAD_CPU_PRUNE_AT: AtomicU64 = AtomicU64::new(4096);

/// Last (thread, TSC) sampled on each CPU: the next tick charges the TSC
/// delta to `CPU_ACCT_TID`.
static CPU_ACCT_TID: [AtomicU64; crate::smp::MAX_CPUS] =
    [const { AtomicU64::new(0) }; crate::smp::MAX_CPUS];
static CPU_ACCT_TSC: [AtomicU64; crate::smp::MAX_CPUS] =
    [const { AtomicU64::new(0) }; crate::smp::MAX_CPUS];

/// Tick hook (every CPU): charge the TSC elapsed since this CPU's previous
/// tick to the thread sampled then. `try_lock` only -- the tick must never
/// block on the table.
pub fn sample_thread_cpu(cpu: usize, tid: u64) {
    if cpu >= CPU_ACCT_TID.len() {
        return;
    }
    let now = Current::cycles();
    let prev_tsc = CPU_ACCT_TSC[cpu].swap(now, core::sync::atomic::Ordering::Relaxed);
    let prev_tid = CPU_ACCT_TID[cpu].swap(tid, core::sync::atomic::Ordering::Relaxed);
    if prev_tid == 0 || prev_tsc == 0 || now <= prev_tsc {
        return;
    }
    let ns = tsc_delta_ns(now, prev_tsc);
    if ns == 0 {
        return;
    }
    let idx = (prev_tid as usize) & (THREAD_CPU_SLOTS - 1);
    if let Some(mut t) = THREAD_CPU_TABLE.try_lock() {
        let slot = &mut t.slots[idx];
        if slot.tid == prev_tid {
            slot.ns = slot.ns.saturating_add(ns);
        } else if slot.tid == 0 {
            *slot = ThreadCpuSlot { tid: prev_tid, ns };
        }
    }
}

/// Clear table entries whose thread is gone. Runs at most once per 4096
/// ticks, only from a THREAD_CPUTIME query: PROCESS_TABLE and process locks
/// are taken in normal syscall context, never from the tick. Tids are
/// monotonic and never reused, so entries above the snapshot's maximum tid
/// (a thread created after the snapshot) are left alone, and `keep` (the
/// caller) is always retained.
fn prune_thread_cpu_if_due(keep: u64) {
    let now = TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64;
    if now < THREAD_CPU_PRUNE_AT.load(core::sync::atomic::Ordering::Relaxed) {
        return;
    }
    THREAD_CPU_PRUNE_AT.store(now.saturating_add(4096), core::sync::atomic::Ordering::Relaxed);
    let procs: alloc::vec::Vec<_> = {
        let table = crate::tasks::PROCESS_TABLE.lock();
        table.values().cloned().collect()
    };
    let mut live: alloc::vec::Vec<u64> = alloc::vec::Vec::with_capacity(procs.len());
    for p in procs {
        let g = p.lock();
        live.extend(g.threads.keys().copied());
    }
    live.push(keep);
    let max_tid = live.iter().copied().max().unwrap_or(0);
    let mut t = THREAD_CPU_TABLE.lock();
    for slot in t.slots.iter_mut() {
        if slot.tid != 0 && slot.tid <= max_tid && !live.contains(&slot.tid) {
            *slot = ThreadCpuSlot { tid: 0, ns: 0 };
        }
    }
}

/// `CLOCK_PROCESS_CPUTIME_ID`: this process's `utime + stime`, in ns.
pub fn process_cpu_nanos() -> u64 {
    crate::tasks::current_thread()
        .map(|t| {
            let proc = t.lock().process.clone();
            let p = proc.lock();
            p.utime.saturating_add(p.stime).saturating_mul(1_000_000)
        })
        .unwrap_or(0)
}

/// `CLOCK_THREAD_CPUTIME_ID`: this thread's sampled CPU time, in ns.
pub fn thread_cpu_nanos() -> u64 {
    let Some(t) = crate::tasks::current_thread() else { return 0 };
    let tid = t.lock().id;
    prune_thread_cpu_if_due(tid);
    let table = THREAD_CPU_TABLE.lock();
    let slot = &table.slots[(tid as usize) & (THREAD_CPU_SLOTS - 1)];
    if slot.tid == tid { slot.ns } else { 0 }
}

/// Busy-waits for `ms` milliseconds using a CPU spin loop.
pub fn busy_wait_ms(ms: u32) {
    for _ in 0..(ms as u64 * 5_000) {
        core::hint::spin_loop();
    }
}

/// Returns the current realtime (wall-clock) in nanoseconds since the epoch.
pub fn realtime_nanos() -> i64 {
    let base = BOOT_REALTIME_NS.load(core::sync::atomic::Ordering::Relaxed);
    let boot = BOOT_TICKS.load(core::sync::atomic::Ordering::Relaxed);
    let now = TICKS.load(core::sync::atomic::Ordering::Relaxed);
    let elapsed_ms = now.saturating_sub(boot) as i64;
    base.saturating_add(elapsed_ms.saturating_mul(1_000_000))
}

/// Sets the realtime (wall-clock) base so that `realtime_nanos()` returns
/// `ns` from now on (`clock_settime(CLOCK_REALTIME)` / `settimeofday`).
/// The monotonic tick epoch is untouched; only the RTC-derived base moves.
pub fn set_realtime_nanos(ns: i64) {
    let now = TICKS.load(core::sync::atomic::Ordering::Relaxed);
    let boot = BOOT_TICKS.load(core::sync::atomic::Ordering::Relaxed);
    let elapsed_ms = now.saturating_sub(boot) as i64;
    BOOT_REALTIME_NS.store(
        ns.saturating_sub(elapsed_ms.saturating_mul(1_000_000)),
        core::sync::atomic::Ordering::Relaxed,
    );
    // glibc reads CLOCK_REALTIME from the vDSO vvar page, which the per-tick
    // refresh would only pick up within 1 ms; force the refresh now so a
    // clock_gettime immediately after clock_settime sees the new base
    // (Linux updates timekeeping/vvar synchronously the same way).
    crate::vdso::tick_update();
}

/// Packs a `struct timespec` (16 bytes: tv_sec i64, tv_nsec i64) into `buf`.
pub fn pack_timespec(buf: &mut [u8], sec: i64, nsec: i64) {
    buf[0..8].copy_from_slice(&sec.to_ne_bytes());
    buf[8..16].copy_from_slice(&nsec.to_ne_bytes());
}

/// Packs a `struct timeval` (16 bytes: tv_sec i64, tv_usec i64) into `buf`.
pub fn pack_timeval(buf: &mut [u8], sec: i64, usec: i64) {
    buf[0..8].copy_from_slice(&sec.to_ne_bytes());
    buf[8..16].copy_from_slice(&usec.to_ne_bytes());
}

// ---------------------------------------------------------------------------
// POSIX per-process timers (`timer_create` .. `timer_delete`, syscalls 222-226)
// ---------------------------------------------------------------------------
//
// One flat registry for the whole machine, keyed by `(owner_pid, id)`. A timer
// belongs to a process, not a thread: expiry queues the signal on the process
// (`Process::pending` + `sigqueue`, exactly like `kill(2)`) and wakes every
// parked thread of that process so the next user-mode boundary delivers it.
// The registry is scanned from the CPU0 tick handler; timers whose owner has
// left `PROCESS_TABLE` are pruned on scan, so a dead process cannot leave an
// armed timer behind firing at nothing.

/// Sentinel in [`PosixTimer::next_tick`] meaning "disarmed". Real tick values
/// are monotonic and far below `u64::MAX`.
pub const TIMER_DISARMED: u64 = u64::MAX;

/// `SIGEV_NONE`: expire (and count overruns) without delivering a signal.
pub const SIGEV_NONE: i32 = 1;

#[derive(Clone, Copy)]
pub struct PosixTimer {
    /// Timer id, unique within `owner_pid` (0 on the first create).
    pub id: i32,
    pub owner_pid: u64,
    pub clockid: i32,
    /// `sigevent.sigev_notify` (SIGEV_SIGNAL = 0, SIGEV_NONE = 1, ...).
    pub notify: i32,
    pub signo: i32,
    /// `sigevent.sigev_value` (`sival_ptr` / `sival_int`), delivered in siginfo.
    pub value: u64,
    /// `it_interval` in nanoseconds; 0 = one-shot.
    pub interval_ns: u64,
    /// Absolute `TICKS` value at which the timer next expires.
    pub next_tick: u64,
    /// Expiries since the last delivery (Linux `timer_getoverrun`).
    pub overrun: u32,
}

pub static POSIX_TIMERS: SpinLock<alloc::vec::Vec<PosixTimer>> =
    SpinLock::named("POSIX_TIMERS", alloc::vec::Vec::new());

fn now_ticks() -> u64 {
    TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64
}

fn ns_to_ticks_ceil(ns: u64) -> u64 {
    ns.saturating_add(999_999) / 1_000_000
}

/// The clock a timer was created against, in the same nanoseconds domain as
/// `clock_now_ns` (used only for `TIMER_ABSTIME`).
fn clock_now_ns(clockid: i32) -> u64 {
    match clockid {
        0 | 5 => {
            // CLOCK_REALTIME{,_COARSE}: wall-clock nanoseconds since the epoch.
            let ns = realtime_nanos();
            if ns <= 0 { 0 } else { ns as u64 }
        }
        // Everything else this kernel accepts (MONOTONIC, MONOTONIC_RAW,
        // MONOTONIC_COARSE, BOOTTIME) shares the tick clock.
        _ => monotonic_nanos(now_ticks() as usize) as u64,
    }
}

fn remaining_ns(t: &PosixTimer, now: u64) -> u64 {
    if t.next_tick == TIMER_DISARMED || t.next_tick <= now {
        0
    } else {
        (t.next_tick - now).saturating_mul(1_000_000)
    }
}

/// Allocate a timer id for `pid` and install a disarmed timer.
pub fn posix_timer_create(pid: u64, clockid: i32, notify: i32, signo: i32, value: u64) -> i32 {
    let mut timers = POSIX_TIMERS.lock();
    let mut id = 0i32;
    for t in timers.iter() {
        if t.owner_pid == pid && t.id >= id {
            id = t.id.saturating_add(1);
        }
    }
    timers.push(PosixTimer {
        id,
        owner_pid: pid,
        clockid,
        notify,
        signo,
        value,
        interval_ns: 0,
        next_tick: TIMER_DISARMED,
        overrun: 0,
    });
    id
}

/// Arm (or disarm, when `value_ns == 0`) a timer. Returns the previous
/// `(remaining_ns, interval_ns)`, or `None` when no such timer exists.
pub fn posix_timer_arm(
    pid: u64,
    id: i32,
    absolute: bool,
    value_ns: u64,
    interval_ns: u64,
) -> Option<(u64, u64)> {
    let now = now_ticks();
    let mut timers = POSIX_TIMERS.lock();
    let t = timers
        .iter_mut()
        .find(|t| t.owner_pid == pid && t.id == id)?;
    let old = (remaining_ns(t, now), t.interval_ns);
    if value_ns == 0 {
        t.next_tick = TIMER_DISARMED;
        t.overrun = 0;
    } else {
        let delta_ns = if absolute {
            // An absolute time in the past expires now, not 2^64 ticks later.
            value_ns.saturating_sub(clock_now_ns(t.clockid))
        } else {
            value_ns
        };
        t.next_tick = now.saturating_add(ns_to_ticks_ceil(delta_ns));
        t.overrun = 0;
    }
    t.interval_ns = interval_ns;
    Some(old)
}

/// Current `(remaining_ns, interval_ns)` of a timer.
pub fn posix_timer_get(pid: u64, id: i32) -> Option<(u64, u64)> {
    let now = now_ticks();
    let timers = POSIX_TIMERS.lock();
    timers
        .iter()
        .find(|t| t.owner_pid == pid && t.id == id)
        .map(|t| (remaining_ns(t, now), t.interval_ns))
}

pub fn posix_timer_getoverrun(pid: u64, id: i32) -> Option<u32> {
    let timers = POSIX_TIMERS.lock();
    timers
        .iter()
        .find(|t| t.owner_pid == pid && t.id == id)
        .map(|t| t.overrun)
}

pub fn posix_timer_delete(pid: u64, id: i32) -> bool {
    let mut timers = POSIX_TIMERS.lock();
    match timers.iter().position(|t| t.owner_pid == pid && t.id == id) {
        Some(pos) => {
            timers.remove(pos);
            true
        }
        None => false,
    }
}

/// Deliver a timer signal to `pid`. Returns false when the process is gone, so
/// the caller can prune the timer that produced it.
fn deliver_timer_signal(pid: u64, signo: i32, value: u64) -> bool {
    let proc = crate::tasks::PROCESS_TABLE.lock().get(&pid).cloned();
    let proc = match proc {
        Some(p) => p,
        None => return false,
    };
    let info = crate::tasks::SigInfo {
        signo,
        code: crate::tasks::SI_TIMER,
        pid: 0,
        value: value as i64,
    };
    {
        let mut p = proc.lock();
        if p.status == crate::tasks::ProcessStatus::Zombie {
            return true;
        }
        p.pending |= 1u64 << (signo - 1);
        p.sigqueue.push_back(info);
    }
    // signalfd: deposit a copy into every matching signalfd of the target
    // (e.g. timer_create(SIGEV_SIGNAL) with the signal blocked). No locks
    // held; the deposit snapshots the fd table under the process lock
    // alone and wakes pipe waiters lock-free (AGENTS.md §1).
    crate::tasks::signalfd_deposit(&proc, &info);
    // The signal is only delivered at a user-mode boundary, so a thread parked
    // in nanosleep/read/pause must be made runnable or it would never see it.
    // Called with every lock released: this takes SCHEDULER then wait-queues.
    crate::tasks::wake_blocked_for_pid(pid);
    true
}

/// Expire every POSIX timer due at tick `now` and queue its signal.
///
/// Called once per tick from CPU0 (`timer_rust_handler`), after
/// `wake_expired_waiters`, with no locks held.
pub fn expire_posix_timers(now: u64) {
    let mut due: alloc::vec::Vec<(u64, i32, u64)> = alloc::vec::Vec::new();
    {
        let Some(mut timers) = POSIX_TIMERS.try_lock() else { return };
        for t in timers.iter_mut() {
            if t.next_tick == TIMER_DISARMED || t.next_tick > now {
                continue;
            }
            let mut expiries: u32 = 0;
            if t.interval_ns == 0 {
                expiries = 1;
                t.next_tick = TIMER_DISARMED;
            } else {
                let interval = ns_to_ticks_ceil(t.interval_ns).max(1);
                while t.next_tick != TIMER_DISARMED && t.next_tick <= now {
                    expiries = expiries.saturating_add(1);
                    t.next_tick = t.next_tick.saturating_add(interval);
                }
            }
            // expiries - 1 extra firings were coalesced into this delivery.
            t.overrun = expiries.saturating_sub(1);
            if t.notify != SIGEV_NONE {
                due.push((t.owner_pid, t.signo, t.value));
            }
        }
    }
    for (pid, signo, value) in due {
        if !deliver_timer_signal(pid, signo, value) {
            // Owner is gone: drop every timer it owned instead of leaving an
            // armed timer to fire at nothing forever.
            if let Some(mut timers) = POSIX_TIMERS.try_lock() { timers.retain(|t| t.owner_pid != pid); }
        }
    }
}

// arch-seam: x86_64 naked interrupt entry stubs (AGENTS.md §4 frame layout).
pub use crate::arch::x86_64::cpu::{timer_interrupt_handler, yield_interrupt_handler};



#[unsafe(no_mangle)]
/// Software-yield entry (`int 0x81`): does NOT tick or EOI. It funnels into
/// `timer_tick_on_core`, which may switch this CPU to another thread.
///
/// Boundedness contract (see artifacts/coherence-audit/YIELD-WEDGE-RCA.md):
/// the handler must either return to the interrupted thread or hand the CPU
/// to a frame the timer can preempt again. Callers that yield with IF=0
/// (`tasks/mm_lock.rs`, holding cli locks) rely on it; the dispatch-side
/// enforcement lives in `smp::timer_tick_on_core_inner`.
pub extern "C" fn yield_rust_handler(current_stack_ptr: u64) -> u64 {
    crate::interrupts::note_vector(crate::smp::current_cpu_id() as usize, 0x81);
    // Dedicated software yield: does NOT increment TICKS or send APIC EOI
    let r = crate::smp::timer_tick_on_core(current_stack_ptr);
    verify_locks_clear("yield");
    r
}

/// TEMP-DIAG (tick-death hunt): rdtsc of each CPU's last timer-handler
/// entry. AP ticks watch CPU0's heartbeat; CPU0 runs the global TICKS
/// advance and every deadline expiry (expire_timers is CPU0-only), so a
/// silent CPU0 freezes all timed waits system-wide while APs keep
/// ticking. The probe_run29 freeze had exactly that shape: TICKS stuck
/// at ~82s for the rest of the run, sleeps with deadlines 82075-83001
/// never woken, --timeout never firing, no 6th idle dump. Delete after
/// the hunt.
#[cfg(feature = "diag")]
pub static TICK_HEARTBEAT_TSC: [core::sync::atomic::AtomicU64; crate::smp::MAX_CPUS] =
    [const { core::sync::atomic::AtomicU64::new(0) }; crate::smp::MAX_CPUS];

/// TEMP-DIAG (tick-death hunt): one-shot dump of the wedge state when
/// CPU0's tick heartbeat goes silent for >250 ms. Runs on an AP tick
/// (pre-EOI): try_lock/atomics only, no allocation. Rate-limited to
/// one print per second of continued silence. Delete after the hunt.
#[cfg(feature = "diag")]
fn tick_watch_cpu0(tick_start: u64) {
    use core::sync::atomic::Ordering::Relaxed;
    let khz = crate::prof::tsc_khz().max(1);
    let silent_ms = tick_start
        .saturating_sub(TICK_HEARTBEAT_TSC[0].load(Relaxed))
        / khz;
    if silent_ms < 250 {
        return;
    }
    static LAST_WARN: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
    if tick_start.saturating_sub(LAST_WARN.load(Relaxed)) < khz * 1000 {
        return;
    }
    LAST_WARN.store(tick_start, Relaxed);
    let ticks = TICKS.load(Relaxed);
    if ticks == 0 {
        return; // boot: CPU0 not ticking yet, timer not started
    }
    let (c0_armed, c0_slice_end) = crate::smp::cpu_state_timer_diag(0);
    let fr = &crate::memory::FRAME_ALLOCATOR;
    crate::dprintln!(
        "[tick-watch0] CPU0 silent for {}ms TICKS={} timer_armed={:#x} slice_end={:#x} FRAME_locked={} holder_cpu={} holder_tid={} holder_line={} holder_rsp={:#x}",
        silent_ms,
        ticks,
        c0_armed,
        c0_slice_end,
        fr.is_locked(),
        fr.holder_cpu(),
        fr.holder_tid(),
        fr.holder_line(),
        fr.holder_rsp()
    );
    {
        let wait_on = crate::sync::spinlock::SPIN_WAIT_ON[0].load(Relaxed);
        let wait_name = crate::sync::spinlock::spin_wait_name(0);
        let hc = crate::sync::spinlock::SPIN_HOLDER_CPU[0].load(Relaxed);
        let ht = crate::sync::spinlock::SPIN_HOLDER_TID[0].load(Relaxed);
        let hr = crate::sync::spinlock::SPIN_HOLDER_RIP[0].load(Relaxed);
        let hl = crate::sync::spinlock::SPIN_HOLDER_LINE[0].load(Relaxed);
        crate::dprintln!(
            "[tick-watch0] cpu0 wait_on={:#x} ({}) holder_cpu={} holder_tid={} holder_rip={:#x} holder_line={}",
            wait_on, wait_name, hc, ht, hr, hl
        );
    }
    // CPU0's current thread: who it is, and the kernel-text return
    // chain near its saved frame (wedge point witness).
    if let Some(slot) = crate::smp::CPUS[0].try_lock() {
        let cur = slot.as_ref().and_then(|c| c.current.clone());
        drop(slot);
        if let Some(t) = cur {
            // SAFETY: diag raw reads of a live Thread via data_ptr
            // (diag_scan_lost_threads precedent).
            let g = unsafe { &*t.data_ptr() };
            let (kt0, kt1) = crate::tasks::ktext_bounds();
            crate::dprintln!(
                "[tick-watch0] cpu0 current tid={} last_syscall={} stack_ptr={:#x} ktop={:#x}",
                g.id,
                g.last_syscall_nr,
                g.stack_ptr,
                g.kernel_stack_top
            );
            // Bounded kernel-text scan of the saved frame upward:
            // the deepest in-text words are the wedge's return chain.
            // Reads stay strictly inside [sp, kernel_stack_top) after
            // range-validating sp against the whole stack allocation,
            // so a corrupted stack_ptr cannot fault in tick context.
            let sp = g.stack_ptr;
            let total =
                (crate::tasks::KERNEL_STACK_SIZE + crate::tasks::STACK_GUARD_SLACK) as u64;
            let base = g.kernel_stack_top.saturating_sub(total);
            if sp >= base && sp & 7 == 0 && sp < g.kernel_stack_top {
                let words = ((g.kernel_stack_top - sp) / 8).min(48) as usize;
                let mut shown = 0;
                // SAFETY: `sp` is validated within the live stack
                // allocation; every read is inside it.
                unsafe {
                    for i in 0..words {
                        let w = core::ptr::read_volatile((sp + i as u64 * 8) as *const u64);
                        if w >= kt0 && w < kt1 {
                            crate::dprintln!("  [tick-watch0] stk+{:#x} = {:#x}", i * 8, w);
                            shown += 1;
                            if shown >= 12 {
                                break;
                            }
                        }
                    }
                }
                if shown == 0 {
                    crate::dprintln!("  [tick-watch0] no kernel-text words in saved frame");
                }
            }
        } else {
            crate::dprintln!("[tick-watch0] cpu0 current=None (idle)");
        }
    } else {
        crate::dprintln!("[tick-watch0] CPUS[0] try_lock failed (slot held)");
        // CPU0 holds its CPUS slot: inspect its current thread lock-free
        // (current_data atomic) and scan its kernel stack for text words
        // (the spin/block site's return chain).
        let raw = crate::smp::cpu_state_current_data(0);
        if raw != 0 {
            // SAFETY: diag read of the live current Arc pointer; CPU0
            // cannot switch while it is wedged holding its slot.
            let a = unsafe { alloc::sync::Arc::from_raw(raw as *const crate::sync::spinlock::SpinLock<crate::tasks::Thread>) };
            // SAFETY: as above: live handle data_ptr.
            let g = unsafe { &*a.data_ptr() };
            crate::dprintln!(
                "[tick-watch0] cpu0 raw-current tid={} last_syscall={} stack_ptr={:#x} ktop={:#x} running_cpu={}",
                g.id, g.last_syscall_nr, g.stack_ptr, g.kernel_stack_top, g.running_cpu.load(Relaxed)
            );
            let ktop = g.kernel_stack_top;
            let total = (crate::tasks::KERNEL_STACK_SIZE + crate::tasks::STACK_GUARD_SLACK) as u64;
            let base = ktop.saturating_sub(total);
            let (kt0, kt1) = crate::tasks::ktext_bounds();
            if ktop > 0 && base >= 0xffff_8000_0000_0000 {
                let lo = (ktop.saturating_sub(8192)).max(base);
                let mut shown = 0;
                let mut addr = ktop;
                // Scan down from stack top, print words in kernel text
                // (lowest = deeper frames). Cap 24 words.
                let mut out: [(u64, u64); 24] = [(0, 0); 24];
                while addr > lo && shown < 24 {
                    addr -= 8;
                    // SAFETY: within the thread's live kernel stack.
                    let w = unsafe { core::ptr::read_volatile(addr as *const u64) };
                    if w >= kt0 && w < kt1 {
                        out[shown] = (addr, w);
                        shown += 1;
                    }
                }
                crate::dprintln!("[tick-watch0] cpu0 stack text words (ktop-{:#x}..ktop): {}", ktop - lo, shown);
                let mut i = shown;
                while i > 0 {
                    i -= 1;
                    crate::dprintln!("  [tick-watch0] sp-{:#x} = {:#x}", ktop - out[i].0, out[i].1);
                }
            }
            core::mem::forget(a);
        } else {
            crate::dprintln!("[tick-watch0] cpu0 current_data null");
        }
    }
}

/// TEMP-DIAG (CPU wedge hunt): generalized per-CPU heartbeat watchdog.
/// Called from any CPU tick; dumps lock-wait + current thread for every
/// peer CPU whose timer heartbeat is silent >250 ms.
#[cfg(feature = "diag")]
fn tick_watch_cpus(tick_start: u64, me: usize) {
    use core::sync::atomic::Ordering::Relaxed;
    static LAST_WARN: [core::sync::atomic::AtomicU64; crate::smp::MAX_CPUS] =
        [const { core::sync::atomic::AtomicU64::new(0) }; crate::smp::MAX_CPUS];
    let khz = crate::prof::tsc_khz().max(1);
    let n = crate::smp::CPU_COUNT.load(Relaxed).min(crate::smp::MAX_CPUS);
    let ticks = TICKS.load(Relaxed);
    if ticks == 0 {
        return;
    }
    for cpu in 0..n {
        if cpu == me {
            continue;
        }
        let silent_ms = tick_start
            .saturating_sub(TICK_HEARTBEAT_TSC[cpu].load(Relaxed))
            / khz;
        if silent_ms < 250 {
            continue;
        }
        if tick_start.saturating_sub(LAST_WARN[cpu].load(Relaxed)) < khz * 1000 {
            continue;
        }
        LAST_WARN[cpu].store(tick_start, Relaxed);
        let wait_on = crate::sync::spinlock::SPIN_WAIT_ON[cpu].load(Relaxed);
        let wait_name = crate::sync::spinlock::spin_wait_name(cpu);
        let hc = crate::sync::spinlock::SPIN_HOLDER_CPU[cpu].load(Relaxed);
        let ht = crate::sync::spinlock::SPIN_HOLDER_TID[cpu].load(Relaxed);
        let hr = crate::sync::spinlock::SPIN_HOLDER_RIP[cpu].load(Relaxed);
        let hl = crate::sync::spinlock::SPIN_HOLDER_LINE[cpu].load(Relaxed);
        let (armed, slice_end) = crate::smp::cpu_state_timer_diag(cpu);
        crate::dprintln!(
            "[tick-watch] cpu{} silent for {}ms TICKS={} timer_armed={:#x} slice_end={:#x} wait_on={:#x} ({}) holder_cpu={} holder_tid={} holder_rip={:#x} holder_line={}",
            cpu, silent_ms, ticks, armed, slice_end, wait_on, wait_name, hc, ht, hr, hl
        );
        let raw = crate::smp::cpu_state_current_data(cpu);
        if raw != 0 {
            // SAFETY: diag read of the live current Arc pointer (see tick_watch_cpu0).
            let a = unsafe { alloc::sync::Arc::from_raw(raw as *const crate::sync::spinlock::SpinLock<crate::tasks::Thread>) };
            // SAFETY: live handle data_ptr.
            let g = unsafe { &*a.data_ptr() };
            crate::dprintln!(
                "  [tick-watch] cpu{} tid={} last_syscall={} stack_ptr={:#x} ktop={:#x} running_cpu={}",
                cpu, g.id, g.last_syscall_nr, g.stack_ptr, g.kernel_stack_top, g.running_cpu.load(Relaxed)
            );
            let ktop = g.kernel_stack_top;
            let total = (crate::tasks::KERNEL_STACK_SIZE + crate::tasks::STACK_GUARD_SLACK) as u64;
            let base = ktop.saturating_sub(total);
            let (kt0, kt1) = crate::tasks::ktext_bounds();
            if ktop > 0 && base >= 0xffff_8000_0000_0000 {
                let lo = (ktop.saturating_sub(8192)).max(base);
                let mut shown = 0;
                let mut addr = ktop;
                let mut out: [(u64, u64); 24] = [(0, 0); 24];
                while addr > lo && shown < 24 {
                    addr -= 8;
                    // SAFETY: within the thread's live kernel stack.
                    let w = unsafe { core::ptr::read_volatile(addr as *const u64) };
                    if w >= kt0 && w < kt1 {
                        out[shown] = (addr, w);
                        shown += 1;
                    }
                }
                let mut i = shown;
                while i > 0 {
                    i -= 1;
                    crate::dprintln!("  [tick-watch] cpu{} sp-{:#x} = {:#x}", cpu, ktop - out[i].0, out[i].1);
                }
            }
            core::mem::forget(a);
        } else {
            crate::dprintln!("  [tick-watch] cpu{} current_data null", cpu);
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn timer_rust_handler(current_stack_ptr: u64) -> u64 {
    crate::interrupts::note_vector(crate::smp::current_cpu_id() as usize, 0x20);
    let tick_start = Current::cycles();
    #[cfg(feature = "diag")]
    TICK_HEARTBEAT_TSC[crate::smp::current_cpu_id() as usize % crate::smp::MAX_CPUS]
        .store(tick_start, core::sync::atomic::Ordering::Relaxed);
    // TEMP-DIAG (tick-death hunt): AP ticks are the only reliable
    // witness once CPU0 wedges (its own tick is what died).
    #[cfg(feature = "diag")]
    {
        tick_watch_cpus(tick_start, crate::smp::current_cpu_id() as usize);
    }
    // This CPU's LAPIC deadline just fired: disarm the rearm guard.
    crate::smp::with_cpu_state(|st| st.timer_armed_tsc = 0);
    #[cfg(feature = "prof")]
    if crate::smp::current_cpu_id() != 0 {
        use core::sync::atomic::{AtomicU64, Ordering::Relaxed};
        static AP_TICK_COUNT: AtomicU64 = AtomicU64::new(0);
        static PREV_TICKS: AtomicUsize = AtomicUsize::new(usize::MAX);
        let c = AP_TICK_COUNT.fetch_add(1, Relaxed) + 1;
        if c % 4096 == 0 {
            let t = TICKS.load(Relaxed);
            let prev = PREV_TICKS.swap(t, Relaxed);
            if t == prev {
                crate::dprintln!("[tick-watch] CPU0 TICKS stale at {} after {} AP ticks", t, c);
            }
        }
    }
    if crate::smp::current_cpu_id() == 0 {
        // Tickless jump accounting: advance TICKS by whole elapsed ms
        // since the last accounted boundary (remainder carries over),
        // so stretched timer periods keep TICKS == real milliseconds
        // and every TICKS-based deadline stays accurate.
        {
            let khz = crate::prof::tsc_khz().max(1);
            let last = LAST_TICK_TSC.load(core::sync::atomic::Ordering::Relaxed);
            if last == 0 {
                LAST_TICK_TSC.store(tick_start, core::sync::atomic::Ordering::Relaxed);
                TICKS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            } else {
                let elapsed_ms = tick_start.wrapping_sub(last) / khz;
                if elapsed_ms > 0 {
                    LAST_TICK_TSC.store(
                        last + elapsed_ms * khz,
                        core::sync::atomic::Ordering::Relaxed,
                    );
                    TICKS.fetch_add(elapsed_ms as usize, core::sync::atomic::Ordering::Relaxed);
                }
            }
        }
        // Sub-tick monotonic anchor: LAST_TICK_TSC is the whole-ms TSC
        // boundary TICKS was just advanced to, so every rewrite lies on the
        // same TSC->ns line (see publish_mono_anchor).
        publish_mono_anchor(
            LAST_TICK_TSC.load(core::sync::atomic::Ordering::Relaxed),
            TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64 * 1_000_000,
        );
        crate::vdso::tick_update();
        // Ferrite wheel expiry (pop due under one short lock, wake
        // lock-free). Queue-scan expiry remains as idle-service
        // safety net (wake_expired_waiters in smp.rs idle loop).
        expire_timers(TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64);
        // Timed-wait expiry (wake_expired_waiters), POSIX timer
        // expiry and GPU fence reaping moved to idle service
        // (smp.rs): blocking locks pre-EOI here wedged the CPU0 tick
        // (SCHEDULER -> queue -> thread.lock cycles vs park arms),
        // freezing TICKS and every timed wakeup. Tick keeps only
        // try_lock housekeeping (vdso) + port IO (pcspeaker).
        // NOTE (GOAL-2 resume): tick-periodic dump stays #[cfg(prof)].
        // Un-gating it was tried: tick-context dump allocations can
        // spin on FRAME_ALLOCATOR while interrupting its holder
        // (Chromium RAWSPIN panic in exec teardown). The smp.rs idle
        // gate is the forced dump -- it fired in every stage-1/stage-2
        // hang (FF 11x, Chromium 4x, both gates here).
        #[cfg(feature = "prof")]
        {
            static LAST_TDUMP: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
            let now_t = TICKS.load(core::sync::atomic::Ordering::Relaxed);
            let last = LAST_TDUMP.load(core::sync::atomic::Ordering::Relaxed);
            if now_t >= last + 16384 {
                LAST_TDUMP.store(now_t, core::sync::atomic::Ordering::Relaxed);
                crate::tasks::dump_thread_states("tick-periodic");
            }
        }
        crate::drivers::audio::pcspeaker::timer_tick();
        // (periodic_flush moved to idle-loop service: tick handler
        // must never block pre-EOI on drm locks.)
        // ponytail: diagnostic stats, only compiled with dsp_verbose.
        #[cfg(feature = "dsp_verbose")]
        if TICKS.load(core::sync::atomic::Ordering::Relaxed) % 8000 == 0 {
            use core::sync::atomic::Ordering::Relaxed;
            let pushed = crate::drivers::keyboard::INPUT_PUSHED.load(Relaxed);
            let dropped = crate::drivers::keyboard::INPUT_DROPPED.load(Relaxed);
            let consumed = crate::drivers::keyboard::INPUT_CONSUMED.load(Relaxed);
            let ps2k = crate::drivers::keyboard::PS2K_IRQ.load(Relaxed);
            let mirq = crate::drivers::ps2_mouse::IRQ_COUNT.load(Relaxed);
            let mpkt = crate::drivers::ps2_mouse::PACKET_COUNT.load(Relaxed);
            let mut snap = [(usize::MAX, 0usize, 0usize); 8];
            let mut nn = 0usize;
            {
                let map = crate::drivers::keyboard::INPUT_DEV.lock();
                for (dev, d) in map.iter() {
                    if nn >= snap.len() {
                        break;
                    }
                    snap[nn] = (*dev, d.readers.values().map(|q| q.len()).sum::<usize>(), d.readers.len());
                    nn += 1;
                }
            }
            crate::dprintln!("[input-stats] pushed={} dropped={} consumed={} nodes={} ps2k={} ps2m={}/{}", pushed, dropped, consumed, nn, ps2k, mirq, mpkt);
            for (dev, d, r) in snap.iter().take(nn) {
                crate::dprintln!("[input-ev{dev}] depth={d} readers={r}");
            }
            // ponytail: periodic thread snapshot every other report.
            static N: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
            let n = N.fetch_add(1, Relaxed);
            if n % 2 == 0 {
                crate::tasks::dump_thread_states("periodic");
            }
            // ponytail: stall detector.
            static STALL: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);
            static STALL_PUSHED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
            static STALL_CONSUMED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
            let backlog: u64 = snap.iter().take(nn).map(|(_, d, _)| *d as u64).sum();
            let advancing = pushed > STALL_PUSHED.load(Relaxed);
            STALL_PUSHED.store(pushed, Relaxed);
            match STALL.load(Relaxed) {
                0 if advancing && consumed == STALL_CONSUMED.load(Relaxed) && backlog > 0 => {
                    STALL.store(1, Relaxed);
                    STALL_CONSUMED.store(consumed, Relaxed);
                }
                1 if !advancing || consumed != STALL_CONSUMED.load(Relaxed) => {
                    STALL.store(0, Relaxed);
                    STALL_CONSUMED.store(consumed, Relaxed);
                }
                1 => {
                    STALL.store(2, Relaxed);
                    STALL_CONSUMED.store(consumed, Relaxed);
                    crate::dprintln!(
                        "[stall] consumer frozen: pushed={} consumed={} backlog={} dumping threads",
                        pushed, consumed, backlog
                    );
                    crate::tasks::dump_thread_states("input consumer stalled");
                }
                _ => {}
            }
        }
    }
    // (xhci poll moved to idle-loop service: tick handler must
    // never block pre-EOI on the XHCI lock.)
    Current::irq_eoi(crate::interrupts::TIMER_INTERRUPT_ID);
    // APs rearm to the current slice end (<=4ms) instead of the 1ms
    // heartbeat — preemption still lands at slice expiry via the tick
    // handler; CPU0 keeps 1ms for vdso/net/wake_expired cadence.
    let period_us = {
        let cpu = crate::smp::current_cpu_id();
        if cpu == 0 {
            // Tickless-lite: stretch the heartbeat toward the next wait
            // deadline (refreshed by wake_expired_waiters in idle service);
            // housekeeping cadence is preserved whenever a deadline is
            // near, and vdso/net now tolerate <=4ms cadence (vdso is
            // TSC-based; RX is IRQ-driven with tick poll as fallback).
            let nd = GLOBAL_NEXT_TICKS.load(core::sync::atomic::Ordering::Relaxed);
            let now_ticks = TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64;
            let wheel_us = if nd == u64::MAX || nd <= now_ticks {
                // arch-seam: no Arch equivalent for baseline LAPIC period in microseconds.
                crate::arch::x86_64::apic::lapic_period_us()
            } else {
                (((nd - now_ticks) * 1000) as u32).clamp(50, 4000)
            };
            // Slice-end arming (MIN_RUN gate expiry): fire no later
            // than the armed slice end either; APs rearm to slice_end
            // alone (branch below).
            let slice_end = crate::smp::with_cpu_state_ref(|st| st.slice_end_tsc);
            // SAFETY: _rdtsc is a bare register read.
            let now_tsc = Current::cycles();
            if slice_end == 0 || slice_end <= now_tsc {
                wheel_us
            } else {
                let khz = crate::prof::tsc_khz().max(1);
                let rem_us = ((slice_end - now_tsc) * 1000 / khz) as u32;
                wheel_us.min(rem_us.clamp(50, 4000))
            }
        } else {
            let slice_end = crate::smp::with_cpu_state_ref(|st| st.slice_end_tsc);
            // SAFETY: _rdtsc is a bare register read.
            let now_tsc = Current::cycles();
            if slice_end == 0 || slice_end <= now_tsc {
                // arch-seam: no Arch equivalent for baseline LAPIC period in microseconds.
                crate::arch::x86_64::apic::lapic_period_us()
            } else {
                let khz = crate::prof::tsc_khz().max(1);
                let rem_us = ((slice_end - now_tsc) * 1000 / khz) as u64;
                (rem_us as u32).clamp(50, 4000)
            }
        }
    };
    // arch-seam: AGENTS.md §3 EOI -> rearm -> timer_tick_on_core sequence; takes period_us directly.
    crate::arch::x86_64::apic::lapic_timer_rearm(period_us);
    // cgroup v2 cpu.stat accounting: 1 tick = 1ms of runtime charged
    // to the running thread's cgroup (subtree sums computed at read).
    // try_lock deferral (FF SAME-CPU REENTRY at this site): the
    // interrupted syscall frame may hold this Thread/proc lock on
    // this CPU across a slab/copy section; cgroup tick accounting
    // is deferrable by a tick, a blocking lock here self-deadlocks.
    if let Some(t) = crate::tasks::current_thread() {
        if let Some(g) = t.try_lock() {
            let proc = g.process.clone();
            let tid = g.id;
            drop(g);
            // Per-thread CPU-time sample (CLOCK_THREAD_CPUTIME_ID): the TSC
            // delta since this CPU's previous tick is charged to the thread
            // that ran across it (try_lock only).
            sample_thread_cpu(crate::smp::current_cpu_id() as usize, tid);
            if let Some(p) = proc.try_lock() {
                let cg = p.cgroup.clone();
                drop(p);
                crate::fs::cgroup::account_tick(&cg);
            }
        }
    }
    crate::net::poll();
    let r = crate::smp::timer_tick_on_core(current_stack_ptr);
    verify_locks_clear("timer");
    // ponytail: TEMP-DIAG tick-cost census, only with dsp_verbose.
    #[cfg(feature = "dsp_verbose")]
    {
        let dt = Current::cycles().saturating_sub(tick_start);
        TICK_NS_SUM.fetch_add(dt, core::sync::atomic::Ordering::Relaxed);
        TICK_COUNT.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        let mut max = TICK_MAX.load(core::sync::atomic::Ordering::Relaxed);
        while dt > max {
            match TICK_MAX.compare_exchange_weak(
                max,
                dt,
                core::sync::atomic::Ordering::Relaxed,
                core::sync::atomic::Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(v) => max = v,
            }
        }
    }
    r
}

#[unsafe(no_mangle)]
fn verify_locks_clear(which: &str) {
    crate::smp::assert_no_cpus_leak(which);
}
