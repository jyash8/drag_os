//! Per-process mm read/write lock — DragOS's analogue of Linux's
//! `mmap_lock`.
//!
//! Serializes page-table walks/mutations against each other across
//! the threads sharing an address space:
//!   * **Readers** (shared): page-fault installation paths
//!     (`cow_write_fault`, demand paging, stack growth) — faults on
//!     sibling threads must be atomic w.r.t. the writers below.
//!   * **Writers** (exclusive): `fork` table copy, `execve`/`exit`
//!     address-space teardown, `munmap` unmapping, `mprotect`
//!     PTE updates.
//!
//! Without this (the previous state), fork copied PTEs with no
//! exclusion while sibling threads faulted COW pages with multi-store
//! PTE updates — torn entries and COW-count desync were reachable.
//!
//! Locking discipline: `mm_lock` is the OUTERMOST mm lock. Order:
//! `mm_lock` → `process.lock()` → `FRAME_ALLOCATOR` →
//! `COW_COUNTS`/`DSO_CACHE` (fault paths take `process.lock()`
//! only briefly via try_lock for VMA lookups AFTER taking mm read;
//! fork takes mm write before its existing process+frame locks).
//!
//! Implementation: a tiny spin RW-lock whose *wait* loops run with
//! interrupts ENABLED. This is deliberate: a waiter must never spin
//! with IF=0, because the holder may be a preempted thread on the
//! same core — masking the timer would starve it forever (the same
//! lesson as the TLB shootdown lock in smp.rs). State changes are
//! guarded by a short-lived SpinLock so the counter updates are
//! atomic; the wait itself holds nothing.
//!
//! Writer preference: once a writer queues, new readers wait
//! (except the current read-owner re-entering, see below), so a
//! fork cannot starve under a fault storm.
//!
//! Reentrancy: read-acquire by the thread that owns the outermost
//! read hold succeeds immediately (nested faults during fault
//! handling, e.g. stack growth inside validate called from a fault
//! path already holding read). Write-acquire by the write owner
//! increments a nesting count. Any other reentry (reader→writer
//! upgrade) would self-deadlock and is a caller bug.

use crate::arch::sync::spinlock::SpinLock;

struct MmLockState {
    readers: u32,
    writer: bool,
    writers_waiting: u32,
    read_owner: u64,
    write_owner: u64,
    write_count: u32,
}

pub struct MmLock {
    state: SpinLock<MmLockState>,
}

pub struct MmReadGuard<'a> {
    lock: &'a MmLock,
}

pub struct MmWriteGuard<'a> {
    lock: &'a MmLock,
}

fn my_tid() -> u64 {
    // Stash-aware: current_thread() blocking-locks CPUS[me], which is
    // held across resume_with_signals — a fault there must not re-enter.
    crate::tasks::fault_tid()
}

/// Spin briefly with interrupts enabled so a preempted holder on
/// this core can be scheduled by the timer and make progress.
fn wait_spin(was_enabled: bool) {
    if was_enabled {
        for _ in 0..1000 {
            core::hint::spin_loop();
        }
    } else {
        crate::interrupts::enable_interrupts();
        for _ in 0..1000 {
            core::hint::spin_loop();
        }
        crate::interrupts::disable_interrupts();
    }
}

impl MmLock {
    pub const fn new() -> Self {
        Self {
            state: SpinLock::new(MmLockState {
                readers: 0,
                writer: false,
                writers_waiting: 0,
                read_owner: 0,
                write_owner: 0,
                write_count: 0,
            }),
        }
    }

    pub fn read(&self) -> MmReadGuard<'_> {
        let tid = my_tid();
        let was_enabled = crate::interrupts::interrupts_enabled();
        loop {
            {
                let mut s = self.state.lock();
                let nested_owner = s.readers > 0 && s.read_owner == tid && tid != 0;
                if !s.writer && (s.writers_waiting == 0 || nested_owner) {
                    if s.readers == 0 {
                        s.read_owner = tid;
                    }
                    s.readers += 1;
                    return MmReadGuard { lock: self };
                }
                if s.writer && s.write_owner == tid {
                    // Writer re-entering as reader (e.g. fault during
                    // fork copy on the forking thread): treat as read
                    // hold so it cannot self-deadlock.
                    s.readers += 1;
                    return MmReadGuard { lock: self };
                }
            }
            wait_spin(was_enabled);
        }
    }

    pub fn write(&self) -> MmWriteGuard<'_> {
        let tid = my_tid();
        let was_enabled = crate::interrupts::interrupts_enabled();
        {
            let mut s = self.state.lock();
            if s.writer && s.write_owner == tid {
                s.write_count += 1;
                return MmWriteGuard { lock: self };
            }
            s.writers_waiting += 1;
        }
        loop {
            {
                let mut s = self.state.lock();
                if s.writer && s.write_owner == tid {
                    s.writers_waiting -= 1;
                    s.write_count += 1;
                    return MmWriteGuard { lock: self };
                }
                if !s.writer && s.readers == 0 {
                    s.writers_waiting -= 1;
                    s.writer = true;
                    s.write_owner = tid;
                    s.write_count = 1;
                    return MmWriteGuard { lock: self };
                }
            }
            wait_spin(was_enabled);
        }
    }

    fn read_release(&self) {
        let mut s = self.state.lock();
        s.readers -= 1;
        if s.readers == 0 {
            s.read_owner = 0;
        }
    }

    fn write_release(&self) {
        let mut s = self.state.lock();
        s.write_count -= 1;
        if s.write_count == 0 {
            s.writer = false;
            s.write_owner = 0;
        }
    }
}

impl Drop for MmReadGuard<'_> {
    fn drop(&mut self) {
        self.lock.read_release();
    }
}

impl Drop for MmWriteGuard<'_> {
    fn drop(&mut self) {
        self.lock.write_release();
    }
}
