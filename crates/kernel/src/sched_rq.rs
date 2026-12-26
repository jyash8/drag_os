//! Kernel instantiation of the generic `kernel-sched` run queue.
//!
//! The algorithms (intrusive RB tree + per-CPU queue) live in the
//! `kernel-sched` crate, generic over [`SchedNode`]. This module is the
//! kernel side of that boundary: it implements the trait for `Thread`
//! (the impl must live here -- `Thread` is a kernel type) and specializes
//! the generic queue, so every `crate::sched_rq::*` path keeps working.
//! `crate::sched_rb` is re-exported wholesale in `lib.rs`.

use crate::tasks::Thread;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicU32, Ordering};
use kernel_sched::sched_rb::{RbLinks, SchedNode};
use kernel_sync::spinlock::SpinLock;

pub use kernel_sched::sched_rq::{
    clear_wake_pending, force_state, mark_dead, on_cpu_of, pack_state, set_wake_pending, state_of,
    try_sleep, RqStats, ThreadStat, OC_OFF, OC_ON, OC_WAKE_PENDING, ST_DEAD, ST_NEW, ST_RUNNABLE,
    ST_RUNNING, ST_SLEEPING,
};

/// The run queue specialized to the kernel's thread type.
pub type PerCpuRunQueue = kernel_sched::sched_rq::PerCpuRunQueue<Thread>;

impl SchedNode for Thread {
    fn links(&self) -> &RbLinks {
        &self.rb
    }
    fn links_mut(&mut self) -> &mut RbLinks {
        &mut self.rb
    }
    fn key(&self) -> (u64, u64, u64) {
        (self.sched_deadline, self.vruntime, self.id)
    }
    fn vruntime(&self) -> u64 {
        self.vruntime
    }
    fn tid(&self) -> u64 {
        self.id
    }
    fn nice(&self) -> i32 {
        self.nice
    }
    fn sched_state(&self) -> &AtomicU32 {
        &self.sched_state
    }
    fn set_rq_self(&mut self, h: Option<Arc<SpinLock<Self>>>) {
        self.rq_self = h;
    }
    fn is_stopped(&self) -> bool {
        self.process.try_lock().map_or(false, |p| {
            p.stopped.load(Ordering::Acquire) || crate::fs::cgroup::cpu_throttled(&p.cgroup)
        })
    }
    fn weight(nice: i32) -> u64 {
        crate::sched::weight(nice)
    }
    fn slice_vruntime(nice: i32) -> u64 {
        crate::sched::slice_vruntime(nice)
    }
    fn place_entity(&mut self, floor: u64) {
        self.vruntime = crate::sched::place_entity(self.vruntime, floor, self.nice, 0);
    }
    fn grant_slice(&mut self) {
        // EEVDF slice grant: expired/absent deadline -> vruntime + one
        // slice of runtime in vruntime units at this nice.
        let slice = crate::sched::slice_vruntime(self.nice);
        if self.sched_deadline < self.vruntime {
            self.sched_deadline = self.vruntime + slice;
        }
    }
    fn min_vruntime() -> u64 {
        crate::sched::MIN_VRUNTIME.load(Ordering::Relaxed)
    }
    fn note_min_vruntime(v: u64) {
        crate::sched::note_min_vruntime(v)
    }
}
