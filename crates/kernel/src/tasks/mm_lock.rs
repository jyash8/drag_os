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
    /// TEMP-DIAG: where the outermost read hold was acquired. Printed by
    /// the READ->WRITE upgrade panic so a leaked read guard names its
    /// acquire site instead of just the write that tripped over it.
    read_site: &'static str,
    read_line: u32,
    /// Thread-object identity at the outermost read acquire. A recycled tid
    /// makes `read_owner == tid` lie about "the same thread"; comparing the
    /// Thread allocation pointer at the panic tells a live upgrade from a
    /// leaked hold of a dead thread.
    read_ptr: u64,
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
                read_site: "",
                read_line: 0,
                read_ptr: 0,
            }),
        }
    }

    /// True when the CALLING thread already holds this lock for read.
    /// A caller that is about to take `write()` must check this first and
    /// defer (never upgrade: that is the self-deadlock the write() detector
    /// panics on). Used by `impl Drop for Process`, whose teardown can run
    /// inside a read-held fault path.
    pub fn self_holds_read(&self) -> bool {
        let tid = my_tid();
        if tid == 0 {
            return false;
        }
        let s = self.state.lock();
        s.readers > 0 && s.read_owner == tid
    }

    /// Release one read hold attributed to `tid` (thread-exit cleanup).
    /// A thread that dies holding a read guard leaks it forever: its stack
    /// is abandoned without unwinding, so the guard's Drop never runs and
    /// every later writer on the mm wedges (or trips the upgrade panic
    /// when the tid is recycled). Callers pass the exiting thread's tid.
    pub fn release_read_hold_of(&self, tid: u64) {
        if tid == 0 {
            return;
        }
        let mut s = self.state.lock();
        if s.readers > 0 && s.read_owner == tid {
            s.readers -= 1;
            // Any remaining readers are nested holders from other threads;
            // the outer owner is gone, so stop attributing the hold to it.
            s.read_owner = 0;
            crate::dprintln!(
                "[mm-lock] released abandoned read hold tid={} remaining={}",
                tid, s.readers
            );
        }
    }

    #[track_caller]
    pub fn read(&self) -> MmReadGuard<'_> {
        let caller = core::panic::Location::caller();
        let tid = my_tid();
        let was_enabled = crate::interrupts::interrupts_enabled();
        // TEMP-DIAG: lost-holder watchdog (v71 FORKCOW wedge: all CPUs
        // spinning in read()). Prints owner tids after ~3000 failed
        // iterations; distinguishes lost WRITE holder (writer=true)
        // from lost READ holder behind writer preference.
        let mut diag_iter: u32 = 0;
        loop {
            {
                let mut s = self.state.lock();
                let nested_owner = s.readers > 0 && s.read_owner == tid && tid != 0;
                if !s.writer && (s.writers_waiting == 0 || nested_owner) {
                    if s.readers == 0 {
                        s.read_owner = tid;
                        s.read_site = caller.file();
                        s.read_line = caller.line();
                        s.read_ptr = crate::tasks::current_thread()
                            // SAFETY: ThreadHandle::data_ptr is a stable heap
                            // address for the thread's lifetime; diag only.
                            .map(|t| unsafe { t.data_ptr() as u64 })
                            .unwrap_or(0);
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
            diag_iter += 1;
            if diag_iter >= 3000 {
                diag_iter = 0;
                static NDG: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                if NDG.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 16 {
                    let (wo, wr, rd, ro, ww) = {
                        let s = self.state.lock();
                        (s.write_owner, s.writer, s.readers, s.read_owner, s.writers_waiting)
                    };
                    crate::dprintln!(
                        "[mmwait-read] my_tid={} write_owner={} writer={} readers={} read_owner={} writers_waiting={}",
                        tid, wo, wr, rd, ro, ww
                    );
                    // TEMP-DIAG: dump lost holder's scheduler state.
                    if wo != 0 {
                        let procs: alloc::vec::Vec<_> =
                            crate::tasks::PROCESS_TABLE.lock().values().cloned().collect();
                        let mut found = false;
                        for p in procs {
                            let threads: alloc::vec::Vec<_> =
                                p.lock().threads.values().cloned().collect();
                            for h in threads {
                                // SAFETY: diag only, holder is lost/frozen;
                                // plain field reads via data_ptr (no lock).
                                let g = unsafe { &*h.data_ptr() };
                                if g.id == wo {
                                    found = true;
                                    let raw = g.sched_state.load(core::sync::atomic::Ordering::Relaxed);
                                    let mut cur_on: i32 = -1;
                                    for ci in 0..crate::smp::MAX_CPUS {
                                        let slot = crate::smp::CPUS[ci].lock();
                                        if let Some(c) = slot.as_ref().and_then(|cl| cl.current.as_ref()) {
                                            let cg = unsafe { &*c.data_ptr() };
                                            if cg.id == wo { cur_on = ci as i32; }
                                        }
                                    }
                                    crate::dprintln!(
                                        "[mmwait-holder] tid={} state={} oc={} in_tree={} pending_block={} stack_ptr={:#x} current_on={} vruntime={} last_cpu={}",
                                        wo, raw & 0xff, (raw >> 8) & 0xff, g.rb.in_tree,
                                        g.pending_block.is_some(), g.stack_ptr, cur_on,
                                        g.vruntime, g.last_cpu.load(core::sync::atomic::Ordering::Relaxed)
                                    );
                                    // TEMP-DIAG: saved-frame fields + gate verdict.
                                    {
                                        let sp = g.stack_ptr;
                                        let usable = crate::smp::resume_frame_usable(&h);
                                        if sp != 0 && sp & 7 == 0 && sp >= 0xffff_8000_0000_0000 {
                                            // SAFETY: same gate as resume_frame_usable.
                                            let ctx = unsafe { &*(sp as *const crate::tasks::CpuContext) };
                                            crate::dprintln!(
                                                "[mmwait-frame] tid={} usable={} rip={:#x} cs={:#x} rsp={:#x} ss={:#x}",
                                                wo, usable, ctx.rip, ctx.cs, ctx.rsp, ctx.ss
                                            );
                                        } else {
                                            crate::dprintln!("[mmwait-frame] tid={} usable={} sp_bad={:#x}", wo, usable, sp);
                                        }
                                    }
                                    // TEMP-DIAG: which tree (if any) actually
                                    // reaches this node + stopped flag.
                                    let stopped = g.process.lock().stopped.load(core::sync::atomic::Ordering::Relaxed);
                                    let mut in_rq_mask: u32 = 0;
                                    let mut valid_mask: u32 = 0;
                                    for ci in 0..crate::smp::MAX_CPUS {
                                        let rq = crate::sched::RQS[ci].lock();
                                        if rq.debug_validate() { valid_mask |= 1 << ci; }
                                        let snap = rq.snapshot_handles();
                                        if snap.iter().any(|h| {
                                            let hg = unsafe { &*h.data_ptr() };
                                            hg.id == wo
                                        }) {
                                            in_rq_mask |= 1 << ci;
                                            // TEMP-DIAG: structural position +
                                            // keys ahead of the holder.
                                            let mut line = alloc::string::String::new();
                                            let mut idx: i64 = -1;
                                            for (i, h) in snap.iter().enumerate() {
                                                let hg = unsafe { &*h.data_ptr() };
                                                if hg.id == wo { idx = i as i64; }
                                                if i < 8 {
                                                    line.push_str(&alloc::format!("({},{},s{}) ", hg.id, hg.vruntime, hg.sched_state.load(core::sync::atomic::Ordering::Relaxed) & 0xff));
                                                }
                                            }
                                            crate::dprintln!(
                                                "[mmwait-holder3] tid={} rq{} idx={} len={} MIN_VR={} head={}",
                                                wo, ci, idx, snap.len(),
                                                crate::sched::MIN_VRUNTIME.load(core::sync::atomic::Ordering::Relaxed),
                                                line
                                            );
                                        }
                                    }
                                    crate::dprintln!(
                                        "[mmwait-holder2] tid={} stopped={} in_rq_mask={:#b} valid_mask={:#b} owner={:#x}",
                                        wo, stopped, in_rq_mask, valid_mask, g.rb.owner
                                    );
                                    // TEMP-DIAG fail-fast: sustained identical
                                    // lost-holder signature (Runnable+linked,
                                    // current nowhere, frozen vruntime) means
                                    // the holder will never run -- panic with
                                    // the dumps above instead of burning the
                                    // harness timeout. Legit preempted writers
                                    // change signature (dispatched) within a
                                    // tick or two; 12 identical rounds across
                                    // spinners is far beyond that.
                                    {
                                        static LAST_SIG: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
                                        static SAME_N: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                                        let sig = wo.wrapping_mul(0x9e37_79b9_7f4a_7c15)
                                            ^ g.vruntime.wrapping_mul(0xbf58_476d_1ce4_e5b9)
                                            ^ (((raw & 0xff) as u64) << 56)
                                            ^ ((in_rq_mask as u64) << 48)
                                            ^ ((valid_mask as u64) << 40)
                                            ^ (((cur_on + 1) as u64) << 32);
                                        if cur_on < 0
                                            && LAST_SIG.load(core::sync::atomic::Ordering::Relaxed) == sig
                                        {
                                            let n = SAME_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) + 1;
                                            if n >= 12 {
                                                panic!(
                                                    "[mmwait] LOST MM HOLDER tid={} state={} vr={} in_rq={:#b} (sustained identical signature x{}; see [mmwait-holder] dumps)",
                                                    wo, raw & 0xff, g.vruntime, in_rq_mask, n
                                                );
                                            }
                                        } else {
                                            LAST_SIG.store(sig, core::sync::atomic::Ordering::Relaxed);
                                            SAME_N.store(0, core::sync::atomic::Ordering::Relaxed);
                                        }
                                    }
                                    // TEMP-DIAG: who is current where?
                                    for ci in 0..crate::smp::MAX_CPUS {
                                        let slot = crate::smp::CPUS[ci].lock();
                                        match slot.as_ref().and_then(|cl| cl.current.as_ref()) {
                                            Some(c) => {
                                                let cg = unsafe { &*c.data_ptr() };
                                                let craw = cg.sched_state.load(core::sync::atomic::Ordering::Relaxed);
                                                crate::dprintln!(
                                                    "[mmwait-cpu] cpu{} cur_tid={} state={} oc={} vr={} in_tree={} pending={} stack_ptr={:#x}",
                                                    ci, cg.id, craw & 0xff, (craw >> 8) & 0xff, cg.vruntime,
                                                    cg.rb.in_tree, cg.pending_block.is_some(), cg.stack_ptr
                                                );
                                            }
                                            None => crate::dprintln!("[mmwait-cpu] cpu{} cur=None", ci),
                                        }
                                    }
                                    break;
                                }
                            }
                            if found { break; }
                        }
                        if !found {
                            crate::dprintln!("[mmwait-holder] tid={} NOT FOUND in any process threads", wo);
                        }
                    }
                }
            }
            wait_spin(was_enabled);
        }
    }

    #[track_caller]
    pub fn write(&self) -> MmWriteGuard<'_> {
        let tid = my_tid();
        // Caller of this acquire, for the read->write upgrade panic below.
        let caller = core::panic::Location::caller();
        let was_enabled = crate::interrupts::interrupts_enabled();
        // TEMP-DIAG: see read() watchdog.
        let mut diag_iter: u32 = 0;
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
                // H5a detector (mm-lock read->write upgrade): a thread
                // holding mm READ that asks for WRITE can never make
                // progress -- write requires readers == 0, which includes
                // the caller's own hold. The doc calls this a caller bug;
                // make it loud instead of a silent spin-deadlock (the
                // frame-corruption investigation's H5a hypothesis).
                if !s.writer && s.readers > 0 && s.read_owner == tid {
                    let readers = s.readers;
                    let (site, line, rptr) = (s.read_site, s.read_line, s.read_ptr);
                    drop(s);
                    let cur_ptr = crate::tasks::current_thread()
                        // SAFETY: stable heap address, diag only.
                        .map(|t| unsafe { t.data_ptr() as u64 })
                        .unwrap_or(0);
                    // Is the recorded read owner still a live thread? A
                    // leaked read from a dead thread's abandoned stack plus
                    // a recycled tid looks exactly like an upgrade.
                    let (alive, state) = {
                        let mut found = (false, 0u32);
                        let procs: alloc::vec::Vec<_> =
                            crate::tasks::PROCESS_TABLE.lock().values().cloned().collect();
                        for p in procs {
                            let threads: alloc::vec::Vec<_> =
                                p.lock().threads.values().cloned().collect();
                            for h in threads {
                                // SAFETY: diag only; field reads via data_ptr
                                // (same pattern as the lost-holder dump).
                                let g = unsafe { &*h.data_ptr() };
                                if g.id == tid {
                                    found = (
                                        true,
                                        g.sched_state.load(
                                            core::sync::atomic::Ordering::Relaxed,
                                        ),
                                    );
                                }
                            }
                        }
                        found
                    };
                    panic!(
                        "[mm-lock] READ->WRITE UPGRADE tid={} readers={} at {}:{} (read held since {}:{}) holder_alive={} holder_state={} same_thread={} (self-deadlock; caller bug, see tasks/mm_lock.rs)",
                        tid, readers, caller.file(), caller.line(), site, line, alive, state,
                        rptr != 0 && rptr == cur_ptr
                    );
                }
                if !s.writer && s.readers == 0 {
                    s.writers_waiting -= 1;
                    s.writer = true;
                    s.write_owner = tid;
                    s.write_count = 1;
                    return MmWriteGuard { lock: self };
                }
            }
            diag_iter += 1;
            if diag_iter >= 3000 {
                diag_iter = 0;
                static NDGW: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                if NDGW.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 16 {
                    let s = self.state.lock();
                    crate::dprintln!(
                        "[mmwait-write] my_tid={} write_owner={} writer={} readers={} read_owner={} writers_waiting={}",
                        tid, s.write_owner, s.writer, s.readers, s.read_owner, s.writers_waiting
                    );
                    drop(s);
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
