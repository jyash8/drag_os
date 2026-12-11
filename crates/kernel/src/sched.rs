//! Completely Fair Scheduler (CFS) vruntime-based priority scheduling subsystem.

use alloc::collections::BinaryHeap;
use alloc::vec::Vec;
use core::cmp::Ordering as CmpOrdering;
use core::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use crate::tasks::Thread;

/// Per-CPU run queues (sched_rq): one RB tree per CPU behind a
/// cache-padded spinlock. `RQ_NONEMPTY` mirrors Ferrite: bit k set ⟺
/// RQS[k] has ≥1 runnable thread, so idle CPUs find victims without
/// touching any lock. `MIN_VRUNTIME` is the global placement floor.
pub static RQS: [crate::arch::sync::spinlock::SpinLock<crate::sched_rq::PerCpuRunQueue>; crate::smp::MAX_CPUS] = [
    const { crate::arch::sync::spinlock::SpinLock::new(crate::sched_rq::PerCpuRunQueue::new()) };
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

/// One 4ms slice in vruntime units at this nice level.
pub fn slice_vruntime(nice: i32) -> u64 {
    (4 * 1024) / weight(nice).max(1)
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
    let schedin_tsc = cur.lock().last_sched_in_tsc;
    if schedin_tsc == 0 {
        return false;
    }
    // SAFETY: _rdtsc is a bare register read.
    let now_tsc = unsafe { core::arch::x86_64::_rdtsc() };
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
    // SAFETY: _rdtsc is a bare register read.
    let now_tsc = unsafe { core::arch::x86_64::_rdtsc() };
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
/// The global SCHEDULER lock must NOT be held by the caller for the
/// RQ leg — callers that already hold it (the legacy wake helpers)
/// pass their guard via `wake_to_local_locked` instead.
pub fn wake_to_local(t: &crate::tasks::ThreadHandle, boost_ticks: u64) {
    let cpu = crate::smp::current_cpu_id() as usize;
    {
        let mut g = t.lock();
        let boost = (boost_ticks * 1024) / weight(g.nice);
        // Lag floor (Ferrite): sleepers may lag the global floor by one
        // slice instead of being clamped all the way to it.
        let floor = MIN_VRUNTIME
            .load(AtomicOrdering::Relaxed)
            .saturating_sub(slice_vruntime(g.nice));
        // place_entity: normalize to the global floor, then credit the
        // wakeup boost (never below the floor-boost bound).
        let placed = g.vruntime.max(floor);
        g.vruntime = placed.saturating_sub(boost).max(floor.saturating_sub(boost));
        if g.sched_deadline != 0 {
            g.sched_deadline = g.sched_deadline.saturating_sub(boost);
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
            // SAFETY: _rdtsc is a bare register read.
            let now_tsc = unsafe { core::arch::x86_64::_rdtsc() };
            let min_run_tsc = (crate::prof::tsc_khz() * 750 / 1000).max(1);
            let woken_vr = t.lock().vruntime;
            let (schedin_tsc, schedin_vr) = {
                let g = cur.lock();
                (g.last_sched_in_tsc, g.vruntime_at_sched_in)
            };
            if schedin_tsc != 0
                && now_tsc.wrapping_sub(schedin_tsc) < min_run_tsc
                && woken_vr < schedin_vr
            {
                crate::smp::with_cpu_state(|st| st.slice_end_tsc = schedin_tsc + min_run_tsc);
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
    let (delta, proc) = {
        let mut g = thread.lock();
        let w = weight(g.nice);
        let delta = (ticks.max(1) * 1024) / w;
        g.vruntime = g.vruntime.saturating_add(delta);
        (delta, g.process.clone())
    };
    let _ = delta;
    proc.lock().utime += ticks;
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
                Some(rq) => 1 + rq.len() as u64,
                None => 2,
            }
        };
        // SAFETY: _rdtsc is a bare register read.
        let now_tsc = unsafe { core::arch::x86_64::_rdtsc() };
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
}

/// An entry in the scheduler's runqueue, ordered such that the smallest `vruntime`
/// is popped first (min-heap via reversed `Ord`). The thread is a shared
/// handle (Arc<SpinLock<Thread>>), never a clone: dispatch moves the
/// handle, and every core sees the same Thread object.
#[derive(Clone)]
pub struct RunQueueEntry {
    pub thread: crate::tasks::ThreadHandle,
    pub vruntime: u64,
}

impl PartialEq for RunQueueEntry {
    fn eq(&self, o: &Self) -> bool {
        self.vruntime == o.vruntime && self.thread.lock().id == o.thread.lock().id
    }
}
impl Eq for RunQueueEntry {}

impl PartialOrd for RunQueueEntry {
    fn partial_cmp(&self, o: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(o))
    }
}

impl Ord for RunQueueEntry {
    // Reversed: smaller vruntime is greater in Ord so BinaryHeap pops smallest vruntime first.
    fn cmp(&self, o: &Self) -> CmpOrdering {
        o.vruntime
            .cmp(&self.vruntime)
            .then_with(|| o.thread.lock().id.cmp(&self.thread.lock().id))
    }
}

/// The CFS min-heap runqueue.
pub struct SchedRunQueue {
    heap: BinaryHeap<RunQueueEntry>,
    pub min_vruntime: u64,
}

impl SchedRunQueue {
    pub const fn new() -> Self {
        Self {
            heap: BinaryHeap::new(),
            min_vruntime: 0,
        }
    }

    /// Enqueues a thread. Its vruntime is normalized against the queue's `min_vruntime`
    /// so newly created or migrated threads do not starve existing ones.
    pub fn enqueue(&mut self, thread: crate::tasks::ThreadHandle) {
        // Migration step 3: place on the caller's local RQ. The global
        // heap is retained only as a legacy fallback surface.
        let cpu = crate::smp::current_cpu_id() as usize;
        rq_push(cpu, &thread, true);
    }

    /// Enqueues a thread with an interactivity boost (for wakeups from I/O or sleep).
    pub fn enqueue_with_boost(&mut self, thread: crate::tasks::ThreadHandle, boost_ticks: u64) {
        wake_to_local(&thread, boost_ticks);
    }

    /// Picks the next thread with the smallest virtual runtime.
    ///
    /// Threads belonging to stopped processes (SIGTSTP/SIGSTOP, job
    /// control) are skipped: held aside and pushed back before
    /// returning, so a stopped process keeps its saved kernel-stack
    /// frame without ever being dispatched. Clearing
    /// `Process::stopped` (SIGCONT) is therefore all that is needed to
    /// make it runnable again -- there is no separate re-enqueue path
    /// to keep in sync.
    ///
    /// `min_vruntime` is advanced only for the entry actually
    /// returned. A skipped entry is not "run", so letting it raise the
    /// floor would hand free CPU time to everything behind it.
    ///
    /// Allocation-free (lowers the wb19 SCHEDULER deadlock class):
    /// entries are MOVED out of the heap (no clone), stopped ones are
    /// held in a fixed on-stack array, and pushing them back cannot
    /// grow the heap (count never exceeds the pre-pop length, whose
    /// capacity the heap already has). If more than the array depth of
    /// stopped entries stack at the top, returns None this tick; a
    /// SIGCONT must clear one before dispatch resumes — pathological
    /// depth only.
    pub fn pick_next(&mut self) -> Option<crate::tasks::ThreadHandle> {
        const DEFER_MAX: usize = 16;
        // Raw-pointer slots (no Option<RunQueueEntry> array — that would
        // drop uninitialized entries on early return inside pick_next;
        // the wb21 slab panic). Ownership is manual: each slot is
        // written exactly once and taken exactly once below.
        let mut deferred: [*const RunQueueEntry; DEFER_MAX] = [core::ptr::null(); DEFER_MAX];
        let mut ndeferred = 0usize;
        let picked = 'outer: loop {
            let Some(entry) = self.heap.pop() else {
                break None;
            };
            if entry
                .thread
                .lock()
                .process
                .lock()
                .stopped
                .load(core::sync::atomic::Ordering::Acquire)
            {
                // SAFETY: entry is owned by this iteration; its address
                // is stable until taken back below (no code moves it).
                deferred[ndeferred] = &entry as *const RunQueueEntry;
                // Leak-prevention: forget the stack copy; the raw pointer
                // above is now the sole owner.
                core::mem::forget(entry);
                ndeferred += 1;
                if ndeferred == DEFER_MAX {
                    break 'outer None;
                }
                continue;
            }
            self.min_vruntime = self.min_vruntime.max(entry.vruntime);
            break Some(entry.thread);
        };
        for i in 0..ndeferred {
            // SAFETY: slot i was written once above and is read once here.
            let e = unsafe { core::ptr::read(deferred[i]) };
            self.heap.push(e);
        }
        picked
    }

    // Compatibility aliases for existing queue call sites
    pub fn pop_front(&mut self) -> Option<crate::tasks::ThreadHandle> {
        let cpu = crate::smp::current_cpu_id() as usize;
        {
            let mut rq = RQS[cpu].lock();
            if let Some(t) = rq.pick_next() {
                return Some(t);
            }
        }
        self.pick_next()
    }

    pub fn push_back(&mut self, thread: crate::tasks::ThreadHandle) {
        self.enqueue(thread);
    }

    pub fn push_front(&mut self, thread: crate::tasks::ThreadHandle) {
        // High priority / immediate return: place at the local floor.
        {
            let mut g = thread.lock();
            g.vruntime = MIN_VRUNTIME.load(AtomicOrdering::Relaxed);
        }
        let cpu = crate::smp::current_cpu_id() as usize;
        rq_push(cpu, &thread, true);
    }

    pub fn is_empty(&self) -> bool {
        self.heap.is_empty()
    }

    /// Minimum queued vruntime without popping (MIN_RUN gate probe).
    pub fn peek_vruntime(&self) -> Option<u64> {
        self.heap.peek().map(|e| e.vruntime)
    }

    pub fn len(&self) -> usize {
        self.heap.len()
    }

    /// Borrowed thread iteration for diagnostics (NMI hang dump): no
    /// allocation and no locks beyond the caller's SCHEDULER guard.
    /// Order is heap-arbitrary — diagnostic only, not scheduling order.
    pub fn iter_threads(&self) -> impl Iterator<Item = &crate::tasks::ThreadHandle> {
        self.heap.iter().map(|e| &e.thread)
    }

    /// Retains only the elements specified by the predicate.
    pub fn retain<F>(&mut self, mut f: F)
    where
        F: FnMut(&crate::tasks::ThreadHandle) -> bool,
    {
        let entries: Vec<_> = self.heap.drain().filter(|e| f(&e.thread)).collect();
        self.heap = BinaryHeap::from(entries);
    }

    /// Returns a cloned snapshot vector of threads for diagnostic invariants.
    pub fn to_vec(&self) -> Vec<crate::tasks::ThreadHandle> {
        self.heap.iter().map(|e| e.thread.clone()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tasks::Process;
    use crate::arch::sync::spinlock::SpinLock;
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
    fn test_runqueue_minheap_order() {
        let mut rq = SchedRunQueue::new();
        rq.enqueue(mk_thread(1, 0, 500));
        rq.enqueue(mk_thread(2, 0, 100));
        rq.enqueue(mk_thread(3, 0, 300));
        assert_eq!(rq.len(), 3);
        assert_eq!(rq.pick_next().unwrap().id, 2, "smallest vruntime pops first");
        assert_eq!(rq.pick_next().unwrap().id, 3);
        assert_eq!(rq.pick_next().unwrap().id, 1);
        assert!(rq.is_empty());
    }

    #[test_case]
    fn test_runqueue_min_vruntime_drips() {
        let mut rq = SchedRunQueue::new();
        rq.enqueue(mk_thread(1, 0, 0));
        rq.enqueue(mk_thread(2, 0, 200));
        rq.pick_next();
        assert_eq!(rq.min_vruntime, 0);
        rq.pick_next();
        assert_eq!(rq.min_vruntime, 200, "min_vruntime tracks highest vruntime picked");
    }

    #[test_case]
    fn test_enqueue_normalizes_against_min() {
        let mut rq = SchedRunQueue::new();
        rq.enqueue(mk_thread(1, 0, 1000));
        assert_eq!(rq.pick_next().unwrap().id, 1);
        // A new thread with vruntime=0 is promoted to min_vruntime for heap order,
        // so it pops ahead of an existing thread parked at min_vruntime.
        rq.enqueue(mk_thread(2, 0, 0));
        assert_eq!(rq.pick_next().unwrap().id, 2, "fresh thread picks next");
        assert_eq!(rq.min_vruntime, 1000, "min_vruntime stays pinned");
    }

    #[test_case]
    fn test_sched_account_utime() {
        let mut t = mk_thread(3, 0, 0);
        sched_account(&mut t, 10);
        assert_eq!(crate::tasks::thread_process(&t).lock().utime, 10);
        assert_eq!(t.lock().vruntime, (10 * 1024) / 1024, "nice=0: delta == ticks");
    }

    #[test_case]
    fn test_sched_account_nice_weight() {
        // nice=19 (weight 15): many more vruntime ticks for the same CPU time.
        let mut low = mk_thread(1, 19, 0);
        sched_account(&mut low, 10);
        assert_eq!(low.vruntime, (10 * 1024) / 15);

        // nice=-20 (weight 88761): very few vruntime ticks.
        let mut high = mk_thread(2, -20, 0);
        sched_account(&mut high, 10);
        assert_eq!(high.vruntime, (10 * 1024) / 88761);
    }

    #[test_case]
    fn test_runqueue_entry_break_ties_by_id() {
        let a = RunQueueEntry { thread: mk_thread(5, 0, 42), vruntime: 42 };
        let b = RunQueueEntry { thread: mk_thread(7, 0, 42), vruntime: 42 };
        let mut heap = BinaryHeap::new();
        heap.push(a.clone());
        heap.push(b);
        // Same vruntime: smaller thread id pops first.
        assert_eq!(heap.pop().unwrap().thread.lock().id, 5);
        assert_eq!(heap.pop().unwrap().thread.lock().id, 7);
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
    fn test_runqueue_entry_eq() {
        let a = RunQueueEntry { thread: mk_thread(1, 0, 42), vruntime: 42 };
        let b = RunQueueEntry { thread: mk_thread(1, 0, 42), vruntime: 42 };
        let c = RunQueueEntry { thread: mk_thread(2, 0, 42), vruntime: 42 };
        assert!(a == b, "same id + vruntime must be equal");
        assert!(a != c, "different id must not be equal");
    }
}
