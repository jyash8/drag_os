//! DRM sync objects — kernel-side binary + timeline signal tracking.
//!
//! Each syncobj owns one binary DmaFence (point 0) plus a map of timeline
//! points (point -> DmaFence) and a signaled-point watermark. Handles are
//! small u32 ids in a global registry, mirroring the PRIME fd registry
//! shape. Signaling a point signals every fence at or below it and bumps
//! the watermark; waiters park on the handle (PendingBlock::Syncobj) and
//! are woken via wake_syncoff_waiters, then re-check their point.

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use crate::arch::sync::spinlock::SpinLock;
use crate::drivers::linuxkpi::fence::DmaFence;

pub struct SyncObj {
    /// Binary fence (timeline point 0).
    pub fence: Arc<DmaFence>,
    /// Timeline points with an associated fence (may be unsignaled).
    pub points: BTreeMap<u64, Arc<DmaFence>>,
    /// Highest point known signaled (watermark): every point <= this is
    /// signaled whether or not it has an explicit fence entry.
    pub signaled_point: u64,
}

impl SyncObj {
    pub fn new(signaled: bool) -> Self {
        let fence = Arc::new(DmaFence::new());
        if signaled {
            fence.signal();
        }
        SyncObj { fence, points: BTreeMap::new(), signaled_point: 0 }
    }

    pub fn signal(&self) {
        self.fence.signal();
    }

    pub fn reset(&self) -> Self {
        Self::new(false)
    }

    pub fn is_signaled(&self) -> bool {
        self.fence.is_signaled()
    }

    /// Signal `point`, returning pre-existing unsignaled fences at or
    /// below it that the caller must signal AFTER dropping the syncobj
    /// lock (DmaFence::signal runs callbacks synchronously; a callback
    /// must never re-enter this lock). The fence for `point` itself is
    /// inserted already-signaled (no callbacks can exist on it yet).
    pub fn signal_point_collect(&mut self, point: u64) -> Vec<Arc<DmaFence>> {
        let mut to_signal: Vec<Arc<DmaFence>> = Vec::new();
        if point == 0 {
            to_signal.push(self.fence.clone());
            return to_signal;
        }
        if point > self.signaled_point {
            self.signaled_point = point;
        }
        for (_, f) in self.points.range_mut(..=point) {
            if !f.is_signaled() {
                to_signal.push(f.clone());
            }
        }
        let f = Arc::new(DmaFence::new());
        f.signal();
        self.points.insert(point, f);
        to_signal
    }

    /// Install `fence` at `point` (TRANSFER / sync_file import). Point 0
    /// replaces the binary fence. An already-signaled fence bumps the
    /// watermark.
    pub fn add_point(&mut self, point: u64, fence: Arc<DmaFence>) {
        if point == 0 {
            self.fence = fence;
            return;
        }
        if fence.is_signaled() && point > self.signaled_point {
            self.signaled_point = point;
        }
        self.points.insert(point, fence);
    }

    /// The fence governing `point`: the binary fence for point 0; for a
    /// timeline point, a fresh signaled fence if the watermark covers it,
    /// else the point's own fence or the next submitted point's fence.
    pub fn find_fence(&self, point: u64) -> Option<Arc<DmaFence>> {
        if point == 0 {
            return Some(self.fence.clone());
        }
        if self.signaled_point >= point {
            let f = Arc::new(DmaFence::new());
            f.signal();
            return Some(f);
        }
        if let Some(f) = self.points.get(&point) {
            return Some(f.clone());
        }
        self.points.range(point..).next().map(|(_, f)| f.clone())
    }

    pub fn is_point_signaled(&self, point: u64) -> bool {
        if point == 0 {
            // Linux: waiting on point 0 of a timeline syncobj waits on the
            // latest timeline point if the binary fence is unsignaled.
            self.fence.is_signaled()
                || self.points.values().next_back().map(|f| f.is_signaled()).unwrap_or(false)
        } else {
            self.signaled_point >= point
                || self.points.range(point..).next().map(|(_, f)| f.is_signaled()).unwrap_or(false)
        }
    }

    pub fn is_point_available(&self, point: u64) -> bool {
        if point == 0 {
            self.fence.is_signaled()
                || self.signaled_point > 0
                || !self.points.is_empty()
        } else {
            self.signaled_point >= point || self.points.range(point..).next().is_some()
        }
    }

    /// Last signaled point (or last submitted point with
    /// `last_submitted`, DRM_SYNCOBJ_QUERY_FLAG_LAST_SUBMITTED).
    pub fn query_point(&self, last_submitted: bool) -> u64 {
        if last_submitted {
            return self
                .points
                .keys()
                .next_back()
                .copied()
                .unwrap_or(0)
                .max(self.signaled_point);
        }
        let mut best = self.signaled_point;
        for (&pt, f) in &self.points {
            if f.is_signaled() {
                if pt > best {
                    best = pt;
                }
            } else {
                break;
            }
        }
        best
    }
}

static NEXT_SYNCOBJ_ID: AtomicU32 = AtomicU32::new(1);

pub static SYNCOBJS: SpinLock<BTreeMap<u32, Arc<SpinLock<SyncObj>>>> =
    SpinLock::new(BTreeMap::new());

pub fn alloc_id() -> u32 {
    // ponytail: linear probe for a free id; registry is tiny (compositor
    // holds a handful). Wraps safely on overflow via compare_exchange loop.
    loop {
        let id = NEXT_SYNCOBJ_ID.fetch_add(1, Ordering::Relaxed);
        if id != 0 && !SYNCOBJS.lock().contains_key(&id) {
            return id;
        }
    }
}
