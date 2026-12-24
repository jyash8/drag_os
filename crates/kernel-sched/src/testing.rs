//! Test double for the generic scheduler code: a minimal node type
//! implementing [`SchedNode`] with plain in-memory fields.

use crate::sched_rb::{RbLinks, SchedNode};
use alloc::sync::Arc;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use kernel_sync::spinlock::SpinLock;

/// Global placement floor for the mock (mirrors `sched::MIN_VRUNTIME`).
pub static TEST_MIN_VRUNTIME: AtomicU64 = AtomicU64::new(0);

/// One slice of vruntime at the mock's fixed nice 0.
pub const TEST_SLICE: u64 = 1_000_000;

pub struct TestNode {
    pub id: u64,
    pub vruntime: u64,
    pub deadline: u64,
    pub rb: RbLinks,
    pub rq_self: Option<Arc<SpinLock<TestNode>>>,
    pub sched_state: AtomicU32,
    pub stopped: bool,
}

impl TestNode {
    pub fn new(id: u64, vruntime: u64) -> Arc<SpinLock<TestNode>> {
        Arc::new(SpinLock::new(TestNode {
            id,
            vruntime,
            deadline: 0,
            rb: RbLinks::new(),
            rq_self: None,
            sched_state: AtomicU32::new(0),
            stopped: false,
        }))
    }
}

/// A stand-in for the kernel's `ThreadHandle`.
pub fn handle(id: u64, vruntime: u64) -> Arc<SpinLock<TestNode>> {
    TestNode::new(id, vruntime)
}

/// `(vruntime, id)` ordering key used by the test oracles.
pub fn key_of(h: &Arc<SpinLock<TestNode>>) -> (u64, u64) {
    let g = h.lock();
    (g.vruntime, g.id)
}

/// `Arc` pointer as the intrusive node pointer.
pub fn node_of(h: &Arc<SpinLock<TestNode>>) -> *const SpinLock<TestNode> {
    Arc::as_ptr(h)
}

impl SchedNode for TestNode {
    fn links(&self) -> &RbLinks {
        &self.rb
    }
    fn links_mut(&mut self) -> &mut RbLinks {
        &mut self.rb
    }
    fn key(&self) -> (u64, u64, u64) {
        (self.deadline, self.vruntime, self.id)
    }
    fn vruntime(&self) -> u64 {
        self.vruntime
    }
    fn tid(&self) -> u64 {
        self.id
    }
    fn nice(&self) -> i32 {
        0
    }
    fn sched_state(&self) -> &AtomicU32 {
        &self.sched_state
    }
    fn set_rq_self(&mut self, h: Option<Arc<SpinLock<Self>>>) {
        self.rq_self = h;
    }
    fn is_stopped(&self) -> bool {
        self.stopped
    }
    fn weight(_nice: i32) -> u64 {
        1024
    }
    fn slice_vruntime(_nice: i32) -> u64 {
        TEST_SLICE
    }
    fn place_entity(&mut self, floor: u64) {
        let f = floor.saturating_sub(TEST_SLICE);
        self.vruntime = self.vruntime.max(f);
    }
    fn grant_slice(&mut self) {
        if self.deadline < self.vruntime {
            self.deadline = self.vruntime + TEST_SLICE;
        }
    }
    fn min_vruntime() -> u64 {
        TEST_MIN_VRUNTIME.load(Ordering::Relaxed)
    }
    fn note_min_vruntime(v: u64) {
        TEST_MIN_VRUNTIME.fetch_max(v, Ordering::Relaxed);
    }
}
