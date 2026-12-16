use core::{arch::naked_asm, sync::atomic::{AtomicI64, AtomicUsize}};

use crate::arch::sync::spinlock::SpinLock;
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
        let slice_end = crate::smp::with_cpu_state(|st| st.slice_end_tsc);
        // SAFETY: _rdtsc is a bare register read.
        let now_tsc = unsafe { core::arch::x86_64::_rdtsc() };
        let period_us = if slice_end > now_tsc {
            let khz = crate::prof::tsc_khz().max(1);
            let rem_us = ((slice_end - now_tsc) * 1000 / khz).clamp(50, 4000);
            delta_us.min(rem_us)
        } else {
            delta_us
        };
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
    let now_tsc = unsafe { core::arch::x86_64::_rdtsc() };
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

#[unsafe(naked)]
pub extern "C" fn timer_interrupt_handler() {
    naked_asm!(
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
        "jz 2f",
        "swapgs",
        "2:",
        "iretq",
    );
}

#[unsafe(naked)]
pub extern "C" fn yield_interrupt_handler() {
    naked_asm!(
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
        "test qword ptr [rsp + 8], 3",
        "jz 2f",
        "swapgs",
        "2:",
        "iretq",
    );
}



#[unsafe(no_mangle)]
pub extern "C" fn yield_rust_handler(current_stack_ptr: u64) -> u64 {
    // Dedicated software yield: does NOT increment TICKS or send APIC EOI
    let r = crate::smp::timer_tick_on_core(current_stack_ptr);
    verify_locks_clear("yield");
    r
}

#[unsafe(no_mangle)]
pub extern "C" fn timer_rust_handler(current_stack_ptr: u64) -> u64 {
    let tick_start = unsafe { core::arch::x86_64::_rdtsc() };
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
            let krep = crate::drivers::usb::xhci::KBD_REPORT_COUNT.load(Relaxed);
            let kdrop = crate::drivers::usb::xhci::KBD_REPORT_DROP.load(Relaxed);
            let mirq = crate::drivers::ps2_mouse::IRQ_COUNT.load(Relaxed);
            let mpkt = crate::drivers::ps2_mouse::PACKET_COUNT.load(Relaxed);
            let mrep = crate::drivers::usb::xhci::MOUSE_REPORT_COUNT.load(Relaxed);
            let trep = crate::drivers::usb::xhci::TABLET_REPORT_COUNT.load(Relaxed);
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
            crate::dprintln!("[input-stats] pushed={} dropped={} consumed={} nodes={} ps2k={} kbdrep={}/{} ps2m={}/{} mrep={} trep={}", pushed, dropped, consumed, nn, ps2k, krep, kdrop, mirq, mpkt, mrep, trep);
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
    crate::arch::x86_64::apic::lapic_eoi();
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
                crate::arch::x86_64::apic::lapic_period_us()
            } else {
                (((nd - now_ticks) * 1000) as u32).clamp(50, 4000)
            };
            // Slice-end arming (MIN_RUN gate expiry): fire no later
            // than the armed slice end either; APs rearm to slice_end
            // alone (branch below).
            let slice_end = crate::smp::with_cpu_state(|st| st.slice_end_tsc);
            // SAFETY: _rdtsc is a bare register read.
            let now_tsc = unsafe { core::arch::x86_64::_rdtsc() };
            if slice_end == 0 || slice_end <= now_tsc {
                wheel_us
            } else {
                let khz = crate::prof::tsc_khz().max(1);
                let rem_us = ((slice_end - now_tsc) * 1000 / khz) as u32;
                wheel_us.min(rem_us.clamp(50, 4000))
            }
        } else {
            let slice_end = crate::smp::with_cpu_state(|st| st.slice_end_tsc);
            // SAFETY: _rdtsc is a bare register read.
            let now_tsc = unsafe { core::arch::x86_64::_rdtsc() };
            if slice_end == 0 || slice_end <= now_tsc {
                crate::arch::x86_64::apic::lapic_period_us()
            } else {
                let khz = crate::prof::tsc_khz().max(1);
                let rem_us = ((slice_end - now_tsc) * 1000 / khz) as u64;
                (rem_us as u32).clamp(50, 4000)
            }
        }
    };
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
            drop(g);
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
        let dt = unsafe { core::arch::x86_64::_rdtsc() }.saturating_sub(tick_start);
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
