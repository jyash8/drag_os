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
//! Wiring note: `sched::RQS` (per-CPU locks + this queue) replaces the
//! global `SCHEDULER` BinaryHeap; `tasks::SCHEDULER` remains as the
//! compatibility surface during migration (wake paths still funnel
//! through it until every dispatch site moves).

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
        // EEVDF-shaped scan in deadline order: first non-stopped entity
        // that is *eligible* (vruntime within one slice above the global
        // floor); if none is eligible, the first non-stopped entity.
        // Stopped entities stay linked for SIGCONT.
        let mut cand = self.tree.first()?;
        let mut fallback: Option<crate::sched_rb::NodePtr> = None;
        let chosen;
        loop {
            // SAFETY: cand is a live linked handle; read via data_ptr
            // without taking the thread guard (rq lock excludes writers
            // of vruntime except sched_account on the owning CPU, which
            // cannot run concurrently with this queue's lock held).
            let (stopped, vr, nice, st) = {
                let tp = unsafe { (*cand).data_ptr() };
                let g = unsafe { &*tp };
                let proc = g.process.clone();
                let stopped = proc.lock().stopped.load(core::sync::atomic::Ordering::Acquire);
                (
                    stopped,
                    g.vruntime,
                    g.nice,
                    g.sched_state.load(core::sync::atomic::Ordering::Relaxed) & 0xff,
                )
            };
            if st != ST_RUNNABLE {
                // Terminal/broken entry: DEAD (exec purge raced the
                // unlink), or any linked node whose state left
                // Runnable -- a running thread must never be linked,
                // and dispatching it here would run one kernel stack
                // on two CPUs. Erase and move on; never dispatch it.
                // Capture next BEFORE erase (erase invalidates cand
                // links). Hold `h` across the erase and clear the
                // tree self-ref only AFTER: rq_self may be the last
                // strong ref, and clearing it first drops the Thread
                // (freeing its kernel stack and allocation) under
                // erase's feet.
                // SAFETY: cand is a live linked handle (rq_self set
                // at enqueue); clone+forget nets zero on the count.
                let a = unsafe { alloc::sync::Arc::from_raw(cand) };
                let h = a.clone();
                core::mem::forget(a);
                let next = self.tree.next(cand);
                self.tree.erase(cand);
                h.lock().rq_self = None;
                match next {
                    Some(n) => {
                        cand = n;
                        continue;
                    }
                    None => {
                        chosen = fallback?;
                        break;
                    }
                }
            }
            if !stopped {
                if fallback.is_none() {
                    fallback = Some(cand);
                }
                let floor = crate::sched::MIN_VRUNTIME.load(core::sync::atomic::Ordering::Relaxed);
                if vr <= floor + crate::sched::slice_vruntime(nice) {
                    chosen = cand;
                    break;
                }
            }
            match self.tree.next(cand) {
                Some(n) => cand = n,
                None => {
                    chosen = fallback?;
                    break;
                }
            }
        }
        let vr = {
            // SAFETY: chosen is live and linked (or the recorded fallback).
            let tp = unsafe { (*chosen).data_ptr() };
            unsafe { &*tp }.vruntime
        };
        if vr > self.min_vruntime {
            self.min_vruntime = vr;
        }
        crate::sched::note_min_vruntime(vr);
        self.tree.erase(chosen);
        // SAFETY: as peek() — clone from raw without disturbing count.
        let out = unsafe {
            let a = alloc::sync::Arc::from_raw(chosen);
            let out = a.clone();
            core::mem::forget(a);
            out
        };
        // The picked task leaves the tree as RUNNING+ON: the
        // dispatching CPU path owns it from here (install sites do
        // not touch sched_state). A wake racing install sets
        // WAKE_PENDING (see enqueue), consumed at park/preempt.
        // Tree self-ref cleared: dispatch ownership moves to the
        // CPU slot/local handles from here on.
        out.lock().rq_self = None;
        force_state(&out, ST_RUNNING, OC_ON);
        Some(out)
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
