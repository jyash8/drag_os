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
    pub fn enqueue(&mut self, t: &ThreadHandle) {
        let node = alloc::sync::Arc::as_ptr(t);
        // Cross-CPU single-owner guard: racing wakers on DIFFERENT
        // CPUs both call wake_to_local -> rq_push into their own
        // queues; the per-queue contains() below cannot see the
        // other queue, so the intrusive node would link into two
        // trees. The atomic queued flag (Ferrite Task.state CAS
        // shape) admits exactly one winner system-wide.
        let tp = unsafe { (*node).data_ptr() };
        let qflag = unsafe { &(*tp).queued };
        if qflag.swap(true, core::sync::atomic::Ordering::AcqRel) {
            return;
        }
        if self.tree.contains(node) {
            // Should be unreachable under the flag discipline;
            // keep the tree guard as belt-and-suspenders.
            qflag.store(false, core::sync::atomic::Ordering::Release);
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
        }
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
            let (stopped, vr, nice) = {
                let tp = unsafe { (*cand).data_ptr() };
                let g = unsafe { &*tp };
                let proc = g.process.clone();
                let stopped = proc.lock().stopped.load(core::sync::atomic::Ordering::Acquire);
                (stopped, g.vruntime, g.nice)
            };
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
        // SAFETY: chosen is live (clone made below from the same raw
        // handle); clearing the queued flag admits a future enqueue
        // once this dispatch is installed.
        unsafe { &*((*chosen).data_ptr()) }.queued.store(false, core::sync::atomic::Ordering::Release);
        // SAFETY: as peek() — clone from raw without disturbing count.
        Some(unsafe {
            let a = alloc::sync::Arc::from_raw(chosen);
            let out = a.clone();
            core::mem::forget(a);
            out
        })
    }

    /// Erase a specific linked thread (sleep/exit path). Iterative.
    pub fn remove(&mut self, t: &ThreadHandle) {
        self.tree.erase(alloc::sync::Arc::as_ptr(t));
        unsafe { &*t.data_ptr() }.queued.store(false, core::sync::atomic::Ordering::Release);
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
