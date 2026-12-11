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

/// Wake target CPU: the waker's CPU, unless it is busy and another
/// CPU carries the idle hint with an empty RQ (`try_lock` probe) —
/// then that CPU, claimed by clearing its idle bit so racing
/// wakers spread instead of piling on (Ferrite `pick_target_cpu`
/// shape, minus affinity/P-core/`last_cpu`, which DragOS lacks).
/// Rotation after the waker (the `try_steal` precedent) picks
/// among multiple idle CPUs. Falls back to the waker on any doubt.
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
    for step in 1..ncpus {
        let cand = (waker + step) % ncpus;
        if idle_mask & (1u64 << cand) == 0 {
            continue;
        }
        let empty = match RQS[cand].try_lock() {
            Some(rq) => rq.is_empty(),
            None => false,
        };
        if !empty {
            continue;
        }
        let prev = IDLE_CPUS.fetch_and(!(1u64 << cand), AtomicOrdering::AcqRel);
        if prev & (1u64 << cand) == 0 {
            continue;
        }
        return cand;
    }
    waker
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
    fn test_runqueue_entry_eq() {
        let a = RunQueueEntry { thread: mk_thread(1, 0, 42), vruntime: 42 };
        let b = RunQueueEntry { thread: mk_thread(1, 0, 42), vruntime: 42 };
        let c = RunQueueEntry { thread: mk_thread(2, 0, 42), vruntime: 42 };
        assert!(a == b, "same id + vruntime must be equal");
        assert!(a != c, "different id must not be equal");
    }
}
