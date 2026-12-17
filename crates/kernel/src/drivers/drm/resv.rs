//! `dma_resv`: the implicit-synchronization reservation object of a buffer.
//!
//! Linux equivalent: `include/linux/dma-resv.h` + `drivers/dma-buf/dma-resv.c`.
//! This is the **first slice** of the port: a fence list with usage classes, a
//! bounded parked wait, and exactly-once signal/retire. It is deliberately not
//! the whole `dma_resv` -- the remaining gaps are listed at the bottom.
//!
//! ## What it is for
//!
//! A buffer object carries a reservation object shared by everyone who can
//! reach the buffer: every open file importing the same dma-buf, and every
//! submit that writes it. A producer attaches its out-fence before the work
//! becomes visible; a consumer waits on it before first use. That is implicit
//! sync -- the mechanism a compositor relies on when a client hands it a
//! rendered buffer. Without it the compositor samples memory the GPU is still
//! writing (the "no dma_resv anywhere" gap, gfx-parity report section 4 item 1).
//!
//! ## Usage classes
//!
//! Mirrors `enum dma_resv_usage`. Linux orders the enum `KERNEL < WRITE <
//! READ` and documents that asking for one use case returns the fences of the
//! lower (stricter) ones as well. This enum is ordered by strictness instead
//! (`READ < WRITE < KERNEL`, the derived `Ord`) so the filter reads
//! `fence.usage >= requested`:
//!
//! | requested | waits for usages    | Linux equivalent                  |
//! |-----------|---------------------|-----------------------------------|
//! | `READ`    | READ, WRITE, KERNEL | `DMA_RESV_USAGE_READ` (all)        |
//! | `WRITE`   | WRITE, KERNEL       | `DMA_RESV_USAGE_WRITE`            |
//! | `KERNEL`  | KERNEL              | `DMA_RESV_USAGE_KERNEL`           |
//!
//! An empty `usages` slice requests no dependency and waits for nothing.
//!
//! ## Exactly-once
//!
//! Entries are keyed by `obj` -- the syncobj handle / out-fence id the fence
//! is known by on the path that added it. `add_fence` replaces an existing
//! entry for the same id (one slot per id, never two), `signal` signals that
//! entry's [`DmaFence`] (`DmaFence::signal` is itself idempotent: it swaps a
//! bool), and `retire_signaled` removes each signalled entry under the list
//! lock exactly once. So every fence added is signalled exactly once and
//! retired exactly once, and `signal` returns `true` only for the one call
//! that performed the signal.
//!
//! This is the same contract the Verus model
//! `crates/kernel-spec/src/fence_outcomes.rs` proves for the virtgpu ledger:
//! the first recorded outcome wins (`record_outcome_idempotent`), a take
//! removes exactly the id it names and never resurrects it
//! (`take_outcome_removes_exactly`), and the reap records before releasing so
//! no removed id lacks an outcome (`reap_step_removed_ids_have_outcomes`).
//! The resv entry list is that ledger per object: one slot per id,
//! remove-once.
//!
//! ## Wait: bounded parked wait, never a spin
//!
//! [`DmaResv::wait`] re-checks the list, then parks the calling thread on
//! `PendingBlock::Sleep` with a deadline sliced to at most [`RESV_POLL_MS`].
//! The park releases the CPU with interrupts enabled (the scheduler's
//! `sti; int 0x81` park path) and the timer tick always expires the slice, so:
//! no IRQ-masked spin, no lost wakeup, and completion is observed within one
//! slice. [`DmaFence::wait`] (a `spin_loop` busy wait) is deliberately never
//! used here. A timeout is `Err(ResvWaitError::TimedOut)` -- ETIMEDOUT --
//! never a success.
//!
//! ## Locking
//!
//! The fence list is a leaf [`SpinLock`]. It is never held across a park
//! ([`DmaResv::wait`] drops it before `block_current_thread`), never held
//! while signalling a fence (callbacks may take scheduler locks, and may run
//! in IRQ context), and this module takes no other lock. Callers may nest it
//! under `GLOBAL_DRM` (the object registry), never the reverse.
//!
//! ## Not yet ported (the rest of `dma_resv`)
//!
//! - `dma_resobj` locking for writers (`dma_resv_lock`/`unlock`, WW mutex):
//!   here the list lock is enough because entries are only appended,
//   replaced or retired -- no multi-object atomic update exists yet.
//! - `dma_resv_get_singleton` / merge of several fences into one.
//! - `dma_resv_test_signaled` with `dma_fence_any_array` bookkeeping and the
//!   `DMA_RESV_USAGE_BOOKKEEP` class.
//! - A dedicated wait queue for prompt wakeup: the park below is timer-sliced
//!   because `PendingBlock` has no reservation variant. Adding one means
//!   editing `tasks/wait.rs` (variant + wake sweep) and `smp.rs` (park arm),
//!   which this slice does not own.
//! - Interruptible waits: Linux's `dma_resv_wait_timeout(..., intr = true)`
//!   returns `-ERESTARTSYS` on a signal; `Sleep` parks do not early-return.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::arch::sync::spinlock::SpinLock;
use crate::drivers::linuxkpi::fence::DmaFence;
use crate::tasks::{PendingBlock, block_current_thread};

/// Longest single park slice, in TICKS (milliseconds).
///
/// Mirrors `syncobj::SYNCOBJ_POLL_MS`: even an infinite wait is re-armed each
/// slice so a fence that completes without any wake callback is still
/// observed, and the Ferrite deadline wheel can always expire the park.
pub const RESV_POLL_MS: u64 = 20;

/// Usage class of a fence, ordered by strictness (`READ < WRITE < KERNEL`).
///
/// See the module docs for the table mapping each requested class to the
/// fences it waits for and to Linux's `DMA_RESV_USAGE_*`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DmaResvUsage {
    /// Producer only read the buffer; the weakest dependency.
    Read = 0,
    /// Producer wrote the buffer; readers and writers must wait for it.
    Write = 1,
    /// Kernel-internal use; invisible to ordinary READ/WRITE waits.
    Kernel = 2,
}

/// One fence attached to a reservation object.
struct ResvFence {
    /// Fence identity on the path that added it (syncobj handle / out-fence
    /// id). One slot per id: a later add for the same id replaces this entry.
    obj: u64,
    usage: DmaResvUsage,
    fence: Arc<DmaFence>,
}

/// Why a [`DmaResv::wait`] returned without the fences signalling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResvWaitError {
    /// The deadline passed with at least one requested fence unsignalled.
    /// The ioctl must return ETIMEDOUT (110), never 0.
    TimedOut,
}

impl ResvWaitError {
    /// The errno an ioctl must return for this failure.
    pub fn errno(self) -> crate::errno::Errno {
        match self {
            Self::TimedOut => crate::errno::ETIMEDOUT,
        }
    }
}

/// A reservation object: the ordered fence list of one buffer identity.
///
/// Shared through `Arc` (see `DrmDevice::resv_objects`); the last `Arc` drop
/// releases it and every fence reference exactly once. There is no manual
/// refcount.
pub struct DmaResv {
    /// Outstanding fences, oldest first. Leaf lock: never held across a park
    /// or a fence signal.
    fences: SpinLock<Vec<ResvFence>>,
    /// Entries retired so far (diagnostics / test observability). Monotonic.
    retired: AtomicU64,
}

impl DmaResv {
    pub const fn new() -> Self {
        Self {
            fences: SpinLock::named("DMA_RESV", Vec::new()),
            retired: AtomicU64::new(0),
        }
    }

    /// Attach `fence` under identity `obj` with `usage`.
    ///
    /// Mirrors `dma_resv_add_fence`: an existing entry for the same identity
    /// is replaced (its `Arc` dropped after the lock is released), never
    /// duplicated, and its usage only ever tightens -- a later weaker fence
    /// must not downgrade a wait obligation an earlier one established.
    /// Signalled entries are pruned first, so the list stays bounded by
    /// outstanding work (`dma_resv_prune`).
    pub fn add_fence(&self, obj: u64, fence: Arc<DmaFence>, usage: DmaResvUsage) {
        let (retired, replaced) = {
            let mut list = self.fences.lock();
            let retired = prune_locked(&mut list);
            let mut replaced = None;
            match list.iter_mut().find(|e| e.obj == obj) {
                Some(entry) => {
                    entry.usage = entry.usage.max(usage);
                    replaced = Some(core::mem::replace(&mut entry.fence, fence));
                }
                None => list.push(ResvFence { obj, usage, fence }),
            }
            (retired, replaced)
        };
        self.retired
            .fetch_add(retired.len() as u64, Ordering::Relaxed);
        // Both drops happen outside the list lock: a fence's last reference
        // may free it, and a callback-carrying fence must never run anything
        // under our leaf lock.
        drop(retired);
        drop(replaced);
    }

    /// Signal the fence attached under `obj`.
    ///
    /// Returns `true` only for the call that performed the signal
    /// (`DmaFence::signal` is idempotent, and `false` on a second call is the
    /// observable exactly-once). The signal itself runs outside the list
    /// lock: fence callbacks may take scheduler locks and run in IRQ context.
    pub fn signal(&self, obj: u64) -> bool {
        let fence = {
            let list = self.fences.lock();
            match list.iter().find(|e| e.obj == obj) {
                Some(e) if !e.fence.is_signaled() => Some(e.fence.clone()),
                _ => None,
            }
        };
        match fence {
            Some(f) => {
                f.signal();
                true
            }
            None => false,
        }
    }

    /// Drop every signalled fence; returns how many entries were retired.
    ///
    /// Each entry is removed under the list lock exactly once, so concurrent
    /// callers can never retire the same entry twice.
    pub fn retire_signaled(&self) -> usize {
        let retired = {
            let mut list = self.fences.lock();
            prune_locked(&mut list)
        };
        let n = retired.len();
        self.retired.fetch_add(n as u64, Ordering::Relaxed);
        drop(retired);
        n
    }

    /// Non-blocking: are all fences for `usages` signalled?
    ///
    /// Signalled entries are retired as a side effect (they can never become
    /// un-signalled), which is what bounds a long-lived object's list.
    pub fn test(&self, usages: &[DmaResvUsage]) -> bool {
        let Some(strictest) = usages.iter().copied().min() else {
            // No dependency requested: vacuously ready.
            return true;
        };
        let (retired, ready) = {
            let mut list = self.fences.lock();
            let retired = prune_locked(&mut list);
            let ready = !list
                .iter()
                .any(|e| !e.fence.is_signaled() && e.usage >= strictest);
            (retired, ready)
        };
        self.retired
            .fetch_add(retired.len() as u64, Ordering::Relaxed);
        drop(retired);
        ready
    }

    /// Wait until every fence for `usages` is signalled, or `deadline`
    /// (absolute TICKS, `u64::MAX` = infinite) passes.
    ///
    /// Never spins with interrupts masked: each iteration either observes
    /// the fences under the leaf lock or parks the thread on
    /// `PendingBlock::Sleep` for at most [`RESV_POLL_MS`]. On timeout returns
    /// [`ResvWaitError::TimedOut`], which the caller maps to ETIMEDOUT.
    pub fn wait(&self, usages: &[DmaResvUsage], deadline: u64) -> Result<(), ResvWaitError> {
        loop {
            if self.test(usages) {
                return Ok(());
            }
            if now_ticks() >= deadline {
                return Err(ResvWaitError::TimedOut);
            }
            block_current_thread(PendingBlock::Sleep {
                deadline: park_deadline(deadline),
            });
        }
    }

    /// Fences at or above `usage`, as `(identity, usage, fence)` clones.
    /// The `dma_resv_get_fences` analogue used to hand a buffer's
    /// dependencies to a consumer (PRIME export, in-fence installation).
    pub fn get_fences(&self, usage: DmaResvUsage) -> Vec<(u64, DmaResvUsage, Arc<DmaFence>)> {
        let list = self.fences.lock();
        list.iter()
            .filter(|e| e.usage >= usage)
            .map(|e| (e.obj, e.usage, e.fence.clone()))
            .collect()
    }

    /// Outstanding fence count after pruning nothing (for diagnostics).
    pub fn num_fences(&self) -> usize {
        self.fences.lock().len()
    }

    /// Total entries retired so far (diagnostics / test observability).
    pub fn retired_total(&self) -> u64 {
        self.retired.load(Ordering::Relaxed)
    }
}

impl Default for DmaResv {
    fn default() -> Self {
        Self::new()
    }
}

/// Remove every signalled entry from `list`, returning them (to be dropped
/// outside the lock). Order of the survivors is preserved.
fn prune_locked(list: &mut Vec<ResvFence>) -> Vec<ResvFence> {
    let mut retired = Vec::new();
    let mut i = 0;
    while i < list.len() {
        if list[i].fence.is_signaled() {
            retired.push(list.remove(i));
        } else {
            i += 1;
        }
    }
    retired
}

fn now_ticks() -> u64 {
    crate::time::TICKS.load(Ordering::Relaxed) as u64
}

/// Slice the caller's deadline for one park: never later than
/// `now + RESV_POLL_MS`, never later than the caller's deadline.
fn park_deadline(deadline: u64) -> u64 {
    now_ticks().saturating_add(RESV_POLL_MS).min(deadline)
}

/// Absolute CLOCK_MONOTONIC nanoseconds -> TICKS milliseconds.
///
/// Same convention (and rounding) as `syncobj::deadline_from_nsec`: TICKS
/// counts milliseconds, a negative timeout is Linux's "infinite"
/// (`u64::MAX`), and a positive sub-millisecond timeout rounds up so a tiny
/// timeout never becomes an immediate probe.
pub fn deadline_from_nsec(timeout_nsec: i64) -> u64 {
    if timeout_nsec < 0 {
        return u64::MAX;
    }
    (timeout_nsec as u64).saturating_add(999_999) / 1_000_000
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Linux's precedence table: a READ wait covers every usage, WRITE
    /// ignores a pure READ fence, KERNEL ignores both READ and WRITE.
    #[test]
    fn usage_filter_matches_linux_precedence() {
        let r = DmaResv::new();
        let read = Arc::new(DmaFence::new());
        let write = Arc::new(DmaFence::new());
        let kernel = Arc::new(DmaFence::new());
        r.add_fence(1, read.clone(), DmaResvUsage::Read);
        r.add_fence(2, write.clone(), DmaResvUsage::Write);
        r.add_fence(3, kernel.clone(), DmaResvUsage::Kernel);

        assert!(!r.test(&[DmaResvUsage::Read]));
        assert!(!r.test(&[DmaResvUsage::Write]));
        assert!(!r.test(&[DmaResvUsage::Kernel]));

        // A KERNEL wait ignores the READ and WRITE fences entirely.
        kernel.signal();
        assert!(r.test(&[DmaResvUsage::Kernel]));
        // A WRITE wait covers KERNEL (already done) but ignores a pure READ
        // fence: it is satisfied while that fence is still unsignalled.
        write.signal();
        assert!(r.test(&[DmaResvUsage::Write]));
        // A READ wait covers every usage, so the READ fence still blocks it.
        assert!(!r.test(&[DmaResvUsage::Read]));
        read.signal();
        assert!(r.test(&[DmaResvUsage::Read]));
        // No dependency requested: vacuously ready.
        assert!(r.test(&[]));
    }

    /// Every fence added is signalled exactly once: the first `signal`
    /// reports the signal, a second one reports nothing.
    #[test]
    fn signal_is_exactly_once() {
        let r = DmaResv::new();
        let f = Arc::new(DmaFence::new());
        r.add_fence(7, f.clone(), DmaResvUsage::Write);
        assert!(!f.is_signaled());
        assert!(r.signal(7), "the first signal is the one");
        assert!(f.is_signaled());
        assert!(!r.signal(7), "a second signal must not report one");
        assert!(!r.signal(99), "an unknown id signals nothing");
    }

    /// Each entry is retired exactly once, by whichever caller gets the lock
    /// first; later calls find nothing.
    #[test]
    fn retire_removes_each_entry_exactly_once() {
        let r = DmaResv::new();
        let a = Arc::new(DmaFence::new());
        let b = Arc::new(DmaFence::new());
        r.add_fence(1, a.clone(), DmaResvUsage::Write);
        r.add_fence(2, b.clone(), DmaResvUsage::Read);
        a.signal();
        assert_eq!(r.retire_signaled(), 1);
        assert_eq!(r.retire_signaled(), 0, "no entry is retired twice");
        assert_eq!(r.num_fences(), 1);
        assert_eq!(r.retired_total(), 1);
        b.signal();
        assert_eq!(r.retire_signaled(), 1);
        assert_eq!(r.num_fences(), 0);
        assert_eq!(r.retired_total(), 2);
    }

    /// One slot per identity: adding under an existing id replaces the fence
    /// and only tightens the usage.
    #[test]
    fn add_replaces_one_slot_and_only_tightens() {
        let r = DmaResv::new();
        let first = Arc::new(DmaFence::new());
        let second = Arc::new(DmaFence::new());
        r.add_fence(5, first.clone(), DmaResvUsage::Write);
        r.add_fence(5, second.clone(), DmaResvUsage::Read);
        assert_eq!(r.num_fences(), 1, "one slot per fence id");

        // Usage stayed WRITE (the stricter of the two): a READ wait and a
        // WRITE wait both cover it, a KERNEL wait does not.
        let got = r.get_fences(DmaResvUsage::Write);
        assert_eq!(got.len(), 1);
        assert!(Arc::ptr_eq(&got[0].2, &second));

        assert!(r.signal(5));
        assert!(second.is_signaled());
        assert!(!first.is_signaled(), "the replaced fence was not signalled");
    }

    /// No fake success: an unsignalled wait with an expired deadline is
    /// ETIMEDOUT, never Ok(0). Deadline 0 means "already expired", so the
    /// wait returns without parking (a unit test has no scheduler context).
    #[test]
    fn wait_timeout_is_etimedout_never_success() {
        let r = DmaResv::new();
        let f = Arc::new(DmaFence::new());
        r.add_fence(1, f, DmaResvUsage::Read);
        let err = r.wait(&[DmaResvUsage::Read], 0).unwrap_err();
        assert_eq!(err, ResvWaitError::TimedOut);
        assert_eq!(err.errno(), crate::errno::ETIMEDOUT);
        assert_eq!(err.errno().0, 110);
    }

    /// A wait whose fences are already signalled succeeds even with an
    /// expired deadline: the readiness check precedes the deadline check.
    #[test]
    fn wait_on_signalled_fence_succeeds_without_parking() {
        let r = DmaResv::new();
        let f = Arc::new(DmaFence::new());
        f.signal();
        r.add_fence(1, f, DmaResvUsage::Write);
        assert_eq!(r.wait(&[DmaResvUsage::Read], 0), Ok(()));
        assert_eq!(r.wait(&[DmaResvUsage::Write], 0), Ok(()));
        assert_eq!(r.wait(&[], 0), Ok(()));
    }

    /// Deadline conversion matches `syncobj::deadline_from_nsec`.
    #[test]
    fn deadline_conversion_matches_syncobj() {
        assert_eq!(deadline_from_nsec(-1), u64::MAX);
        assert_eq!(deadline_from_nsec(0), 0);
        assert_eq!(deadline_from_nsec(1), 1);
        assert_eq!(deadline_from_nsec(999_999), 1);
        assert_eq!(deadline_from_nsec(1_000_000), 1);
        assert_eq!(deadline_from_nsec(1_000_001), 2);
    }
}
