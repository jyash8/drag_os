//! Completely Fair Scheduler (CFS) vruntime-based priority scheduling subsystem.
//!
//! Policy, formulas and invariants: `artifacts/sched/CFS-POLICY.md`.
//! The run queue itself is `sched_rq` (per-CPU) over `sched_rb` (intrusive
//! RB tree keyed by (deadline, vruntime, tid)).

use core::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use crate::arch::{Arch, Current};
use crate::tasks::Thread;

/// Per-CPU run queues (sched_rq): one RB tree per CPU behind a
/// cache-padded spinlock. `RQ_NONEMPTY` mirrors Ferrite: bit k set ⟺
/// RQS[k] has ≥1 runnable thread, so idle CPUs find victims without
/// touching any lock. `MIN_VRUNTIME` is the global placement floor.
pub static RQS: [crate::sync::spinlock::CachePadded<
    crate::sync::spinlock::SpinLock<crate::sched_rq::PerCpuRunQueue>,
>; crate::smp::MAX_CPUS] = [
    const {
        crate::sync::spinlock::CachePadded::new(
            crate::sync::spinlock::SpinLock::new(crate::sched_rq::PerCpuRunQueue::new()),
        )
    };
    crate::smp::MAX_CPUS
];
pub static RQ_NONEMPTY: AtomicU64 = AtomicU64::new(0);
/// Bitmask of CPUs parked in `smp::cpu_idle_loop_inner` with no
/// current thread (Ferrite `IDLE_CPUS` shape; set just before its
/// `hlt` wait, cleared when the wait ends). Hint only: a stale bit
/// (a timer dispatch diverging out of the idle loop) is tolerated
/// because wake placement re-probes the candidate's RQ empty under
/// `try_lock` and claims the bit before spilling, and the
/// sched_state CAS in `PerCpuRunQueue::enqueue` remains the single
/// enqueue gate on whichever RQ is chosen.
pub static IDLE_CPUS: AtomicU64 = AtomicU64::new(0);
/// Per-CPU load average for wake placement. Ferrite has none (it
/// trusts the idle bit, `last_cpu`, and rotation); Linux scans
/// per-CPU load averages / `nr_running`. DragOS keeps Ferrite's
/// simplicity and adds one scalar per CPU: an EWMA of runnable
/// count (runner + queued), sampled in `sched_account` and decayed
/// on read by elapsed TSC. Units are fixed point: 1.0 runnable ==
/// `LOAD_SCALE`. The owning CPU is the only writer; readers apply
/// `decay_load` without writing back, so no cross-CPU CAS traffic
/// beyond the owner's own update.
///
/// Staleness bounds (heuristic only — correctness never depends on
/// this: the sched_state CAS in `PerCpuRunQueue::enqueue`, the
/// idle-bit claim, and the empty-RQ `try_lock` probe are the gates,
/// and a stale load only misplaces a wakeup to a suboptimal CPU,
/// never loses it):
/// - Busy side: the EWMA lags true load by up to ~8 accounting
///   samples (~8ms at the 1ms tick; one 7/8 step per `sched_account`
///   call regardless of `ticks`).
/// - Idle side: a CPU that stops accounting keeps its last stored
///   EWMA, but every read decays it by elapsed TSC — ~1/32 after
///   5 half-lives (~50ms), exactly 0 after 64 (~640ms) — so a
///   formerly long-running CPU reads as idle again quickly without
///   any idle-loop upkeep (no smp.rs hook needed).
pub static CPU_LOAD_EWMA: [AtomicU64; crate::smp::MAX_CPUS] = [
    const { AtomicU64::new(0) };
    crate::smp::MAX_CPUS
];
/// TSC of the last `sched_account` EWMA update per CPU (0 = never).
pub static CPU_LOAD_TSC: [AtomicU64; crate::smp::MAX_CPUS] = [
    const { AtomicU64::new(0) };
    crate::smp::MAX_CPUS
];
/// Fixed-point unit: load values are runnable-count scaled by this.
pub const LOAD_SCALE: u64 = 256;
/// EWMA decay half-life applied on read.
pub const LOAD_HALF_LIFE_MS: u64 = 10;
/// CFS scheduling period (`sysctl_sched_latency`): the wall time in
/// which every runnable thread is entitled to one slice. A thread's
/// slice in vruntime units is `SCHED_LATENCY_MS * 1024 / weight`.
pub const SCHED_LATENCY_MS: u64 = 4;
/// Wakeup preemption granularity (`sysctl_sched_wakeup_granularity`):
/// a woken thread must beat the runner by MORE than this before it may
/// preempt inside the MIN_RUN window. Within the granularity the switch
/// cost dominates, so the runner keeps the CPU (damps wake-storm
/// ping-pong).
pub const WAKEUP_GRANULARITY_MS: u64 = 1;
/// Fixed-point tick scale: one accounted tick is one millisecond of
/// wall time, and at nice 0 one millisecond is worth 1024 vruntime
/// units -- so `vruntime += ticks * 1024 / weight * TICK_SCALE`.
/// 1024 keeps sub-millisecond-tick resolution for heavy threads (at
/// nice -20 a 1ms tick is 1024*1024/88761 = 11 units, not 0), and
/// makes one 4ms nice-0 slice exactly 4096 units: the unit the
/// RawSpinLock/mm-lock yield charges (`4096 << round`, documented as
/// "one 4ms slice doubling to a 256ms cap") are written in. A uniform
/// scale factor is order-preserving, so every vruntime comparison in
/// the tree is unchanged relative to slice 1.
pub const TICK_SCALE: u64 = 1024;
/// Period of the `[sched-stat]` dump in `diag` builds (ms).
pub const SCHED_STAT_PERIOD_MS: u64 = 1000;

/// One EWMA step (`load*7/8 + nr_running/8`, scaled). Pure.
fn ewma_step(old: u64, nr_running: u64) -> u64 {
    old * 7 / 8 + nr_running * LOAD_SCALE / 8
}

/// Decay a stored EWMA by `elapsed_tsc`: one right-shift per
/// half-life. Pure. A zero half-life (un-calibrated TSC clock)
/// decays nothing — keep the stored value rather than zeroing a
/// live load on a guess.
fn decay_load(stored: u64, elapsed_tsc: u64, half_life_tsc: u64) -> u64 {
    if half_life_tsc == 0 || stored == 0 {
        return stored;
    }
    let periods = elapsed_tsc / half_life_tsc;
    if periods >= 64 {
        0
    } else {
        stored >> periods
    }
}

/// Decayed EWMA load of `cpu` as of `now_tsc` (read-only).
fn decayed_cpu_load(cpu: usize, now_tsc: u64) -> u64 {
    let stored = CPU_LOAD_EWMA[cpu].load(AtomicOrdering::Relaxed);
    let last = CPU_LOAD_TSC[cpu].load(AtomicOrdering::Relaxed);
    if last == 0 {
        return stored;
    }
    let half_life_tsc = (crate::prof::tsc_khz() * LOAD_HALF_LIFE_MS).max(1);
    decay_load(stored, now_tsc.wrapping_sub(last), half_life_tsc)
}

/// Effective load for placement comparison: the decayed EWMA
/// floored by the instantaneous runnable count — never a sum, so
/// queued work is not double-counted (the EWMA already samples
/// 1+queued). The floor is what makes a fresh runner count before
/// its first `sched_account` EWMA sample lands (the MIN_RUN-window
/// wakeup: EWMA ~0, queued 0, but a runner is present). Pure.
fn effective_load(decayed_ewma: u64, queued: u64, runner: bool) -> u64 {
    let instantaneous = (queued + u64::from(runner)) * LOAD_SCALE;
    decayed_ewma.max(instantaneous)
}

/// Load probe for wake placement: `effective_load` over the decayed
/// EWMA and the RQ length sampled under `try_lock` (never a
/// blocking peer lock — placement must stay deadlock-free against
/// the tick path). `runner` marks a thread currently running on
/// `cpu` (true for the waker CPU, whose caller is executing the
/// wakeup; false for idle-bit candidates, parked by construction).
/// Returns `(queued_len, load)`; `None` means the RQ lock was
/// contended (holder mid-operation), so callers treat the CPU as
/// busy/ineligible rather than guessing a length.
fn probe_cpu_load(cpu: usize, now_tsc: u64, runner: bool) -> Option<(u64, u64)> {
    let queued = {
        let rq = RQS[cpu].try_lock()?;
        rq.len() as u64
    };
    Some((queued, effective_load(decayed_cpu_load(cpu, now_tsc), queued, runner)))
}

pub static MIN_VRUNTIME: AtomicU64 = AtomicU64::new(0);

/// Monotonic global vruntime floor (Ferrite MIN_VRUNTIME): raised to
/// the picked entity's vruntime at each pick; wake placement lags it
/// by one slice. CAS-max loop (concurrent pickers may race).
pub fn note_min_vruntime(v: u64) {
    let mut cur = MIN_VRUNTIME.load(AtomicOrdering::Relaxed);
    while v > cur {
        match MIN_VRUNTIME.compare_exchange_weak(
            cur,
            v,
            AtomicOrdering::Relaxed,
            AtomicOrdering::Relaxed,
        ) {
            Ok(_) => break,
            Err(actual) => cur = actual,
        }
    }
}

/// One scheduling period (`SCHED_LATENCY_MS`) in vruntime units at
/// this nice level: the EEVDF slice grant and the lag window.
pub fn slice_vruntime(nice: i32) -> u64 {
    (SCHED_LATENCY_MS * 1024 * TICK_SCALE) / weight(nice).max(1)
}

/// Vruntime charged for `ticks` ms of CPU time at `nice`:
/// `delta * 1024 / weight * TICK_SCALE` -- weight-normalised time, the
/// CFS core identity. Heavier weight advances vruntime more slowly, so
/// it earns more real CPU per vruntime unit. Saturating: a wild tick
/// count must not wrap the RB key.
pub fn vruntime_delta(ticks: u64, nice: i32) -> u64 {
    ticks
        .max(1)
        .saturating_mul(1024)
        .saturating_mul(TICK_SCALE)
        / weight(nice).max(1)
}

/// Wakeup granularity in vruntime units at `nice`: the weight-scaled
/// equivalent of `WAKEUP_GRANULARITY_MS` of runtime. At nice 0 this is
/// `WAKEUP_GRANULARITY_MS * TICK_SCALE` units == one millisecond.
pub fn wakeup_granularity(nice: i32) -> u64 {
    (WAKEUP_GRANULARITY_MS * 1024 * TICK_SCALE) / weight(nice).max(1)
}

/// Preemption rule (`wakeup_preempt_entity`): may a runnable thread at
/// `candidate_vruntime` preempt a runner that was at `runner_vruntime`
/// when it was scheduled in? Only when the candidate is ahead by MORE
/// than one wakeup granularity -- being merely earlier is not enough to
/// pay for a context switch.
pub fn wakeup_preempts(runner_vruntime: u64, candidate_vruntime: u64, nice: i32) -> bool {
    candidate_vruntime.saturating_add(wakeup_granularity(nice)) < runner_vruntime
}

/// Linux `place_entity`, the placement half: clamp a thread's stored
/// vruntime to at most one slice behind `min_vruntime` (a long sleeper
/// must not bank unbounded credit), then apply the wakeup boost as
/// sleeper credit. `boost_ticks == 0` is the plain enqueue clamp:
/// `vruntime = max(stored, min_vruntime - slice_vruntime(nice))`.
/// A woken thread with `stored <= floor` gets `floor - boost`.
pub fn place_entity(stored_vruntime: u64, min_vruntime: u64, nice: i32, boost_ticks: u64) -> u64 {
    let floor = min_vruntime.saturating_sub(slice_vruntime(nice));
    let boost = boost_ticks
        .saturating_mul(1024)
        .saturating_mul(TICK_SCALE)
        / weight(nice).max(1);
    stored_vruntime.max(floor).saturating_sub(boost)
}

fn enqueue_on_rq(rq: &mut crate::sched_rq::PerCpuRunQueue, cpu: usize, t: &crate::tasks::ThreadHandle, preempt: bool) {
    rq.enqueue(t, preempt);
    if rq.len() == 1 {
        RQ_NONEMPTY.fetch_or(1u64 << cpu, AtomicOrdering::Release);
    }
}

pub fn rq_push(cpu: usize, t: &crate::tasks::ThreadHandle, preempt: bool) {
    let mut rq = RQS[cpu].lock();
    enqueue_on_rq(&mut rq, cpu, t, preempt);
    drop(rq);
    // Idle cores park on RUNNABLE_COUNT (cpu_idle_loop baseline): every
    // placement must bump it or the wakeup is lost until a later signal.
    crate::smp::signal_runnable();
}

/// Waker-CPU busy test for wake placement (`try_lock` only, never
/// a blocking peer lock): queued work on the waker's RQ, a
/// contended RQ lock (holder active), or a runner on this CPU
/// still inside its MIN_RUN window (sched-in within 750us — the
/// same window the slice-end arming in `wake_to_local` uses).
fn waker_cpu_busy(waker: usize, t: &crate::tasks::ThreadHandle) -> bool {
    let queued = match RQS[waker].try_lock() {
        Some(rq) => !rq.is_empty(),
        None => true,
    };
    if queued {
        return true;
    }
    let Some(cur) = crate::tasks::current_thread() else { return false };
    if alloc::sync::Arc::ptr_eq(&cur, t) {
        return false;
    }
    // try_lock: the waker's own syscall frame may hold this Thread
    // lock on this CPU (FF SAME-CPU REENTRY at this site); placement
    // is a heuristic -- contention just means "not busy".
    let schedin_tsc = match cur.try_lock() {
        Some(g) => g.last_sched_in_tsc,
        None => return false,
    };
    if schedin_tsc == 0 {
        return false;
    }
    let now_tsc = Current::cycles();
    let min_run_tsc = (crate::prof::tsc_khz() * 750 / 1000).max(1);
    now_tsc.wrapping_sub(schedin_tsc) < min_run_tsc
}

/// Record `t`'s dispatch CPU for cache-warm wake placement.
/// Single writer: `smp::install_current_atomic` (the only funnel
/// that installs a thread as a CPU's current). Lock-free atomic
/// store via `data_ptr` — the `sched_state` pattern in
/// `sched_rq.rs` — so install sites never take Thread.lock()
/// (locks are already held there; see AGENTS.md §16.12).
pub fn note_last_cpu(t: &crate::tasks::ThreadHandle, cpu: usize) {
    // SAFETY: caller holds a ThreadHandle (Arc) for the whole
    // access, so the Thread inside the SpinLock is alive;
    // `last_cpu` is only ever touched atomically, so there is no
    // data race on the word itself.
    let cell = unsafe { &(*t.data_ptr()).last_cpu };
    cell.store(cpu as u32, AtomicOrdering::Relaxed);
}

/// Last dispatch CPU of `t`, or `None` if never dispatched
/// (`u32::MAX` sentinel from `Thread::new`). Out-of-range values
/// are harmless: callers only compare against actual candidate
/// CPUs (< ncpus).
fn thread_last_cpu(t: &crate::tasks::ThreadHandle) -> Option<usize> {
    // SAFETY: as `note_last_cpu`.
    let v = unsafe { &(*t.data_ptr()).last_cpu }.load(AtomicOrdering::Relaxed);
    if v == u32::MAX { None } else { Some(v as usize) }
}

/// Wake-placement ranking key for one eligible candidate (idle bit
/// + empty RQ under probe): lower wins.
/// - group 0: the thread's `last_cpu` (cache-warm — Ferrite
///   `pick_target_cpu` order) AND idle-ish under the load gate
///   (`load < waker_load`);
/// - group 1: any other candidate passing the gate, ordered by
///   lowest decayed-EWMA load;
/// - group 2: fails the gate (`load >= waker_load`) — never
///   migrated to, warmth does not bypass the gate.
/// Ties (same group + load) keep rotation-after-waker order via
/// the stable scan in `pick_wake_cpu`. Pure.
fn wake_rank(cpu: usize, load: u64, last_cpu: Option<usize>, waker_load: u64) -> (u8, u64) {
    if load >= waker_load {
        (2, load)
    } else if Some(cpu) == last_cpu {
        (0, load)
    } else {
        (1, load)
    }
}

/// Wake target CPU: the waker's CPU, unless it is busy and another
/// CPU carries the idle hint with an empty RQ (`try_lock` probe) —
/// then that CPU, claimed by clearing its idle bit so racing
/// wakers spread instead of piling on (Ferrite `pick_target_cpu`
/// shape, minus affinity/P-core, which DragOS lacks).
/// Falls back to the waker on any doubt.
///
/// Ranking among eligible candidates (idle bit + empty RQ under
/// probe — eligibility unchanged): the thread's `last_cpu` first
/// when it is idle-ish (passes the load gate below — cache
/// warmth), then lowest decayed-EWMA load, ties keep
/// rotation-after-waker order (the `try_steal` precedent) so
/// equal-load wakers still spread. If the best candidate's load
/// is >= the waker CPU's own effective load (decayed EWMA floored
/// by instantaneous 1+queued — the runner counts even inside its
/// first MIN_RUN window, before any EWMA sample), stay local:
/// migrating to an equally loaded CPU only buys ping-pong. The
/// claim-bit race is handled as before — a lost claim drops that
/// candidate and retries the next-best.
///
/// SMT-sibling preference is deferred: there is no topology
/// source to consume — `smp::detect_cpu_count` records only MADT
/// LocalApic `apic_id`+flags (no x2APIC entries), and CPUID use is
/// leaf 1 / brand string only (no 0xB/0x1F/0x8000001E topology
/// leaves), so SMT sibling pairs cannot be identified without
/// new ACPI/CPUID parsing. When that lands, a sibling of the
/// waker / `last_cpu` should join group 0 here (Linux
/// `select_idle_cpu` shape); until then idle+empty candidates
/// are treated as uniform. The simpler correct subset is the
/// ranking above.
fn pick_wake_cpu(waker: usize, t: &crate::tasks::ThreadHandle) -> usize {
    let ncpus = crate::smp::CPU_COUNT.load(AtomicOrdering::Relaxed).min(crate::smp::MAX_CPUS);
    if ncpus <= 1 || !waker_cpu_busy(waker, t) {
        return waker;
    }
    let online_mask = if ncpus >= 64 { u64::MAX } else { (1u64 << ncpus) - 1 };
    let idle_mask = IDLE_CPUS.load(AtomicOrdering::Acquire) & online_mask & !(1u64 << waker);
    if idle_mask == 0 {
        return waker;
    }
    let now_tsc = Current::cycles();
    // Waker side counts its runner (the caller executing this
    // wakeup) via the instantaneous floor in `effective_load`.
    let waker_load = match probe_cpu_load(waker, now_tsc, true) {
        Some((_, load)) => load,
        // Contended waker RQ: runner + active lock holder are both
        // runnable-equivalent — floor at 2 so a plainly idle
        // candidate still wins, without guessing a queued length.
        None => effective_load(decayed_cpu_load(waker, now_tsc), 1, true),
    };
    // Probe every idle-bit candidate once (`try_lock` only), in
    // rotation order, so load ties resolve deterministically.
    let mut cands = [(0usize, 0u64); crate::smp::MAX_CPUS];
    let mut ncands = 0usize;
    for step in 1..ncpus {
        let cand = (waker + step) % ncpus;
        if idle_mask & (1u64 << cand) == 0 {
            continue;
        }
        match probe_cpu_load(cand, now_tsc, false) {
            Some((0, load)) => {
                cands[ncands] = (cand, load);
                ncands += 1;
            }
            _ => continue,
        }
    }
    // Rank by `wake_rank` (last_cpu-warmth group, then lowest
    // load); claim in ascending order until one claim succeeds (a
    // lost claim means a racing waker took that idle bit — drop
    // the candidate and retry the next-best). `last_cpu == waker`
    // cannot match: candidates exclude the waker by construction.
    let last_cpu = thread_last_cpu(t);
    loop {
        if ncands == 0 {
            return waker;
        }
        let mut best = 0usize;
        let mut best_key = wake_rank(cands[0].0, cands[0].1, last_cpu, waker_load);
        for i in 1..ncands {
            let key = wake_rank(cands[i].0, cands[i].1, last_cpu, waker_load);
            if key < best_key {
                best = i;
                best_key = key;
            }
        }
        let (cand, load) = cands[best];
        if load >= waker_load {
            return waker;
        }
        cands.copy_within(best + 1..ncands, best);
        ncands -= 1;
        let prev = IDLE_CPUS.fetch_and(!(1u64 << cand), AtomicOrdering::AcqRel);
        if prev & (1u64 << cand) == 0 {
            continue;
        }
        return cand;
    }
}

/// Wake placement (Linux wake_up placement, simplified): the woken
/// thread goes to the waker's CPU queue with an interactivity
/// boost, spilling to an idle CPU only per `pick_wake_cpu` when
/// the waker's CPU is busy (asymmetric load: a socket thread
/// waking the main thread must not queue it behind its own
/// runner while sibling CPUs park idle).
/// Callers may hold the SCHEDULER serialization lock (de-facto order
/// SCHEDULER -> RQS[k], as every legacy wake helper already did via
/// enqueue_with_boost); the RQ leg itself takes only RQS[k].
pub fn wake_to_local(t: &crate::tasks::ThreadHandle, boost_ticks: u64) {
    let cpu = crate::smp::current_cpu_id() as usize;
    {
        if let Some(mut g) = t.try_lock() { // try: self-wake reentry guard (see slice-end block)
        // Key-mutation guard (vruntime audit #1): vruntime/deadline are
        // RB key fields. Normalizing a thread that is already linked
        // (Runnable) or transiently linked (Running prev inside
        // pick_next_prev) mutates its key in place and silently
        // stales BST order/leftmost. Only Sleeping/New targets --
        // by construction unlinked -- may be normalized here; the
        // enqueue path re-clamps at link time for everyone else.
        let st = g.sched_state.load(AtomicOrdering::Relaxed) & 0xff;
        if st == crate::sched_rq::ST_SLEEPING || st == crate::sched_rq::ST_NEW {
            // place_entity (Linux): clamp to the global lag floor (never
            // bank more than one slice of sleep credit), then credit the
            // wakeup boost. The deadline (EEVDF slice end) moves by the
            // same boost or a boosted sleeper keeps a stale key.
            let boost = boost_ticks
                .saturating_mul(1024)
                .saturating_mul(TICK_SCALE)
                / weight(g.nice).max(1);
            g.vruntime = place_entity(
                g.vruntime,
                MIN_VRUNTIME.load(AtomicOrdering::Relaxed),
                g.nice,
                boost_ticks,
            );
            if g.sched_deadline != 0 {
                g.sched_deadline = g.sched_deadline.saturating_sub(boost);
            }
        }
        }
    }
    let target = pick_wake_cpu(cpu, t);
    let mut placed_on_waker = target == cpu;
    if placed_on_waker {
        rq_push(cpu, t, false);
    } else {
        match RQS[target].try_lock() {
            Some(mut rq) => {
                enqueue_on_rq(&mut rq, target, t, false);
                drop(rq);
                // Idle cores park on RUNNABLE_COUNT (rq_push's
                // contract): every placement bumps it or the
                // wakeup is lost until a later signal.
                crate::smp::signal_runnable();
            }
            None => {
                // Peer RQ lock raced the claim: restore the idle
                // hint (placement probes re-check emptiness under
                // try_lock, so a stale bit cannot misplace onto a
                // busy queue) and fall back to the waker CPU.
                IDLE_CPUS.fetch_or(1u64 << target, AtomicOrdering::AcqRel);
                placed_on_waker = true;
                rq_push(cpu, t, false);
            }
        }
    }
    // Ferrite wakeup slice-end: only when the woken thread landed
    // on THIS cpu; if it wants the CPU (vruntime beats the runner's
    // dispatch-time vruntime -- the MIN_RUN gate's `better` test)
    // but the runner is still inside MIN_RUN, arm slice_end at
    // MIN_RUN expiry so preemption lands then instead of at the
    // 4ms slice end. A thread spilled to an idle CPU needs no
    // arming: that CPU runs it on its next tick (signal_runnable
    // above already retired its hlt wait).
    if placed_on_waker {
        if let Some(cur) = crate::tasks::current_thread() {
            let now_tsc = Current::cycles();
            let min_run_tsc = (crate::prof::tsc_khz() * 750 / 1000).max(1);
            // try_lock (FF SAME-CPU REENTRY at this site): arming is
            // heuristic-only; contention with the interrupted frame's
            // Thread lock simply skips it this wakeup.
            let woken_vr = t.try_lock().map(|g| g.vruntime);
            let schedin = cur
                .try_lock()
                .map(|g| (g.last_sched_in_tsc, g.vruntime_at_sched_in, g.nice));
            if let (Some(woken_vr), Some((schedin_tsc, schedin_vr, runner_nice))) =
                (woken_vr, schedin)
            {
                if schedin_tsc != 0
                    && now_tsc.wrapping_sub(schedin_tsc) < min_run_tsc
                    && wakeup_preempts(schedin_vr, woken_vr, runner_nice)
                {
                    crate::smp::with_cpu_state(|st| st.slice_end_tsc = schedin_tsc + min_run_tsc);
                }
            }
        }
    }
}


/// Try to steal the minimum runnable thread from a busy peer.
/// `try_lock` only — never blocks, by construction deadlock-free.
pub fn try_steal(my_cpu: usize) -> Option<crate::tasks::ThreadHandle> {
    let ncpus = crate::smp::CPU_COUNT.load(AtomicOrdering::Relaxed).min(crate::smp::MAX_CPUS);
    if ncpus <= 1 {
        return None;
    }
    let mask = RQ_NONEMPTY.load(AtomicOrdering::Acquire) & !(1u64 << my_cpu);
    if mask == 0 {
        return None;
    }
    for step in 1..ncpus {
        let v = (my_cpu + step) % ncpus;
        if mask & (1u64 << v) == 0 {
            continue;
        }
        if let Some(mut rq) = RQS[v].try_lock() {
            if let Some(t) = rq.steal_min() {
                if rq.is_empty() {
                    RQ_NONEMPTY.fetch_and(!(1u64 << v), AtomicOrdering::Release);
                }
                return Some(t);
            }
        }
    }
    None
}

/// Linux CFS Weight Table for nice levels -20 .. +19.
/// Nice 0 has weight 1024 (baseline).
/// Negative nice (higher priority) gets exponentially higher weight (~1.25x per level).
/// Positive nice (lower priority) gets exponentially lower weight (/1.25 per level).
pub const WEIGHTS: [u64; 40] = [
    88761, 71755, 56483, 46273, 36291, 29154, 23254, 18705, 14949, 11916, // nice -20..-11
    9548, 7620, 6100, 4904, 3906, 3121, 2501, 1991, 1586, 1277,           // nice -10..-1
    1024, 820, 655, 526, 423, 335, 272, 215, 172, 137,                    // nice  0..9
    110, 87, 70, 56, 45, 36, 29, 23, 18, 15,                               // nice 10..19
];

/// Returns the scheduling weight for a given nice value in -20..=19.
pub fn weight(nice: i32) -> u64 {
    WEIGHTS[(nice.clamp(-20, 19) + 20) as usize]
}

/// Advance a thread's virtual runtime based on executed ticks and its nice weight.
/// Also accounts raw CPU ticks (user mode) for `times`/`getrusage`.
pub fn sched_account(thread: &crate::tasks::ThreadHandle, ticks: u64) {
    let (delta, vr, proc) = {
        let mut g = thread.lock();
        let delta = vruntime_delta(ticks, g.nice);
        g.vruntime = g.vruntime.saturating_add(delta);
        (delta, g.vruntime, g.process.clone())
    };
    let _ = delta;
    // try_lock (v99 FF FRAME deadlock): tick context -- the
    // interrupted syscall frame on this CPU may hold proc.lock
    // across a slab free; a blocking acquire self-deadlocks
    // (same-CPU, IF=0). utime is accounting-only: skip on contention.
    if let Some(mut p) = proc.try_lock() {
        p.utime += ticks;
    }
    // Per-CPU load EWMA for wake placement (see CPU_LOAD_EWMA): this
    // CPU is by construction running `thread` at accounting time, so
    // the sample is 1 (the runner) + queued length. `try_lock` only
    // — accounting runs in the tick path with CPUS[k] held, and a
    // contended RQ means a peer is mid-placement; count that holder
    // as one extra runnable instead of blocking. One 7/8 step per
    // call (the caller gates on >=1ms elapsed), stamped with the
    // TSC so reads can decay by wall-clock age.
    let cpu = crate::smp::current_cpu_id() as usize;
    if cpu < crate::smp::MAX_CPUS {
        let nr_running = {
            let probed = RQS[cpu].try_lock();
            match probed {
                Some(mut rq) => {
                    // Linux update_curr: the running entity's vruntime
                    // feeds the queue floor even while it is unlinked
                    // (it lives in the CPU slot, not the tree).
                    rq.update_min_vruntime_with(Some(vr));
                    1 + rq.len() as u64
                }
                None => 2,
            }
        };
        let now_tsc = Current::cycles();
        let slot = &CPU_LOAD_EWMA[cpu];
        let mut old = slot.load(AtomicOrdering::Relaxed);
        loop {
            let new = ewma_step(old, nr_running);
            match slot.compare_exchange_weak(
                old,
                new,
                AtomicOrdering::Relaxed,
                AtomicOrdering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => old = actual,
            }
        }
        CPU_LOAD_TSC[cpu].store(now_tsc, AtomicOrdering::Relaxed);
    }
    // `[sched-stat]` periodic dump (diag builds only; the counters it
    // prints are maintained in every build). Runs in tick context
    // holding CPUS[cpu]: dump_stats only try_locks RQs and prints after
    // dropping each guard, so it cannot invert the tick's lock order.
    #[cfg(feature = "diag")]
    {
        static STAT_ACC: [AtomicU64; crate::smp::MAX_CPUS] =
            [const { AtomicU64::new(0) }; crate::smp::MAX_CPUS];
        if cpu < crate::smp::MAX_CPUS {
            let acc = STAT_ACC[cpu]
                .fetch_add(ticks, AtomicOrdering::Relaxed)
                .saturating_add(ticks);
            if acc >= SCHED_STAT_PERIOD_MS {
                STAT_ACC[cpu].store(0, AtomicOrdering::Relaxed);
                dump_stats();
            }
        }
    }
}

/// `[sched-stat]` diagnostic dump: per-CPU run-queue length, vruntime
/// floor and the vruntime span of every linked thread, plus dispatch
/// counters (picks = threads handed out, switches = picks that changed
/// the running thread). `try_lock` only -- it never blocks a running
/// queue -- and every print happens after the RQ guard is dropped:
/// dprintln takes the serial lock and must not nest inside RQS on the
/// dump path (same rule as `tasks::dump_thread_states`).
/// Called periodically from `sched_account` in `diag` builds; also
/// ready for the existing thread-state dump to call directly.
pub fn dump_stats() {
    let picks: u64 = (0..crate::smp::MAX_CPUS)
        .map(|c| match RQS[c].try_lock() {
            Some(rq) => rq.picks,
            None => 0,
        })
        .sum();
    let switches: u64 = (0..crate::smp::MAX_CPUS)
        .map(|c| match RQS[c].try_lock() {
            Some(rq) => rq.switches,
            None => 0,
        })
        .sum();
    crate::dprintln!("[sched-stat] picks={} switches={}", picks, switches);
    let ncpus = crate::smp::CPU_COUNT
        .load(AtomicOrdering::Relaxed)
        .min(crate::smp::MAX_CPUS);
    for cpu in 0..ncpus {
        let snap = match RQS[cpu].try_lock() {
            Some(rq) => Some(rq.stat_snapshot()),
            None => None,
        };
        match snap {
            Some(s) => {
                crate::dprintln!(
                    "[sched-stat] cpu{} nr_running={} min_vruntime={} vr_min={} vr_max={} picks={} switches={} contended={}",
                    cpu,
                    s.nr_running,
                    s.min_vruntime,
                    s.vr_min,
                    s.vr_max,
                    s.picks,
                    s.switches,
                    s.nr_contended,
                );
                for t in s.threads.iter() {
                    crate::dprintln!(
                        "[sched-stat]   cpu{} tid={} vruntime={} weight={} nice={}",
                        cpu,
                        t.tid,
                        t.vruntime,
                        t.weight,
                        t.nice,
                    );
                }
            }
            None => crate::dprintln!("[sched-stat] cpu{}: <busy>", cpu),
        }
    }
}

// The legacy global-heap runqueue is deleted (P3): RQS (above) is the
// only runqueue. `tasks::SCHEDULER` survives as a SpinLock<()> purely as
// the §1 wake/park serialization lock; it never held queued threads in
// steady state (all pushes delegated to rq_push/wake_to_local).

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tasks::Process;
    use crate::sync::spinlock::SpinLock;
    use alloc::sync::Arc;
    use shared::memory::address::PhysAddr;

    fn mk_thread(id: u64, nice: i32, vruntime: u64) -> Thread {
        let proc = Arc::new(SpinLock::new(Process::new(id, 0, PhysAddr(0x1000), 128)));
        {
            let mut p = proc.lock();
            p.nice = nice;
            p.namespaces.pidns.register(p.pid);
        }
        Thread::new(id, proc, 0, 0, 0, 128, 0).with_vruntime(vruntime)
    }

    trait WithVruntime {
        fn with_vruntime(self, v: u64) -> Self;
    }
    impl WithVruntime for Thread {
        fn with_vruntime(mut self, v: u64) -> Self {
            self.vruntime = v;
            self
        }
    }

    #[test_case]
    fn test_weights_monotonic() {
        for n in -20..19 {
            assert!(weight(n) >= weight(n + 1), "weight must decrease with increasing nice");
        }
        assert_eq!(weight(0), 1024);
        assert_eq!(weight(-20), 88761);
        assert_eq!(weight(19), 15);
    }

    #[test_case]
    fn test_weights_clamped() {
        assert_eq!(weight(-99), weight(-20));
        assert_eq!(weight(99), weight(19));
    }

    #[test_case]
    fn test_sched_account_utime() {
        let t = crate::tasks::thread_handle(mk_thread(3, 0, 0));
        sched_account(&t, 10);
        assert_eq!(crate::tasks::thread_process(&t).lock().utime, 10);
        assert_eq!(t.lock().vruntime, 10 * TICK_SCALE, "nice=0: 10ms == 10*TICK_SCALE");
    }

    #[test_case]
    fn test_sched_account_nice_weight() {
        // nice=19 (weight 15): many more vruntime ticks for the same CPU time.
        let low = crate::tasks::thread_handle(mk_thread(1, 19, 0));
        sched_account(&low, 10);
        assert_eq!(low.lock().vruntime, (10 * 1024 * TICK_SCALE) / 15);

        // nice=-20 (weight 88761): very few vruntime ticks -- and with
        // TICK_SCALE's resolution, still nonzero for a 1ms tick.
        let high = crate::tasks::thread_handle(mk_thread(2, -20, 0));
        sched_account(&high, 10);
        assert_eq!(high.lock().vruntime, (10 * 1024 * TICK_SCALE) / 88761);
        assert!(vruntime_delta(1, -20) > 0, "heavy threads must not freeze at 1ms ticks");
    }

    #[test_case]
    fn test_ewma_step_converges_to_sample() {
        // From empty, one runner converges by 1/8 per accounting call.
        assert_eq!(ewma_step(0, 1), LOAD_SCALE / 8);
        // A constant sample is a fixed point at sample * LOAD_SCALE.
        assert_eq!(ewma_step(2 * LOAD_SCALE, 2), 2 * LOAD_SCALE);
        // An idle sample decays geometrically toward 0.
        assert_eq!(ewma_step(LOAD_SCALE, 0), LOAD_SCALE * 7 / 8);
    }

    #[test_case]
    fn test_effective_load_floors_at_instantaneous() {
        // Fresh runner in its MIN_RUN window: no EWMA sample yet,
        // but the runner must count — otherwise any candidate with
        // load 0 would tie-win and the spill path would be dead.
        assert_eq!(effective_load(0, 0, true), LOAD_SCALE);
        // Steady state: EWMA already reflects 1+queued — floor, not
        // sum (no double-counting).
        assert_eq!(effective_load(3 * LOAD_SCALE, 2, true), 3 * LOAD_SCALE);
        // Backlog spike above the EWMA: instantaneous wins.
        assert_eq!(effective_load(LOAD_SCALE, 4, true), 5 * LOAD_SCALE);
        // Idle candidate: history (decayed EWMA) only, no runner.
        assert_eq!(effective_load(2 * LOAD_SCALE, 0, false), 2 * LOAD_SCALE);
        assert_eq!(effective_load(0, 0, false), 0);
    }

    #[test_case]
    fn test_decay_load_halving_and_expiry() {
        let hl = 1_000u64;
        assert_eq!(decay_load(800, 0, hl), 800);
        assert_eq!(decay_load(800, hl - 1, hl), 800);
        assert_eq!(decay_load(800, hl, hl), 400);
        assert_eq!(decay_load(800, 3 * hl, hl), 100);
        assert_eq!(decay_load(800, 64 * hl, hl), 0);
        assert_eq!(decay_load(800, u64::MAX, hl), 0);
        // Un-calibrated clock (half-life 0): never zero a live load.
        assert_eq!(decay_load(800, u64::MAX, 0), 800);
        assert_eq!(decay_load(0, u64::MAX, hl), 0);
    }

    #[test_case]
    fn test_wake_rank_last_cpu_warmth_first() {
        // Cache-warm last_cpu beats a colder but emptier candidate
        // as long as it passes the load gate (Ferrite order).
        assert_eq!(wake_rank(2, 200, Some(2), LOAD_SCALE * 2), (0, 200));
        assert!(wake_rank(2, 200, Some(2), LOAD_SCALE * 2)
            < wake_rank(1, 0, Some(2), LOAD_SCALE * 2));
        // No recorded last_cpu (never dispatched): plain load order.
        assert_eq!(wake_rank(2, 200, None, LOAD_SCALE * 2), (1, 200));
        // Cold candidates: lowest load wins; equal loads tie and
        // rotation order decides in the stable scan.
        assert!(wake_rank(1, 10, Some(2), LOAD_SCALE * 2)
            < wake_rank(3, 20, Some(2), LOAD_SCALE * 2));
        assert_eq!(wake_rank(1, 10, Some(2), LOAD_SCALE * 2).1,
                   wake_rank(3, 10, Some(2), LOAD_SCALE * 2).1);
    }

    #[test_case]
    fn test_wake_rank_gate_not_bypassed_by_warmth() {
        // load == waker_load fails the gate (>= stay-local), even
        // for last_cpu: warmth never migrates to an equally
        // loaded CPU. A passing cold candidate outranks it.
        assert_eq!(wake_rank(2, LOAD_SCALE, Some(2), LOAD_SCALE), (2, LOAD_SCALE));
        assert!(wake_rank(1, 0, Some(2), LOAD_SCALE)
            < wake_rank(2, LOAD_SCALE, Some(2), LOAD_SCALE));
        // last_cpu == waker cannot be a candidate (excluded by
        // construction in pick_wake_cpu); if it were ranked it
        // would merely be an ordinary passing candidate.
        assert_eq!(wake_rank(0, 0, Some(0), LOAD_SCALE), (0, 0));
    }

    #[test_case]
    fn test_last_cpu_note_and_sentinel() {
        let h = crate::tasks::thread_handle(mk_thread(1, 0, 0));
        // Fresh thread: u32::MAX sentinel reads as absent.
        assert_eq!(thread_last_cpu(&h), None);
        note_last_cpu(&h, 2);
        assert_eq!(thread_last_cpu(&h), Some(2));
        // Lock-free read agrees through the Thread lock too.
        assert_eq!(h.lock().last_cpu.load(core::sync::atomic::Ordering::Relaxed), 2);
    }

    #[test_case]
    fn test_vruntime_delta_is_weight_normalised() {
        // Nice 0: one ms of CPU == TICK_SCALE vruntime units.
        assert_eq!(vruntime_delta(1, 0), TICK_SCALE);
        assert_eq!(vruntime_delta(10, 0), 10 * TICK_SCALE);
        // Heavier (negative nice) charges less per ms; lighter charges more.
        assert!(vruntime_delta(10, -20) < vruntime_delta(10, 0));
        assert!(vruntime_delta(10, 19) > vruntime_delta(10, 0));
        // ticks.max(1): a zero-tick call still charges one tick.
        assert_eq!(vruntime_delta(0, 0), TICK_SCALE);
    }

    #[test_case]
    fn test_slice_matches_sched_latency() {
        // One nice-0 slice is SCHED_LATENCY_MS of runtime in vruntime units.
        assert_eq!(slice_vruntime(0), SCHED_LATENCY_MS * TICK_SCALE);
        // Weight-scaled: higher weight (lower nice) gets a shorter slice.
        assert!(slice_vruntime(-1) < slice_vruntime(0));
        assert!(slice_vruntime(1) > slice_vruntime(0));
    }

    #[test_case]
    fn test_place_entity_sleeper_credit_clamped() {
        // Fresh sleeper at 0 is clamped to one slice behind the floor.
        assert_eq!(place_entity(0, 10_000, 0, 0), 10_000 - slice_vruntime(0));
        // A sleeper already ahead of the floor keeps its stored value.
        assert_eq!(place_entity(20_000, 10_000, 0, 0), 20_000);
        // Wakeup boost is credited on top, in weighted units.
        assert_eq!(
            place_entity(0, 10_000, 0, 4),
            10_000 - slice_vruntime(0) - 4 * TICK_SCALE
        );
        // Never underflows below zero on a tiny floor.
        assert_eq!(place_entity(0, 1, 0, 100), 0);
    }

    #[test_case]
    fn test_wakeup_granularity_preemption() {
        // At nice 0 the granularity is WAKEUP_GRANULARITY_MS of runtime.
        assert_eq!(wakeup_granularity(0), WAKEUP_GRANULARITY_MS * TICK_SCALE);
        // Candidate must be ahead by MORE than the granularity.
        let runner = 10 * TICK_SCALE;
        assert!(!wakeup_preempts(runner, runner - wakeup_granularity(0), 0));
        assert!(wakeup_preempts(runner, runner - wakeup_granularity(0) - 1, 0));
        // Far-ahead candidate always preempts.
        assert!(wakeup_preempts(runner, 0, 0));
        // Saturation: a max candidate never wraps into a preemption, and a
        // later candidate never preempts.
        assert!(!wakeup_preempts(0, u64::MAX, 0));
        assert!(!wakeup_preempts(runner, runner + 1, 0));
    }
}
