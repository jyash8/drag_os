//! Per-CPU run queue (iterative throughout).
//!
//! One `PerCpuRunQueue` per CPU. Tasks are shared `ThreadHandle`s
//! (`Arc<SpinLock<Thread>>`) — enqueue / dequeue / erase / steal
//! never allocate, never clone a Thread value, and never recurse.
//! Ordering is the intrusive RB tree in `sched_rb` keyed by
//! (vruntime, tid); the cached leftmost makes peek O(1).
//!
//! Placement mirrors Linux/Ferrite: wakeups land on the waker's CPU
//! (or the task's last CPU when idle); idle CPUs steal the minimum
//! from the busiest peer via `try_lock` (zero blocking). Stopped
//! tasks are skipped at pick time; the stop check reads through a
//! short thread guard, then the process Arc — process.lock() stays
//! innermost per AGENTS.md §1 (the thread guard is dropped first).
//!
//! Wiring note: `sched::RQS` (per-CPU locks + this queue) is the only
//! runqueue. `tasks::SCHEDULER` survives as a payload-less serialization
//! lock for wake/park seq windows (AGENTS §1 outermost) and holds no
//! queued threads.

use crate::tasks::{thread_process, ThreadHandle};
use crate::sched_rb::RbTree;

// ---- packed sched_state (Ferrite shape) ----
// Single CAS truth for task state transitions. `pending_block` remains
// as payload (park target/deadline/uaddr for selective wakes); enqueue
// eligibility is decided here, never by pending_block alone.
pub const ST_NEW: u32 = 0;
pub const ST_RUNNABLE: u32 = 1;
pub const ST_RUNNING: u32 = 2;
pub const ST_SLEEPING: u32 = 3;
/// Stopped (job control) is not modelled in the word: stopped tasks keep
/// their Runnable/Running state and pick_next skips them via the process
/// flag, as before.
pub const ST_DEAD: u32 = 5;
pub const OC_OFF: u32 = 0;
pub const OC_ON: u32 = 1;
pub const OC_WAKE_PENDING: u32 = 2;

pub const fn pack_state(st: u32, oc: u32) -> u32 {
    st | (oc << 8)
}

fn sched_state_ref(t: &ThreadHandle) -> &core::sync::atomic::AtomicU32 {
    // SAFETY: caller holds a ThreadHandle (Arc) clone for the whole
    // access, so the Thread inside the SpinLock is alive; sched_state
    // is only ever touched atomically, so there is no data race on
    // the word itself.
    unsafe { &(*t.data_ptr()).sched_state }
}

pub fn state_of(t: &ThreadHandle) -> u32 {
    sched_state_ref(t).load(core::sync::atomic::Ordering::Acquire) & 0xff
}

pub fn on_cpu_of(t: &ThreadHandle) -> u32 {
    (sched_state_ref(t).load(core::sync::atomic::Ordering::Acquire) >> 8) & 0xff
}

pub fn force_state(t: &ThreadHandle, st: u32, oc: u32) {
    sched_state_ref(t).store(pack_state(st, oc), core::sync::atomic::Ordering::Release);
}

pub fn mark_dead(t: &ThreadHandle) {
    force_state(t, ST_DEAD, OC_OFF);
}

/// Set WAKE_PENDING on a RUNNING task (the wake side of the packed
/// word): the owner CPU consumes it at its next tick park/preempt
/// check and resumes in place instead of sleeping. Used by exec
/// purge for a running sibling: combined with `purge_killed`, the
/// tick's WP consumption clears any mid-park pending_block so the
/// thread reaches its resume boundary (and dies there) instead of
/// parking into a wait queue nobody will wake again. No-op unless
/// RUNNING without WP already.
pub fn set_wake_pending(t: &ThreadHandle) {
    let cell = sched_state_ref(t);
    let mut cur = cell.load(core::sync::atomic::Ordering::Acquire);
    loop {
        if (cur & 0xff) != ST_RUNNING || ((cur >> 8) & 0xff) == OC_WAKE_PENDING {
            return;
        }
        match cell.compare_exchange_weak(
            cur,
            pack_state(ST_RUNNING, OC_WAKE_PENDING),
            core::sync::atomic::Ordering::AcqRel,
            core::sync::atomic::Ordering::Acquire,
        ) {
            Ok(_) => return,
            Err(v) => cur = v,
        }
    }
}

/// Clear a pending wake (WAKE_PENDING -> ON), preserving task state.
/// Used when a wake lands while the task is running: the park branch
/// consumes it to skip parking, resume arms clear it on immediate
/// resume, and preempt-enqueue clears it by transitioning to Runnable.
pub fn clear_wake_pending(t: &ThreadHandle) {
    let cell = sched_state_ref(t);
    let mut cur = cell.load(core::sync::atomic::Ordering::Acquire);
    loop {
        if (cur >> 8) & 0xff != OC_WAKE_PENDING {
            return;
        }
        let next = pack_state(cur & 0xff, OC_ON);
        match cell.compare_exchange_weak(
            cur,
            next,
            core::sync::atomic::Ordering::AcqRel,
            core::sync::atomic::Ordering::Acquire,
        ) {
            Ok(_) => return,
            Err(v) => cur = v,
        }
    }
}

/// Atomically transition a RUNNING task to SLEEPING for parking.
/// Returns: 0 = slept (CAS won), 1 = raced wake (WAKE_PENDING set:
/// caller resumes in place), 2 = already Runnable/Sleeping (a waker
/// linked it; caller falls through to normal dispatch). The CAS
/// loop closes the window where a plain force_state store would
/// wipe a WAKE_PENDING bit set by a racing wake after the check.
pub fn try_sleep(t: &ThreadHandle) -> u8 {
    let cell = sched_state_ref(t);
    let mut cur = cell.load(core::sync::atomic::Ordering::Acquire);
    loop {
        let st = cur & 0xff;
        let oc = (cur >> 8) & 0xff;
        match st {
            ST_RUNNING if oc == OC_WAKE_PENDING => return 1,
            ST_RUNNING => {
                match cell.compare_exchange_weak(
                    cur,
                    pack_state(ST_SLEEPING, OC_OFF),
                    core::sync::atomic::Ordering::AcqRel,
                    core::sync::atomic::Ordering::Acquire,
                ) {
                    Ok(_) => return 0,
                    Err(v) => cur = v,
                }
            }
            ST_DEAD => return 1,
            _ => return 2,
        }
    }
}


/// Virtual prev candidate for merge-pick (see pick_next_prev):
/// key fields snapshotted + refreshed under the Thread lock.
struct PrevCand {
    handle: ThreadHandle,
    key: (u64, u64, u64),
    vr: u64,
    nice: i32,
    stopped: bool,
}

enum Chosen {
    Tree(crate::sched_rb::NodePtr),
    PrevCand(PrevCand),
}

pub struct PerCpuRunQueue {
    tree: RbTree,
    pub min_vruntime: u64,
}

impl PerCpuRunQueue {
    pub const fn new() -> PerCpuRunQueue {
        PerCpuRunQueue { tree: RbTree::new(), min_vruntime: 0 }
    }

    pub fn len(&self) -> usize {
        self.tree.len()
    }
    pub fn is_empty(&self) -> bool {
        self.tree.is_empty()
    }

    /// Enqueue `t` with vruntime normalized to at least the queue floor
    /// (Linux place_entity). Iterative insert; caller holds the rq lock.
    /// Caller must hold a strong handle for the whole linkage (the
    /// tree stores the raw handle pointer).
    pub fn enqueue(&mut self, t: &ThreadHandle, preempt: bool) {
        let node = alloc::sync::Arc::as_ptr(t);
        // Single-owner gate on the packed sched_state word (Ferrite
        // wake() CAS): exactly one caller transitions the task to
        // Runnable and links it; everyone else returns. `preempt`
        // distinguishes schedule-out of a RUNNING task (tick/idle
        // requeue: Running->Runnable, always links) from a wake
        // (Sleeping/New->Runnable links; Running->sets WAKE_PENDING
        // instead of linking a second time).
        let cell = sched_state_ref(t);
        let mut cur = cell.load(core::sync::atomic::Ordering::Acquire);
        loop {
            let st = cur & 0xff;
            let oc = (cur >> 8) & 0xff;
            let target = match st {
                ST_NEW | ST_SLEEPING => Some(pack_state(ST_RUNNABLE, OC_OFF)),
                ST_RUNNING if preempt => Some(pack_state(ST_RUNNABLE, OC_OFF)),
                ST_RUNNING if oc != OC_WAKE_PENDING => {
                    // Wake while running: flag it for the owner CPU to
                    // consume at park/preempt time; never link twice.
                    match cell.compare_exchange_weak(
                        cur,
                        pack_state(ST_RUNNING, OC_WAKE_PENDING),
                        core::sync::atomic::Ordering::AcqRel,
                        core::sync::atomic::Ordering::Acquire,
                    ) {
                        Ok(_) => return,
                        Err(v) => {
                            cur = v;
                            continue;
                        }
                    }
                }
                // RUNNABLE (already queued), RUNNING+WAKE_PENDING
                // (wake already signalled), DEAD: not ours to link.
                _ => {
                    // TEMP-DIAG: a PREEMPT enqueue (schedule-out of the
                    // running thread) must always win the CAS. Finding
                    // RUNNABLE here means state/tree disagreement (the
                    // thread is linked elsewhere or was never unlinked)
                    // -- the lost-runnable shape behind the mid-syscall
                    // freezes. Log tid+state to identify the thread.
                    #[cfg(feature = "diag")]
                    if preempt && st == ST_RUNNABLE {
                        static N: core::sync::atomic::AtomicU32 =
                            core::sync::atomic::AtomicU32::new(0);
                        if N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 16 {
                            let tid = t.lock().id;
                            crate::dprintln!(
                                "[rqdiag] preempt-enqueue drop tid={} state={} oc={} tree_contains={}",
                                tid,
                                st,
                                oc,
                                self.tree.contains(node)
                            );
                        }
                    }
                    return;
                }
            };
            match cell.compare_exchange_weak(
                cur,
                target.unwrap(),
                core::sync::atomic::Ordering::AcqRel,
                core::sync::atomic::Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(v) => cur = v,
            }
        }
        if self.tree.contains(node) {
            // Unreachable under the CAS discipline (linked anywhere
            // would imply state was Runnable). Belt-and-suspenders:
            // the task is queued exactly once, matching Runnable.
            return;
        }
        {
            let mut g = t.lock();
            // Lag floor (Ferrite): clamp to global floor minus one
            // slice (and never below this queue's own floor).
            let slice = (4 * 1024) / crate::sched::weight(g.nice).max(1);
            let lag_floor = crate::sched::MIN_VRUNTIME
                .load(core::sync::atomic::Ordering::Relaxed)
                .saturating_sub(slice)
                .max(self.min_vruntime.saturating_sub(slice));
            if g.vruntime < lag_floor {
                g.vruntime = lag_floor;
            }
            // EEVDF slice grant: expired/absent deadline -> vruntime +
            // one slice (4ms of runtime in vruntime units at this nice).
            if g.sched_deadline < g.vruntime {
                g.sched_deadline = g.vruntime + slice;
            }
            // Tree self-reference: the intrusive node must keep the
            // Thread alive while linked (raw NodePtr otherwise).
            g.rq_self = Some(t.clone());
            // Owning-tree tag (see RbLinks.owner): remove() on other
            // CPUs' queues must not erase this node from their trees.
            g.rb.owner = &self.tree as *const _ as u64;
        }
        debug_assert!(
            alloc::sync::Arc::strong_count(t) >= 2,
            "rq enqueue without a second strong ref (tree self-ref missing?)"
        );
        // SAFETY: caller holds the rq lock and a live handle clone for
        // the linkage duration (same contract as sched_rb::insert).
        unsafe { self.tree.insert(node) };
    }

    /// Non-consuming O(1) peek at the cached leftmost (dispatch candidate).
    pub fn peek(&self) -> Option<ThreadHandle> {
        self.tree.first().map(|p| unsafe {
            // SAFETY: clone + forget nets zero on the strong count; the
            // queue's own linkage keeps the allocation alive.
            let a = alloc::sync::Arc::from_raw(p);
            let out = a.clone();
            core::mem::forget(a);
            out
        })
    }

    /// THE dispatch pick. Walk from the leftmost upward, skipping
    /// threads whose process is stopped (SIGTSTP/SIGSTOP): they stay
    /// linked and become dispatchable again when SIGCONT clears the
    /// flag — a stopped leftmost must not block runnable threads
    /// behind it. Returns the picked handle, erased from the tree.
    pub fn pick_next(&mut self) -> Option<ThreadHandle> {
        self.pick_next_prev(None)
    }

    /// Pick with an in-place prev candidate (Ferrite compete-in-place
    /// shape): `prev` competes WITHOUT being linked -- a virtual
    /// candidate merged into the tree walk by (deadline, vruntime,
    /// id) key order under the same eligibility/fallback rules.
    /// Its key is refreshed in the snapshot (lag clamp + deadline
    /// grant, mirror of enqueue): a stale deadline on a repeatedly
    /// winning prev is a permanent livelock under the
    /// deadline-primary key (v80). If `prev` is already linked in
    /// THIS tree it competes in-tree via the prev_node path.
    /// Other Running linked nodes are SKIPPED, never erased.
    /// DEAD nodes erase. Caller holds the rq lock and guarantees
    /// prev is this CPU's current with frame saved + vruntime
    /// accounted (or None).
    pub fn pick_next_prev(&mut self, prev: Option<&ThreadHandle>) -> Option<ThreadHandle> {
        // TEMP-DIAG (prev-compete bisect): enter+exit for first calls.
        // Gated under `diag`: the fetch_add runs on EVERY pick and the
        // prints take blocking Thread locks under the RQ lock.
        #[cfg(feature = "diag")]
        let (diag_seq, diag_on, diag_len0) = {
            static NP2: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
            let seq = NP2.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            (seq, seq < 60, self.tree.len())
        };
        #[cfg(feature = "diag")]
        if diag_on {
            crate::dprintln!(
                "[pickprev] enter seq={} prev_present={} prev_tid={} tree_len={} in_tree={}",
                diag_seq,
                prev.is_some(),
                prev.map(|t| t.lock().id as i64).unwrap_or(-1),
                self.tree.len(),
                prev.map(|t| {
                    let g = t.lock();
                    g.rb.in_tree
                })
                .unwrap_or(false)
            );
        }
        let mut prev_node: Option<crate::sched_rb::NodePtr> = None;
        let mut virt: Option<PrevCand> = None;
        if let Some(t) = prev {
            let node = alloc::sync::Arc::as_ptr(t);
            let mine = &self.tree as *const _ as u64;
            // One Thread-hold read: membership + key fields.
            let (in_tree_mine, in_tree_other) = {
                let g = t.lock();
                (
                    g.rb.in_tree && g.rb.owner == mine,
                    g.rb.in_tree && g.rb.owner != mine,
                )
            };
            if state_of(t) == ST_RUNNING && in_tree_mine {
                // Already linked in this tree: compete in-tree.
                prev_node = Some(node);
            } else if state_of(t) == ST_RUNNING && !in_tree_other {
                // Virtual candidate: refresh key (mirror enqueue),
                // then snapshot. Refresh is load-bearing: without
                // the deadline grant a winning prev's stale
                // deadline keeps it leftmost forever (v80).
                let (key, vr, nice, proc) = {
                    let mut g = t.lock();
                    let slice = (4 * 1024) / crate::sched::weight(g.nice).max(1);
                    let lag_floor = crate::sched::MIN_VRUNTIME
                        .load(core::sync::atomic::Ordering::Relaxed)
                        .saturating_sub(slice)
                        .max(self.min_vruntime.saturating_sub(slice));
                    if g.vruntime < lag_floor {
                        g.vruntime = lag_floor;
                    }
                    if g.sched_deadline < g.vruntime {
                        g.sched_deadline = g.vruntime + slice;
                    }
                    (
                        (g.sched_deadline, g.vruntime, g.id),
                        g.vruntime,
                        g.nice,
                        g.process.clone(),
                    )
                };
                let stopped = proc.try_lock().map_or(false, |p| p.stopped.load(core::sync::atomic::Ordering::Acquire));
                virt = Some(PrevCand {
                    handle: t.clone(),
                    key,
                    vr,
                    nice,
                    stopped,
                });
            } else {
                // Non-Running prev, or linked in another tree while
                // running here: not a candidate in this tree.
                #[cfg(feature = "diag")]
                {
                    static NVP: core::sync::atomic::AtomicU32 =
                        core::sync::atomic::AtomicU32::new(0);
                    if NVP.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 8 {
                        crate::dprintln!(
                            "[pickprev-vnone] tid={} state={} in_tree_mine={} in_tree_other={}",
                            t.lock().id,
                            state_of(t),
                            in_tree_mine,
                            in_tree_other
                        );
                    }
                }
            }
        }
        let out = self.pick_next_inner(virt, prev_node);
        #[cfg(feature = "diag")]
        if diag_on {
            crate::dprintln!(
                "[pickprev] exit seq={} chosen_tid={} tree_len={}",
                diag_seq,
                out.as_ref().map(|t| t.lock().id as i64).unwrap_or(-1),
                self.tree.len()
            );
        }
        // TEMP-DIAG: virtual prev won over a nonempty tree (livelock
        // signature): print both keys + first tree node's state.
        #[cfg(feature = "diag")]
        if let Some(t) = prev {
            let won = out.as_ref().map(|o| alloc::sync::Arc::ptr_eq(o, t)).unwrap_or(false);
            if won && diag_len0 >= 1 && t.lock().id >= 90 {
                static NPW: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                if NPW.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 16 {
                    let pg = t.lock();
                    let first_desc = match self.tree.first() {
                        Some(c) => {
                            let tp = unsafe { (*c).data_ptr() };
                            let g = unsafe { &*tp };
                            alloc::format!(
                                "first=(dl{},vr{},tid{},st{})",
                                g.sched_deadline, g.vruntime, g.id,
                                g.sched_state.load(core::sync::atomic::Ordering::Relaxed) & 0xff
                            )
                        }
                        None => alloc::string::String::from("first=None"),
                    };
                    crate::dprintln!(
                        "[prevwin] tid={} len0={} prev_key=(dl{},vr{}) {}",
                        pg.id, diag_len0, pg.sched_deadline, pg.vruntime, first_desc
                    );
                }
            }
        }
        // TEMP-DIAG: spinner pick outcomes.
        #[cfg(feature = "diag")]
        if matches!(prev.map(|t| t.lock().id), Some(i) if i >= 90) && diag_len0 >= 1 {
            static NP90: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
            if NP90.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 16 {
                crate::dprintln!(
                    "[pick90] len0={} chosen_tid={} prev_state={}",
                    diag_len0,
                    out.as_ref().map(|t| t.lock().id as i64).unwrap_or(-1),
                    prev.map(|t| t.lock().sched_state.load(core::sync::atomic::Ordering::Relaxed) & 0xff).unwrap_or(99)
                );
            }
        }
        out
    }

    fn pick_next_inner(
        &mut self,
        mut virt: Option<PrevCand>,
        prev_node: Option<crate::sched_rb::NodePtr>,
    ) -> Option<ThreadHandle> {
        // EEVDF-shaped merged scan in (deadline, vruntime, tid) order:
        // first non-stopped entity (tree node or virtual prev) that is
        // *eligible* (vruntime within one slice above the global
        // floor); if none is eligible, the first non-stopped entity.
        // Stopped entities stay linked for SIGCONT (virtual prev is
        // consumed silently: it remains this CPU's current).
        let mut cand_opt = self.tree.first();
        let mut fallback: Option<Chosen> = None;
        let mut chosen_opt: Option<Chosen> = None;
        'outer: loop {
            // Virtual prev evaluation point: whenever its key is
            // earlier than the current tree candidate (or tree done).
            if let Some(v) = virt.as_ref() {
                let take_virt = match cand_opt {
                    None => true,
                    Some(c) => {
                        // SAFETY: c is a live linked handle.
                        let tp = unsafe { (*c).data_ptr() };
                        let g = unsafe { &*tp };
                        v.key < (g.sched_deadline, g.vruntime, g.id)
                    }
                };
                if take_virt {
                    let v = virt.take().unwrap();
                    if !v.stopped {
                        let floor = crate::sched::MIN_VRUNTIME
                            .load(core::sync::atomic::Ordering::Relaxed);
                        if v.vr <= floor + crate::sched::slice_vruntime(v.nice) {
                            chosen_opt = Some(Chosen::PrevCand(v));
                            break 'outer;
                        }
                        if fallback.is_none() {
                            fallback = Some(Chosen::PrevCand(v));
                        }
                    }
                    continue 'outer;
                }
            }
            let cand = match cand_opt {
                Some(c) => c,
                None => break 'outer,
            };
            // SAFETY: cand is a live linked handle; read via data_ptr
            // without taking the thread guard (rq lock excludes writers
            // of vruntime except sched_account on the owning CPU, which
            // cannot run concurrently with this queue's lock held).
            let (stopped, vr, nice, st) = {
                let tp = unsafe { (*cand).data_ptr() };
                let g = unsafe { &*tp };
                let proc = g.process.clone();
                let stopped = proc.try_lock().map_or(false, |p| p.stopped.load(core::sync::atomic::Ordering::Acquire));
                (
                    stopped,
                    g.vruntime,
                    g.nice,
                    g.sched_state.load(core::sync::atomic::Ordering::Relaxed) & 0xff,
                )
            };
            // In-tree prev competes only when RUNNING (prev_node path).
            if st != ST_RUNNABLE && !(st == ST_RUNNING && prev_node == Some(cand)) {
                if st == ST_RUNNING {
                    // TEMP-DIAG: name the linked+Running node (bisect).
                    #[cfg(feature = "diag")]
                    {
                        static NSKIP: core::sync::atomic::AtomicU32 =
                            core::sync::atomic::AtomicU32::new(0);
                        if NSKIP.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 24 {
                            let tp = unsafe { (*cand).data_ptr() };
                            let g = unsafe { &*tp };
                            crate::dprintln!(
                                "[skip-running] tid={} vr={} tree_len={} prev_match={}",
                                g.id,
                                g.vruntime,
                                self.tree.len(),
                                prev_node == Some(cand)
                            );
                        }
                    }
                    // A peer's linked-but-running prev (or a stale
                    // Running link): skip WITHOUT erasing (see the
                    // holder-starvation note; merge-pick makes this
                    // unreachable once linked==(Runnable,OFF) holds).
                    cand_opt = self.tree.next(cand);
                    continue 'outer;
                }
                // Terminal/broken entry: erase and move on; never
                // dispatch it. Capture next BEFORE erase; hold `h`
                // across the erase (rq_self may be the last ref).
                // SAFETY: cand is a live linked handle (rq_self set
                // at enqueue); clone+forget nets zero on the count.
                let a = unsafe { alloc::sync::Arc::from_raw(cand) };
                let h = a.clone();
                core::mem::forget(a);
                let next = self.tree.next(cand);
                self.tree.erase(cand);
                h.lock().rq_self = None;
                cand_opt = next;
                continue 'outer;
            }
            if !stopped {
                if fallback.is_none() {
                    fallback = Some(Chosen::Tree(cand));
                }
                let floor = crate::sched::MIN_VRUNTIME.load(core::sync::atomic::Ordering::Relaxed);
                if vr <= floor + crate::sched::slice_vruntime(nice) {
                    chosen_opt = Some(Chosen::Tree(cand));
                    break 'outer;
                }
            }
            cand_opt = self.tree.next(cand);
        }
        let chosen = match chosen_opt.or(fallback) {
            Some(c) => c,
            None => return None,
        };
        match chosen {
            Chosen::Tree(chosen_node) => {
                let vr = {
                    // SAFETY: chosen is live and linked (or fallback).
                    let tp = unsafe { (*chosen_node).data_ptr() };
                    unsafe { &*tp }.vruntime
                };
                if vr > self.min_vruntime {
                    self.min_vruntime = vr;
                }
                crate::sched::note_min_vruntime(vr);
                self.tree.erase(chosen_node);
                // SAFETY: as peek() — clone from raw without disturbing count.
                let out = unsafe {
                    let a = alloc::sync::Arc::from_raw(chosen_node);
                    let out = a.clone();
                    core::mem::forget(a);
                    out
                };
                // The picked task leaves the tree as RUNNING+ON.
                // A wake racing install sets WAKE_PENDING (see
                // enqueue), consumed at park/preempt. Tree self-ref
                // cleared: dispatch ownership moves to the CPU slot.
                out.lock().rq_self = None;
                force_state(&out, ST_RUNNING, OC_ON);
                Some(out)
            }
            Chosen::PrevCand(p) => {
                // Virtual prev won: still RUNNING+ON and unlinked on
                // this CPU -- no erase, no force_state (preserve a
                // racing WAKE_PENDING), no rq_self churn.
                if p.vr > self.min_vruntime {
                    self.min_vruntime = p.vr;
                }
                crate::sched::note_min_vruntime(p.vr);
                Some(p.handle)
            }
        }
    }

    /// Erase a specific linked thread and mark it Dead (exec purge /
    /// exit paths). Iterative.
    pub fn remove(&mut self, t: &ThreadHandle) {
        // Owner check FIRST: erase() keys off the node's GLOBAL
        // in_tree flag, so calling it on a tree that does not own the
        // node (purge loops all CPUs) splices the node's real links
        // into THIS tree and underflows this tree's len -- corrupting
        // both trees (link cycles, len wrap -> collect_nodes
        // capacity-overflow panic). contains() cannot express this
        // (it reads the same global flag); the owner tag set at
        // enqueue is the membership proof.
        let node = alloc::sync::Arc::as_ptr(t);
        let mine = {
            let g = t.lock();
            g.rb.in_tree && g.rb.owner == (&self.tree as *const _ as u64)
        };
        if mine {
            self.tree.erase(node);
            // Clear the tree self-ref only on the tree that actually
            // unlinked it (still-linked nodes keep their keepalive).
            t.lock().rq_self = None;
        }
        // NOTE: no mark_dead here. The caller (exec purge) decides:
        // a sibling RUNNING on another CPU must not be marked Dead
        // mid-syscall (tick-time exit would leak its raw locks);
        // purge gives it boundary death instead.
    }

    /// Steal the minimum from this (locked) queue for an idle peer:
    /// same stopped-skip rule as pick_next.
    pub fn steal_min(&mut self) -> Option<ThreadHandle> {
        self.pick_next()
    }

    /// Invariant probe for tests/diagnostics: tree is a valid RB tree
    /// with the cached leftmost equal to the true minimum.
    pub fn debug_validate(&self) -> bool {
        self.tree.debug_validate()
    }

    /// TEMP-DIAG: snapshot of linked handles (thread-state dump).
    pub fn snapshot_handles(&self) -> alloc::vec::Vec<ThreadHandle> {
        self.tree
            .collect_nodes()
            .into_iter()
            .map(|p| unsafe {
                let a = alloc::sync::Arc::from_raw(p);
                let out = a.clone();
                core::mem::forget(a);
                out
            })
            .collect()
    }
}
