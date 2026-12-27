use core::{
    cell::UnsafeCell,
    hint::spin_loop,
    ops::{Deref, DerefMut},
    sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering},
};
#[cfg(feature = "lockdep")]
use core::sync::atomic::AtomicU16;

use crate::hooks;

/// Per-CPU: address of the `SpinLock` this core is currently blocked on, or 0.
///
/// Filled in while a core spins in `lock()` and cleared once it acquires. Used
/// only by the deadlock diagnostic: when a lock's holder turns out to be
/// itself blocked on a *second* lock, this exposes the full cycle (A holds X,
/// waits on Y; B holds Y, waits on X) instead of just "someone is stuck".
/// `pub` only so `nm` can resolve the printed address; not part of any API.
#[doc(hidden)]
pub static SPIN_WAIT_ON: [AtomicUsize; 16] = [const { AtomicUsize::new(0) }; 16];
/// Companion to SPIN_WAIT_ON: the `name` pointer of the lock being waited
/// on (null when none), so a timeout dump can print the lock by name
/// instead of a raw address.
pub static SPIN_WAIT_NAME: [AtomicUsize; 16] = [const { AtomicUsize::new(0) }; 16];
/// TEMP-DIAG (CPU0 wedge): holder metadata of the lock each CPU is spinning on.
pub static SPIN_HOLDER_CPU: [AtomicU8; 16] = [const { AtomicU8::new(u8::MAX) }; 16];
pub static SPIN_HOLDER_TID: [AtomicU64; 16] = [const { AtomicU64::new(0) }; 16];
pub static SPIN_HOLDER_RIP: [AtomicU64; 16] = [const { AtomicU64::new(0) }; 16];
pub static SPIN_HOLDER_LINE: [AtomicU32; 16] = [const { AtomicU32::new(0) }; 16];

/// Name of the lock CPU `cpu` is currently waiting on ("" when none or
/// when the recorded pointer is not in the kernel-static range).
///
/// Only static locks are dereferenced: a heap `SpinLock` may have been
/// freed between the record and a later dump, and this runs in the panic
/// path where a fault would be fatal. Static locks live for the life of
/// the kernel, so reading their inline `name` is always safe.
pub fn spin_wait_name(cpu: usize) -> &'static str {
    let ptr = match SPIN_WAIT_NAME.get(cpu) {
        Some(a) => a.load(Ordering::Relaxed),
        None => 0,
    };
    // Kernel image/static window (see AGENTS high-half layout).
    if ptr < 0xffff_ffff_8000_0000 {
        return "";
    }
    // SAFETY: ptr was stored from a live SpinLock's inline name field; the
    // range check above restricts reads to the kernel-static mapping, which
    // is never unmapped, and the field is 32 bytes inside the lock.
    let bytes = unsafe { core::slice::from_raw_parts(ptr as *const u8, 32) };
    let n = bytes.iter().position(|&b| b == 0).unwrap_or(32);
    core::str::from_utf8(&bytes[..n]).unwrap_or("")
}

pub struct SpinLock<T> {
    is_locked: AtomicBool,
    /// True once the new holder has published its metadata. Contenders must
    /// not run the SAME-CPU reentry check until this is set; otherwise a
    /// previous holder's stale `holder_cpu`/`holder_line` can fire a false
    /// reentry panic in the window between the CAS and the metadata stores.
    holder_ready: AtomicBool,
    holder_cpu: AtomicU8,
    holder_tid: AtomicU64,
    holder_rip: AtomicU64,
    holder_file: AtomicU64,
    holder_file_len: AtomicU32,
    holder_line: AtomicU32,
    name: [u8; 32],
    /// Lockdep class id (0 = untracked), cached so later acquisitions are
    /// one relaxed load. Only exists with the `lockdep` feature.
    #[cfg(feature = "lockdep")]
    lockdep_class: AtomicU16,
    data: UnsafeCell<T>,
}

unsafe impl<T: Send> Sync for SpinLock<T> {}
unsafe impl<T: Send> Send for SpinLock<T> {}

impl<T> SpinLock<T> {
    pub const fn new(data: T) -> Self {
        Self {
            is_locked: AtomicBool::new(false),
            holder_ready: AtomicBool::new(false),
            holder_cpu: AtomicU8::new(u8::MAX),
            holder_tid: AtomicU64::new(0),
            holder_rip: AtomicU64::new(0),
            holder_file: AtomicU64::new(0),
            holder_file_len: AtomicU32::new(0),
            holder_line: AtomicU32::new(0),
            name: Self::make_name("unnamed"),
            #[cfg(feature = "lockdep")]
            lockdep_class: AtomicU16::new(0),
            data: UnsafeCell::new(data),
        }
    }

    const fn make_name(s: &str) -> [u8; 32] {
        let bytes = s.as_bytes();
        let mut buf = [0u8; 32];
        let mut i = 0;
        while i < bytes.len() && i < 31 {
            buf[i] = bytes[i];
            i += 1;
        }
        buf
    }

    pub const fn named(name: &'static str, data: T) -> Self {
        Self {
            is_locked: AtomicBool::new(false),
            holder_ready: AtomicBool::new(false),
            holder_cpu: AtomicU8::new(u8::MAX),
            holder_tid: AtomicU64::new(0),
            holder_rip: AtomicU64::new(0),
            holder_file: AtomicU64::new(0),
            holder_file_len: AtomicU32::new(0),
            holder_line: AtomicU32::new(0),
            name: Self::make_name(name),
            #[cfg(feature = "lockdep")]
            lockdep_class: AtomicU16::new(0),
            data: UnsafeCell::new(data),
        }
    }

    // ponytail: track_caller puts the real call-site in the reentry panic —
    // the old [rsp] RIP reads were unreliable garbage.
    #[track_caller]
    #[inline(never)]
    pub fn lock(&self) -> SpinLockGuard<'_, T> {
        let caller_loc = core::panic::Location::caller();
        // lockdep: sample the caller's IRQ state before irq_save masks it,
        // and resolve this lock's class once (cached in the lock).
        #[cfg(feature = "lockdep")]
        let lockdep_irq_enabled = hooks::irq_enabled();
        #[cfg(feature = "lockdep")]
        let lockdep_class = crate::lockdep::class_of(
            &self.lockdep_class,
            self as *const _ as usize,
            self.name.as_ptr() as usize,
        );
        #[cfg(feature = "lockdep")]
        let mut lockdep_checked = false;
        let saved_flags = hooks::irq_save();
        let mut spins: u64 = 0;
        let mut svc: u64 = 0;
        // Consecutive 200M-spin rounds where the holder is NOT itself
        // waiting on a lock. Legit long holds (address-space copy under
        // process.lock()) finish far sooner; 60 rounds (minutes of
        // spinning) means a wedged holder — panic with its trail rather
        // than wedge every core forever (ff9-style silent freeze).
        let mut slow_rounds: u64 = 0;
        let mut round: u64 = 0;
        let mut my_cpu: u8 = u8::MAX;
        let mut my_rip: u64 = 0;
        while self
            .is_locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            // lockdep: one dependency check per contended acquisition,
            // before this lock is taken (the held chain is still the
            // pre-acquire set here, so it is the real "held" list).
            #[cfg(feature = "lockdep")]
            if !lockdep_checked {
                lockdep_checked = true;
                crate::lockdep::on_contend(lockdep_class, caller_loc, lockdep_irq_enabled);
            }
            while self.is_locked.load(Ordering::Relaxed) {
                if my_cpu == u8::MAX {
                    my_cpu = hooks::cpu_id() as u8;
                    // arch-seam: no `Arch` method for reading caller return addr.
                    my_rip = hooks::caller_rip();
                }
                // Same-CPU re-entry is ALWAYS a bug — fail fast with full
                // context rather than spinning 200M times. Checked every
                // iteration, not just the first: a holder that appears on
                // this CPU after we started spinning (release+reacquire by
                // an outer frame of this same thread) is the same deadlock
                // and must not degrade into a late generic RAW SPIN panic.
                if self.holder_ready.load(Ordering::Acquire) {
                    let holder = self.holder_cpu.load(Ordering::Relaxed);
                    if holder == my_cpu {
                        let mut end = 0;
                        while end < self.name.len() && self.name[end] != 0 {
                            end += 1;
                        }
                        let name_str = core::str::from_utf8(&self.name[..end]).unwrap_or("?");
                        let h_line = self.holder_line.load(Ordering::Relaxed);
                        let h_rip = self.holder_rip.load(Ordering::Relaxed);
                        // arch-seam: no `Arch` method for reading raw stack words.
                        let stack_words = hooks::stack_words();
                        let my_tid = hooks::tid();
                        let saved_if = (saved_flags & 0x200) != 0;
                        panic!(
                            "SAME-CPU REENTRY on {:#x} ({}) my_cpu={} my_tid={} saved_if={} holder_tid={} caller={}:{} holder_line={} holder_rip={:#x} stk={:#x?}",
                            self as *const _ as usize,
                            name_str,
                            my_cpu,
                            my_tid,
                            saved_if,
                            self.holder_tid.load(Ordering::Relaxed),
                            caller_loc.file(),
                            caller_loc.line(),
                            h_line,
                            h_rip,
                            stack_words,
                        );
                    }
                }
                if my_cpu != u8::MAX {
                    SPIN_WAIT_ON[my_cpu as usize]
                        .store(self as *const _ as usize, Ordering::Relaxed);
                    SPIN_WAIT_NAME[my_cpu as usize]
                        .store(self.name.as_ptr() as usize, Ordering::Relaxed);
                    let ci = my_cpu as usize;
                    if ci < 16 {
                        SPIN_HOLDER_CPU[ci].store(self.holder_cpu.load(Ordering::Relaxed), Ordering::Relaxed);
                        SPIN_HOLDER_TID[ci].store(self.holder_tid.load(Ordering::Relaxed), Ordering::Relaxed);
                        SPIN_HOLDER_RIP[ci].store(self.holder_rip.load(Ordering::Relaxed), Ordering::Relaxed);
                        SPIN_HOLDER_LINE[ci].store(self.holder_line.load(Ordering::Relaxed), Ordering::Relaxed);
                    }
                }
                spins += 1;
                svc += 1;
                if svc & (hooks::service_interval() - 1) == 0 {
                    hooks::service_ipi();
                }
                if spins > 200_000_000 {
                    round += 1;
                    // Hard bound on TOTAL wait (every holder state, not
                    // just slow ones): 200M spins/round is ~0.2-1 s; 300
                    // rounds is minutes — past that the holder is wedged
                    // no matter what it claims to be doing, and spinning
                    // longer only burns the core (and, with IRQs masked,
                    // blocks that core's slice forever: the wb18/19
                    // SCHEDULER freeze panic). Panic with the trail
                    // instead (existing deadlock diagnostic below).
                    if round > 300 {
                        let holder_cpu = self.holder_cpu.load(Ordering::Relaxed);
                        let holder_wait_on = if (holder_cpu as usize) < SPIN_WAIT_ON.len() {
                            SPIN_WAIT_ON[holder_cpu as usize].load(Ordering::Relaxed)
                        } else {
                            0
                        };
                        panic!(
                            "SPIN WAIT EXPIRED on {:#x} after {} rounds my_cpu={} (holder_cpu={} holder_waiting_on={:#x} caller={}:{})",
                            self as *const _ as usize,
                            round,
                            my_cpu,
                            holder_cpu,
                            holder_wait_on,
                            caller_loc.file(),
                            caller_loc.line(),
                        );
                    }
                    // A holder that is not itself blocked on another lock is
                    // merely slow (e.g. fork copying a large address space
                    // under process.lock()): keep waiting and re-check later
                    // instead of panicking on a false positive. A true AB-BA
                    // cycle has the holder spinning on a second lock, which
                    // SPIN_WAIT_ON[holder] records.
                    let holder_cpu_pre = self.holder_cpu.load(Ordering::Relaxed);
                    let holder_wait_pre = if (holder_cpu_pre as usize) < SPIN_WAIT_ON.len() {
                        SPIN_WAIT_ON[holder_cpu_pre as usize].load(Ordering::Relaxed)
                    } else {
                        0
                    };
                    if holder_wait_pre != 0 && holder_wait_pre != self as *const _ as usize {
                        // Holder waits on a THIRD lock: not a proven cycle
                        // through this lock (AB-BA needs holder_wait == self).
                        // Chains A->B->C are legitimate lock convoys under
                        // load (e.g. tick dispatch waiting on a thread lock
                        // whose holder waits on SCHEDULER-adjacent locks
                        // briefly); panicking here killed healthy CPUs.
                        // Keep waiting; the 300-round hard bound above
                        // still panics true wedges.
                        spins = 0;
                        continue;
                    }
                    if holder_wait_pre == 0 {
                        slow_rounds += 1;
                        if slow_rounds < 60 {
                            spins = 0;
                            // Holder made no progress for a full round
                            // (200M spins): it may be a preemptible thread
                            // displaced on THIS cpu by the very context
                            // now spinning (the SCHEDULER deadlock class —
                            // tick handler holds SCHEDULER, spins on a heap
                            // lock whose holder waits for a tick). Restore
                            // the caller's interrupt state for this pause
                            // so a timer tick can reschedule it. Short
                            // contention above keeps plain irqsave
                            // semantics (IF off while spinning/holding);
                            // interrupt-context callers (entry IF=0) are
                            // unaffected.
                            hooks::irq_restore(saved_flags);
                            spin_loop();
                            let _ = hooks::irq_save();
                            continue;
                        }
                        // Holder neither progressing nor waiting on a
                        // lock for minutes: wedged holder (parked with
                        // lock held, or spinning on a device). Panic
                        // with full holder trail below (slow_rounds
                        // path falls through to the deadlock panic).
                    }
                    let mut end = 0;
                    while end < self.name.len() && self.name[end] != 0 {
                        end += 1;
                    }
                    let name_str = core::str::from_utf8(&self.name[..end]).unwrap_or("?");
                    let h_line = self.holder_line.load(Ordering::Relaxed);
                    let h_file_ptr = self.holder_file.load(Ordering::Relaxed) as *const u8;
                    let h_file_len = self.holder_file_len.load(Ordering::Relaxed) as usize;
                    let h_file = if h_file_ptr.is_null() {
                        "?"
                    } else {
                        core::str::from_utf8(unsafe {
                            core::slice::from_raw_parts(h_file_ptr, h_file_len)
                        })
                        .unwrap_or("?")
                    };
                    let holder_cpu = self.holder_cpu.load(Ordering::Relaxed);
                    let holder_wait_on = if (holder_cpu as usize) < SPIN_WAIT_ON.len() {
                        SPIN_WAIT_ON[holder_cpu as usize].load(Ordering::Relaxed)
                    } else {
                        0
                    };
                    let (dc_held, dc_holder) = hooks::debugcon_state();
                    panic!(
                        "SPIN DEADLOCK on {:#x} ({}) my_cpu={} my_rip={:#x} caller={}:{} holder_cpu={} holder_rip={:#x} holder_line={} holder_file={} holder_waiting_on={:#x} debugcon_held={} debugcon_holder={}",
                        self as *const _ as usize,
                        name_str,
                        my_cpu,
                        my_rip,
                        caller_loc.file(),
                        caller_loc.line(),
                        holder_cpu,
                        self.holder_rip.load(Ordering::Relaxed),
                        h_line,
                        h_file,
                        holder_wait_on,
                        dc_held,
                        dc_holder,
                    );
                }
                spin_loop();
            }
            let _ = hooks::irq_save();
        }

        self.holder_cpu
            .store(hooks::cpu_id() as u8, Ordering::Relaxed);
        self.holder_tid
            .store(hooks::tid(), Ordering::Relaxed);
        self.holder_line.store(caller_loc.line(), Ordering::Relaxed);
        // Diagnostic-only holder detail (fields stay; zeroed when off).
        #[cfg(feature = "diag")]
        {
            // arch-seam: no `Arch` method for reading caller return addr.
            let caller_rip: u64 = hooks::caller_rip();
            self.holder_rip.store(caller_rip, Ordering::Relaxed);
            self.holder_file
                .store(caller_loc.file().as_ptr() as u64, Ordering::Relaxed);
            self.holder_file_len
                .store(caller_loc.file().len() as u32, Ordering::Relaxed);
        }
        self.holder_ready.store(true, Ordering::Release);
        let acquired_cpu = hooks::cpu_id() as usize;
        if acquired_cpu < SPIN_WAIT_ON.len() {
            SPIN_WAIT_ON[acquired_cpu].store(0, Ordering::Relaxed);
            SPIN_WAIT_NAME[acquired_cpu].store(0, Ordering::Relaxed);
            SPIN_HOLDER_CPU[acquired_cpu].store(u8::MAX, Ordering::Relaxed);
            SPIN_HOLDER_TID[acquired_cpu].store(0, Ordering::Relaxed);
            SPIN_HOLDER_RIP[acquired_cpu].store(0, Ordering::Relaxed);
            SPIN_HOLDER_LINE[acquired_cpu].store(0, Ordering::Relaxed);
        }
        // lockdep: this lock is now held; remember the exact chain slot
        // so the guard clears it on release (even after migration).
        #[cfg(feature = "lockdep")]
        let lockdep_slot = crate::lockdep::push_held(lockdep_class, caller_loc);

        SpinLockGuard {
            lock: self,
            saved_interrupt_state: saved_flags,
            #[cfg(feature = "lockdep")]
            lockdep_slot,
        }
    }

    /// Raw pointer to the guarded data, for intrusive-container code
    /// (the scheduler RB tree) that must reach fields without taking
    /// the lock again. Callers must hold whatever exclusion makes this
    /// safe (the run-queue lock) and never deref concurrently with a
    /// guard holder on another CPU.
    pub fn data_ptr(&self) -> *mut T {
        self.data.get()
    }

    pub fn is_locked(&self) -> bool {
        self.is_locked.load(Ordering::Relaxed)
    }

    pub fn is_locked_by_current_cpu(&self) -> bool {
        let cpu_id = hooks::cpu_id() as u8;
        self.is_locked.load(Ordering::Acquire)
            && self.holder_ready.load(Ordering::Acquire)
            && self.holder_cpu.load(Ordering::Relaxed) == cpu_id
    }

    pub fn holder_tid(&self) -> u64 {
        self.holder_tid.load(Ordering::Relaxed)
    }

    pub fn holder_cpu(&self) -> u8 {
        self.holder_cpu.load(Ordering::Relaxed)
    }

    pub fn holder_line(&self) -> u32 {
        self.holder_line.load(Ordering::Relaxed)
    }

    pub fn holder_rip(&self) -> u64 {
        self.holder_rip.load(Ordering::Relaxed)
    }

    #[track_caller]
    pub fn try_lock(&self) -> Option<SpinLockGuard<'_, T>> {
        // lockdep: resolve the class so the held chain stays accurate
        // (try_lock cannot block, so it is never graph-checked).
        #[cfg(feature = "lockdep")]
        let lockdep_class = crate::lockdep::class_of(
            &self.lockdep_class,
            self as *const _ as usize,
            self.name.as_ptr() as usize,
        );
        let saved_flags = hooks::irq_save();
        if self
            .is_locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            // ponytail: track holder so deadlock diagnostics stay accurate;
            // previously try_lock left stale holder_cpu/holder_rip.
            self.holder_cpu
                .store(hooks::cpu_id() as u8, Ordering::Relaxed);
            // Same order as lock(): cpu, tid, rip, line, file. Without the
            // tid every tick-path try-acquired hold reports a stale/0 tid
            // to the RAWSPIN dump and deadlock panics (DESIGN §2.4).
            self.holder_tid
                .store(hooks::tid(), Ordering::Relaxed);
            let tloc = core::panic::Location::caller();
            self.holder_line.store(tloc.line(), Ordering::Relaxed);
            // Diagnostic-only holder detail (fields stay; zeroed when off).
            #[cfg(feature = "diag")]
            {
                // arch-seam: no `Arch` method for reading caller return addr.
                let caller_rip: u64 = hooks::caller_rip();
                self.holder_rip.store(caller_rip, Ordering::Relaxed);
                self.holder_file
                    .store(tloc.file().as_ptr() as u64, Ordering::Relaxed);
                self.holder_file_len
                    .store(tloc.file().len() as u32, Ordering::Relaxed);
            }
            self.holder_ready.store(true, Ordering::Release);
            let acquired_cpu = hooks::cpu_id() as usize;
            if acquired_cpu < SPIN_WAIT_ON.len() {
                SPIN_WAIT_ON[acquired_cpu].store(0, Ordering::Relaxed);
                SPIN_WAIT_NAME[acquired_cpu].store(0, Ordering::Relaxed);
                SPIN_HOLDER_CPU[acquired_cpu].store(u8::MAX, Ordering::Relaxed);
                SPIN_HOLDER_TID[acquired_cpu].store(0, Ordering::Relaxed);
                SPIN_HOLDER_RIP[acquired_cpu].store(0, Ordering::Relaxed);
                SPIN_HOLDER_LINE[acquired_cpu].store(0, Ordering::Relaxed);
            }
            #[cfg(feature = "lockdep")]
            let lockdep_slot = crate::lockdep::push_held(lockdep_class, tloc);
            Some(SpinLockGuard {
                lock: self,
                saved_interrupt_state: saved_flags,
                #[cfg(feature = "lockdep")]
                lockdep_slot,
            })
        } else {
            hooks::irq_restore(saved_flags);
            None
        }
    }

    /// Forcibly unlocks the spinlock.
    ///
    /// # Safety
    /// This violates mutual exclusion. It should ONLY be used in a fatal
    /// panic situation where the kernel is halting and we need to bypass
    /// a deadlocked print macro.
    pub unsafe fn force_unlock(&self) {
        // Clear the holder record too, not just is_locked: the reentry
        // detector (and lockdep) key off holder_cpu, so a panic handler
        // that force-unlocks and then prints would re-trip SAME-CPU
        // REENTRY and lose the original panic message (observed on a
        // simultaneous two-CPU panic in chromium_fedora_probe). RawSpinLock
        // already clears all four.
        self.holder_ready.store(false, Ordering::Release);
        self.holder_cpu.store(u8::MAX, Ordering::Relaxed);
        self.holder_line.store(0, Ordering::Relaxed);
        self.holder_rip.store(0, Ordering::Relaxed);
        self.is_locked
            .store(false, core::sync::atomic::Ordering::Release);
    }
}

/// An RAII guard that manages the lock state.
/// When the guard goes out of scope, the lock is automatically released
pub struct SpinLockGuard<'a, T> {
    lock: &'a SpinLock<T>,
    saved_interrupt_state: u64,
    /// Exact held-chain slot pushed at acquire time, cleared on release.
    #[cfg(feature = "lockdep")]
    lockdep_slot: Option<(u8, u8)>,
}

impl<'a, T> Deref for SpinLockGuard<'a, T> {
    type Target = T;
    fn deref(&self) -> &Self::Target {
        unsafe { &*self.lock.data.get() }
    }
}

impl<'a, T> DerefMut for SpinLockGuard<'a, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<'a, T> Drop for SpinLockGuard<'a, T> {
    fn drop(&mut self) {
        // lockdep: the held-chain entry is valid until the lock is
        // released; clear exactly the slot this guard claimed.
        #[cfg(feature = "lockdep")]
        crate::lockdep::pop_held(
            self.lockdep_slot,
            self.lock.lockdep_class.load(Ordering::Relaxed),
        );
        // Clear holder metadata before releasing the lock so that any check by
        // this CPU (or any other CPU once unlocked) sees holder as MAX.
        // Drop marks metadata not-ready before clearing it, so a contender
        // cannot read a half-cleared holder or the next holder's partial state.
        self.lock.holder_ready.store(false, Ordering::Release);
        // holder_tid FIRST: a re-acquire racing this drop (holder
        // preempted mid-drop, rescheduled, re-locks) must not read a
        // stale tid==me and false-fire the reentry panic (v104dem).
        self.lock.holder_tid.store(0, Ordering::Relaxed);
        self.lock.holder_cpu.store(u8::MAX, Ordering::Relaxed);
        self.lock.holder_rip.store(0, Ordering::Relaxed);
        self.lock.holder_line.store(0, Ordering::Relaxed);
        self.lock.holder_file.store(0, Ordering::Relaxed);
        self.lock.holder_file_len.store(0, Ordering::Relaxed);
        // Release the lock. Release ordering ensures all previous memory writes
        // are visible to other cores before they see the lock as unlocked.
        self.lock.is_locked.store(false, Ordering::Release);

        hooks::irq_restore(self.saved_interrupt_state);
    }
}

/// Cache-line padding wrapper for statics whose elements are hammered by
/// different CPUs (false-sharing guard). Ferrite shape
/// (`kernel/src/sync.rs` CachePadded): `#[repr(C, align(64))]` tuple
/// struct, transparent `Deref`/`DerefMut`, no `into_inner` (` .0` is the
/// escape hatch). Used for `sched::RQS`: without it adjacent per-CPU
/// run-queue locks share a line, so one CPU's acquire invalidates a
/// peer's line on every pick/enqueue.
#[repr(C, align(64))]
pub struct CachePadded<T>(pub T);

impl<T> CachePadded<T> {
    pub const fn new(v: T) -> Self {
        Self(v)
    }
}

impl<T> Deref for CachePadded<T> {
    type Target = T;
    #[inline(always)]
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T> DerefMut for CachePadded<T> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut T {
        &mut self.0
    }
}

// ---- RawSpinLock: no IRQ masking (Ferrite sync.rs tier 2) ----
//
// For locks taken only from process context (never from tick/PF/IRQ
// handlers): waiters spin with interrupts ENABLED, so the LAPIC timer
// keeps firing while a core waits. DragOS's cli-always SpinLock above
// starves the tick under contention (measured tick-delivery bursts of
// 4.5-7.3ms under Firefox load). Debug-build contract mirrors Ferrite:
// never acquire from interrupt context (in_irq check via IF state is
// the caller's responsibility; holder tracking still catches reentry).

pub struct RawSpinLock<T> {
    is_locked: AtomicBool,
    holder_cpu: AtomicU8,
    /// TEMP-DIAG (guard leak hunt): holder tid tagged at acquire.
    holder_tid: AtomicU64,
    holder_line: AtomicU32,
    holder_rsp: AtomicU64,
    holder_file: AtomicU64,
    holder_file_len: AtomicU32,
    name: [u8; 32],
    /// Lockdep class id (0 = untracked); see `SpinLock::lockdep_class`.
    #[cfg(feature = "lockdep")]
    lockdep_class: AtomicU16,
    data: UnsafeCell<T>,
}

unsafe impl<T: Send> Sync for RawSpinLock<T> {}
unsafe impl<T: Send> Send for RawSpinLock<T> {}

impl<T> RawSpinLock<T> {
    pub const fn new(data: T) -> Self {
        Self {
            is_locked: AtomicBool::new(false),
            holder_cpu: AtomicU8::new(u8::MAX),
            holder_tid: AtomicU64::new(0),
            holder_line: AtomicU32::new(0),
            holder_rsp: AtomicU64::new(0),
            holder_file: AtomicU64::new(0),
            holder_file_len: AtomicU32::new(0),
            name: Self::make_name("unnamed"),
            #[cfg(feature = "lockdep")]
            lockdep_class: AtomicU16::new(0),
            data: UnsafeCell::new(data),
        }
    }

    pub const fn named(name: &'static str, data: T) -> Self {
        Self {
            is_locked: AtomicBool::new(false),
            holder_cpu: AtomicU8::new(u8::MAX),
            holder_tid: AtomicU64::new(0),
            holder_line: AtomicU32::new(0),
            holder_rsp: AtomicU64::new(0),
            holder_file: AtomicU64::new(0),
            holder_file_len: AtomicU32::new(0),
            name: Self::make_name(name),
            #[cfg(feature = "lockdep")]
            lockdep_class: AtomicU16::new(0),
            data: UnsafeCell::new(data),
        }
    }

    const fn make_name(s: &str) -> [u8; 32] {
        let bytes = s.as_bytes();
        let mut buf = [0u8; 32];
        let mut i = 0;
        while i < bytes.len() && i < 31 {
            buf[i] = bytes[i];
            i += 1;
        }
        buf
    }

    #[track_caller]
    pub fn lock(&self) -> RawSpinLockGuard<'_, T> {
        let caller_loc = core::panic::Location::caller();
        // lockdep: IRQ state at the caller (RawSpinLock does not mask), and
        // this lock's class (cached after the first acquisition).
        #[cfg(feature = "lockdep")]
        let lockdep_irq_enabled = hooks::irq_enabled();
        #[cfg(feature = "lockdep")]
        let lockdep_class = crate::lockdep::class_of(
            &self.lockdep_class,
            self as *const _ as usize,
            self.name.as_ptr() as usize,
        );
        #[cfg(feature = "lockdep")]
        let mut lockdep_checked = false;
        // Ferrite shape: NO same-CPU reentry panic here. Raw holders
        // are preemptible (IF=1), so holder_cpu==my_cpu during a spin
        // usually means "holder scheduled out, we are a different
        // thread on the same CPU" — legitimate contention, and the
        // old check panicked on exactly that (DSO_CACHE under clone
        // bursts). True same-thread reentry becomes a bounded-spin
        // deadlock panic below instead of an instant false panic.
        let mut spins: u64 = 0;
        let mut svc: u64 = 0;
        loop {
            // Sample + cli BEFORE the CAS attempt (tier-1 shape at
            // spinlock.rs:82; a post-CAS cli still leaves a tick
            // window between CAS and cli). Under cli: single CAS,
            // then tag holder fields and build the guard, then
            // restore IF. On CAS failure IF is restored and the
            // yield-spin tail below runs before the next attempt.
            // This matters because a preemptible holder dispatched
            // out between CAS and tagging (guardless) can be
            // exec-purged as a Runnable sibling (mark_dead path in
            // purge_threads_from_queues): erased, never resumed,
            // guard never constructed, Drop never runs — the lock
            // wedges under the previous holder's cleared fields
            // (FF FRAME_TO_KEY incident). With IF=0 across the
            // whole attempt this thread stays RUNNING until the
            // guard exists; purge then takes boundary death. The
            // guard is returned with IF restored, so the holder
            // remains preemptible during the hold (tier-2 design);
            // this closes only the acquire window and masks no
            // real deadlock.
            let saved_flags = hooks::irq_save();
            if self
                .is_locked
                .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                self.holder_cpu
                    .store(hooks::cpu_id() as u8, Ordering::Relaxed);
                // TEMP-DIAG (guard leak hunt): tag holder tid.
                self.holder_tid
                    .store(hooks::tid(), Ordering::Relaxed);
                self.holder_line.store(caller_loc.line(), Ordering::Relaxed);
                // Diagnostic-only holder detail (fields stay; zeroed when off).
                #[cfg(feature = "diag")]
                {
                    // arch-seam: no `Arch` method for reading RSP.
                    let rsp: u64 = hooks::rsp();
                    self.holder_rsp.store(rsp, Ordering::Relaxed);
                    self.holder_file
                        .store(caller_loc.file().as_ptr() as u64, Ordering::Relaxed);
                    self.holder_file_len
                        .store(caller_loc.file().len() as u32, Ordering::Relaxed);
                }
                // lockdep: now held; record the exact chain slot while
                // still non-preemptible so chain order stays exact.
                #[cfg(feature = "lockdep")]
                let lockdep_slot = crate::lockdep::push_held(lockdep_class, caller_loc);
                hooks::irq_restore(saved_flags);
                return RawSpinLockGuard {
                    lock: self,
                    #[cfg(feature = "lockdep")]
                    lockdep_slot,
                };
            }
            hooks::irq_restore(saved_flags);
            // lockdep: one dependency check per contended acquisition,
            // before this lock is taken (held chain = pre-acquire set).
            #[cfg(feature = "lockdep")]
            if !lockdep_checked {
                lockdep_checked = true;
                crate::lockdep::on_contend(lockdep_class, caller_loc, lockdep_irq_enabled);
            }
            while self.is_locked.load(Ordering::Relaxed) {
                spins += 1;
                svc += 1;
                if svc & (hooks::service_interval() - 1) == 0
                    && !hooks::irq_enabled()
                {
                    hooks::service_ipi();
                }
                // Preemptible holders (IF=1) can be scheduled out for
                // arbitrarily long under load; a fixed spin budget
                // panics on healthy contention (FRAME_TO_KEY under
                // FF clone bursts). Yield a slice periodically so
                // the holder reliably gets a CPU — the same idiom
                // block_current_thread uses (sti; int 0x81). Never
                // yields with IRQs masked (IRQ-context holders stay
                // bounded-spin as before).
                // A bare yield is NOT enough (ffh_v12 FRAME_ALLOCATOR
                // wedge): the tick path re-dispatches the spinning
                // waiter forever. The MIN_RUN gate ignores yields
                // <750us after dispatch, and once it opens, CFS
                // re-picks the waiter because enqueue's lag-floor
                // clamp equalizes vruntimes and the (vruntime, tid)
                // tree order then favors the waiter (tid6 < holder
                // tid80, alone in RQ2). So charge the waiter
                // vruntime BEFORE yielding (spin-waiting burned
                // that CPU): 4096 units (one 4ms nice-0 slice)
                // doubling per round to a 256ms cap puts its
                // vruntime above the descheduled holder's within a
                // few rounds; the enqueue clamp only ever raises
                // vruntime, so the charge survives requeue. Parking
                // the waiter in Sleep slices (SleepMutex-style) was
                // rejected here: RawSpinLock waiters legitimately
                // hold OUTER locks the holder may need (mm READ in
                // the fault path, process.lock in syscalls), while
                // a yield is one preemption-equivalent slice.
                //
                // Safety: CAS-failure path only — no guard held, IF
                // already restored above. The charge takes ONLY the
                // current thread's own lock via try_lock (never
                // blocking, AGENTS §1 innermost); if an outer context
                // or a peer holds it, the charge is skipped that
                // round and the plain yield still runs. Must NOT use
                // sched_account: it also takes process.lock(), which
                // a with_current_process caller may already hold on
                // this CPU (same-CPU reentry deadlock).
                if spins % 1_000_000 == 0 && hooks::irq_enabled() {
                    // Same-thread reentry detector (SleepMutex shape):
                    // holder_tid == my tid means THIS thread already
                    // holds the lock further up its stack -- spinning
                    // can never succeed. Name both sites and panic
                    // instead of burning the 2B budget (ffh_v37/v38
                    // self-spin samples: waiter_cpu==holder_cpu).
                    {
                        let me_tid = hooks::tid();
                        let ht = self.holder_tid.load(Ordering::Relaxed);
                        if me_tid != 0 && ht == me_tid {
                            panic!(
                                "RAWSPIN REENTRY on {:#x} ({}): my_tid={} holder_line={} caller={}:{}",
                                self as *const _ as usize,
                                core::str::from_utf8(&self.name[..self.name.iter().position(|&b| b == 0).unwrap_or(self.name.len())]).unwrap_or("?"),
                                me_tid,
                                self.holder_line.load(Ordering::Relaxed),
                                caller_loc.file(),
                                caller_loc.line()
                            );
                        }
                    }
                    hooks::yield_now(spins);
                }
                // TEMP-DIAG dump block: entire 50M-spin RAWSPIN-DIAG dump
                // (holder scan, CPUS/RQ/WQ snapshots, pb_tag) gated as ONE
                // block under `diag` -- it does allocs + try_locks in a
                // spin tail. Fields it reads stay in the structs.
                #[cfg(feature = "diag")]
                if spins == 50_000_000 {
                    hooks::holder_dump(&hooks::HolderInfo {
                        lock_addr: self as *const _ as usize,
                        name: self.name,
                        holder_cpu: self.holder_cpu.load(Ordering::Relaxed),
                        holder_tid: self.holder_tid.load(Ordering::Relaxed),
                        holder_rsp: self.holder_rsp.load(Ordering::Relaxed),
                        holder_line: self.holder_line.load(Ordering::Relaxed),
                        holder_file_ptr: self.holder_file.load(Ordering::Relaxed),
                        holder_file_len: self.holder_file_len.load(Ordering::Relaxed),
                        spins,
                    });
                }
                if spins > 2_000_000_000 {
                    let mut end = 0;
                    while end < self.name.len() && self.name[end] != 0 {
                        end += 1;
                    }
                    let name_str = core::str::from_utf8(&self.name[..end]).unwrap_or("?");
                    let hf_len = self.holder_file_len.load(Ordering::Relaxed) as usize;
                    let hf_ptr = self.holder_file.load(Ordering::Relaxed) as *const u8;
                    let hf = if hf_ptr.is_null() || hf_len == 0 {
                        "?"
                    } else {
                        // SAFETY: holder_file points at a static str
                        // (Location::file) recorded at acquire time.
                        unsafe { core::str::from_utf8_unchecked(core::slice::from_raw_parts(hf_ptr, hf_len)) }
                    };
                    panic!(
                        "RAW SPIN DEADLOCK on {:#x} ({}) my_cpu={} caller={}:{} holder_cpu={} holder={}:{}",
                        self as *const _ as usize,
                        name_str,
                        hooks::cpu_id(),
                        caller_loc.file(),
                        caller_loc.line(),
                        self.holder_cpu.load(Ordering::Relaxed),
                        hf,
                        self.holder_line.load(Ordering::Relaxed),
                    );
                }
                spin_loop();
            }
        }
    }


    #[track_caller]
    pub fn try_lock(&self) -> Option<RawSpinLockGuard<'_, T>> {
        // lockdep: resolve the class so the held chain stays accurate
        // (try_lock cannot block, so it is never graph-checked).
        #[cfg(feature = "lockdep")]
        let lockdep_class = crate::lockdep::class_of(
            &self.lockdep_class,
            self as *const _ as usize,
            self.name.as_ptr() as usize,
        );
        // Sample + cli BEFORE the CAS (see lock()): tag + guard are
        // built under cli, IF restored on both outcomes.
        let saved_flags = hooks::irq_save();
        if self
            .is_locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            self.holder_cpu
                .store(hooks::cpu_id() as u8, Ordering::Relaxed);
            self.holder_tid
                .store(hooks::tid(), Ordering::Relaxed);
            self.holder_line
                .store(core::panic::Location::caller().line(), Ordering::Relaxed);
            // Diagnostic-only holder detail (fields stay; zeroed when off).
            #[cfg(feature = "diag")]
            {
                // arch-seam: no `Arch` method for reading RSP.
                let rsp: u64 = hooks::rsp();
                self.holder_rsp.store(rsp, Ordering::Relaxed);
                self.holder_file
                    .store(core::panic::Location::caller().file().as_ptr() as u64, Ordering::Relaxed);
                self.holder_file_len
                    .store(core::panic::Location::caller().file().len() as u32, Ordering::Relaxed);
            }
            // lockdep: push while still non-preemptible (chain order exact).
            #[cfg(feature = "lockdep")]
            let lockdep_slot =
                crate::lockdep::push_held(lockdep_class, core::panic::Location::caller());
            hooks::irq_restore(saved_flags);
            Some(RawSpinLockGuard {
                lock: self,
                #[cfg(feature = "lockdep")]
                lockdep_slot,
            })
        } else {
            hooks::irq_restore(saved_flags);
            None
        }
    }

    pub fn data_ptr(&self) -> *mut T {
        self.data.get()
    }

    pub fn is_locked(&self) -> bool {
        self.is_locked.load(Ordering::Relaxed)
    }
    /// TEMP-DIAG (guard leak hunt): holder tid tagged at acquire.
    pub fn holder_tid(&self) -> u64 {
        self.holder_tid.load(Ordering::Relaxed)
    }
    /// TEMP-DIAG: holder CPU of the current hold (u8::MAX = unlocked).
    pub fn holder_cpu(&self) -> u8 {
        self.holder_cpu.load(Ordering::Relaxed)
    }
    /// TEMP-DIAG: holder RSP of the current hold (0 = not tagged).
    pub fn holder_rsp(&self) -> u64 {
        self.holder_rsp.load(Ordering::Relaxed)
    }
    /// TEMP-DIAG (guard leak hunt): acquisition line of current hold.
    pub fn holder_line(&self) -> u32 {
        self.holder_line.load(Ordering::Relaxed)
    }
    pub fn is_locked_by_current_cpu(&self) -> bool {
        let cpu_id = hooks::cpu_id() as u8;
        self.is_locked.load(Ordering::Acquire) && self.holder_cpu.load(Ordering::Relaxed) == cpu_id
    }

    /// Forcibly unlocks (panic path only, mirrors SpinLock::force_unlock).
    ///
    /// # Safety
    /// Violates mutual exclusion; panic/halt contexts only.
    pub unsafe fn force_unlock(&self) {
        self.holder_cpu.store(u8::MAX, Ordering::Relaxed);
        self.holder_line.store(0, Ordering::Relaxed);
        self.holder_rsp.store(0, Ordering::Relaxed);
        self.is_locked.store(false, Ordering::Release);
    }
}

pub struct RawSpinLockGuard<'a, T> {
    lock: &'a RawSpinLock<T>,
    /// Exact held-chain slot pushed at acquire time, cleared on release.
    #[cfg(feature = "lockdep")]
    lockdep_slot: Option<(u8, u8)>,
}

impl<'a, T> Deref for RawSpinLockGuard<'a, T> {
    type Target = T;
    fn deref(&self) -> &Self::Target {
        unsafe { &*self.lock.data.get() }
    }
}

impl<'a, T> DerefMut for RawSpinLockGuard<'a, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<'a, T> Drop for RawSpinLockGuard<'a, T> {
    fn drop(&mut self) {
        // lockdep: clear exactly the held-chain slot this guard claimed
        // (the guard may be dropped on a different CPU after migration).
        #[cfg(feature = "lockdep")]
        crate::lockdep::pop_held(
            self.lockdep_slot,
            self.lock.lockdep_class.load(Ordering::Relaxed),
        );
        self.lock.holder_tid.store(0, Ordering::Relaxed);
        self.lock.holder_cpu.store(u8::MAX, Ordering::Relaxed);
        self.lock.holder_line.store(0, Ordering::Relaxed);
        self.lock.holder_rsp.store(0, Ordering::Relaxed);
        self.lock.is_locked.store(false, Ordering::Release);
    }
}

// ---- SleepMutex: sleeping lock for holds across I/O (Ferrite tier 3) ----
//
// Contenders park in 1-tick Sleep slices (wake_expired_waiters) instead
// of spinning, falling back to spin when they cannot sleep (interrupts
// disabled — tick/PF/IRQ context — or no current thread: early boot).
// Never usable from interrupt context for the sleeping path; the spin
// fallback keeps those contexts correct albeit contended.

pub struct SleepMutex<T> {
    is_locked: AtomicBool,
    holder_cpu: AtomicU8,
    // Holder identity for the reentry check. CPU alone is NOT identity:
    // SleepMutex holds are preemptible and routinely park in I/O slices
    // with IF=1, so a *different* thread on the same CPU legitimately
    // contends (journal holder at ext4 sync_all line 341 parked in jbd2
    // commit while a second fsync thread on cpu2 hit the old cpu-keyed
    // check and panicked). 0 = unknown (no current thread at acquire,
    // e.g. early boot); real tids start at 1 (tasks::next_tid).
    holder_tid: AtomicU64,
    holder_line: AtomicU32,
    name: [u8; 32],
    data: UnsafeCell<T>,
}

/// Diag: which SleepMutex a thread is parked on, indexed by tid & 63:
/// (tid, lock address, holder tid). Written by the park loop, read by the
/// blocked-thread dump so a sleep-loop hang names its lock.
#[cfg(feature = "diag")]
static SLEEP_WAIT_TID: [core::sync::atomic::AtomicU64; 64] =
    [const { core::sync::atomic::AtomicU64::new(0) }; 64];
#[cfg(feature = "diag")]
static SLEEP_WAIT_ADDR: [core::sync::atomic::AtomicU64; 64] =
    [const { core::sync::atomic::AtomicU64::new(0) }; 64];
#[cfg(feature = "diag")]
static SLEEP_WAIT_HOLDER: [core::sync::atomic::AtomicU64; 64] =
    [const { core::sync::atomic::AtomicU64::new(0) }; 64];

/// Diag lookup for the blocked-thread dump: (lock address, holder tid) for
/// `tid`, or (0, 0) when it is not parked on a SleepMutex.
#[cfg(feature = "diag")]
pub fn sleep_wait_of(tid: u64) -> (u64, u64) {
    use core::sync::atomic::Ordering::Relaxed;
    let slot = (tid as usize) & 63;
    if SLEEP_WAIT_TID[slot].load(Relaxed) != tid {
        return (0, 0);
    }
    (
        SLEEP_WAIT_ADDR[slot].load(Relaxed),
        SLEEP_WAIT_HOLDER[slot].load(Relaxed),
    )
}

unsafe impl<T: Send> Sync for SleepMutex<T> {}
unsafe impl<T: Send> Send for SleepMutex<T> {}

impl<T> SleepMutex<T> {
    pub const fn new(data: T) -> Self {
        Self {
            is_locked: AtomicBool::new(false),
            holder_cpu: AtomicU8::new(u8::MAX),
            holder_tid: AtomicU64::new(0),
            holder_line: AtomicU32::new(0),
            name: Self::make_name("unnamed"),
            data: UnsafeCell::new(data),
        }
    }

    pub const fn named(name: &'static str, data: T) -> Self {
        Self {
            is_locked: AtomicBool::new(false),
            holder_cpu: AtomicU8::new(u8::MAX),
            holder_tid: AtomicU64::new(0),
            holder_line: AtomicU32::new(0),
            name: Self::make_name(name),
            data: UnsafeCell::new(data),
        }
    }

    const fn make_name(s: &str) -> [u8; 32] {
        let bytes = s.as_bytes();
        let mut buf = [0u8; 32];
        let mut i = 0;
        while i < bytes.len() && i < 31 {
            buf[i] = bytes[i];
            i += 1;
        }
        buf
    }

    fn try_acquire(&self, caller_line: u32) -> bool {
        // Sample + cli BEFORE the CAS (see RawSpinLock::lock).
        let saved_flags = hooks::irq_save();
        if self
            .is_locked
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            self.holder_cpu
                .store(hooks::cpu_id() as u8, Ordering::Relaxed);
            // fault_tid: lock-free immutable id (stash, else current's
            // id; 0 if none). Safe under the cli held here: its fallback
            // is try_lock-only, never a blocking CPUS lock.
            self.holder_tid.store(hooks::tid(), Ordering::Relaxed);
            self.holder_line.store(caller_line, Ordering::Relaxed);
            hooks::irq_restore(saved_flags);
            true
        } else {
            hooks::irq_restore(saved_flags);
            false
        }
    }

    #[track_caller]
    pub fn lock(&self) -> SleepMutexGuard<'_, T> {
        let caller_line = core::panic::Location::caller().line();
        if self.try_acquire(caller_line) {
            return SleepMutexGuard { lock: self };
        }
        // Reentry check keyed on holder TID, never on CPU: holders are
        // preemptible/parkable across I/O, so holder_cpu == my_cpu usually
        // means "different thread, same CPU" (legitimate contention the
        // park loop below exists for). Same-thread reentry is still caught
        // exactly: my acquire stored my tid before the guard was handed
        // out, so a nested lock() by this thread reads holder_tid == me.
        // Unknown-tid holders (0) skip the panic rather than false-fire.
        let me_tid = hooks::tid();
        let holder_tid = self.holder_tid.load(Ordering::Relaxed);
        if me_tid != 0 && holder_tid == me_tid && self.holder_cpu.load(Ordering::Relaxed) != u8::MAX {
            let mut end = 0;
            while end < self.name.len() && self.name[end] != 0 {
                end += 1;
            }
            let name_str = core::str::from_utf8(&self.name[..end]).unwrap_or("?");
            panic!(
                "SLEEPMUTEX REENTRY on {:#x} ({}) my_cpu={} my_tid={} holder_tid={} holder_cpu={} holder_line={}",
                self as *const _ as usize,
                name_str,
                hooks::cpu_id(),
                me_tid,
                holder_tid,
                self.holder_cpu.load(Ordering::Relaxed),
                self.holder_line.load(Ordering::Relaxed),
            );
        }
        // Sleep in 1-tick slices while we can (process context with a
        // current thread and IRQs enabled); spin otherwise (tick/PF/IRQ
        // context, early boot). Sleeping here holds NO locks.
        let can_sleep = hooks::irq_enabled() && hooks::has_current_thread();
        let mut svc: u64 = 0;
        let mut backoff: u64 = 1;
        loop {
            if self.try_acquire(caller_line) {
                return SleepMutexGuard { lock: self };
            }
            if can_sleep {
                #[cfg(feature = "diag")]
                {
                    use core::sync::atomic::Ordering::Relaxed;
                    let slot = (me_tid as usize) & 63;
                    SLEEP_WAIT_TID[slot].store(me_tid, Relaxed);
                    SLEEP_WAIT_ADDR[slot].store(self as *const _ as u64, Relaxed);
                    SLEEP_WAIT_HOLDER[slot]
                        .store(self.holder_tid.load(Relaxed), Relaxed);
                }
                let now = hooks::ticks();
                hooks::sleep_ticks(now.wrapping_add(backoff));
                backoff = (backoff.saturating_mul(2)).min(16);
            } else {
                svc += 1;
                if svc & (hooks::service_interval() - 1) == 0 {
                    hooks::service_ipi();
                }
                spin_loop();
            }
        }
    }

    /// Force-release when `tid` is the recorded holder (thread-exit
    /// teardown: guards in abandoned syscall frames never drop, so
    /// a holder dying mid-transfer would wedge the lock forever).
    /// Atomic stores only -- safe from any context.
    pub fn release_if_holder(&self, tid: u64) {
        if tid != 0 && self.holder_tid.load(Ordering::Relaxed) == tid {
            self.holder_tid.store(0, Ordering::Relaxed);
            self.holder_cpu.store(u8::MAX, Ordering::Relaxed);
            self.holder_line.store(0, Ordering::Relaxed);
            self.is_locked.store(false, Ordering::Release);
        }
    }

    pub fn try_lock(&self) -> Option<SleepMutexGuard<'_, T>> {
        let line = core::panic::Location::caller().line();
        if self.try_acquire(line) {
            Some(SleepMutexGuard { lock: self })
        } else {
            None
        }
    }

    pub fn data_ptr(&self) -> *mut T {
        self.data.get()
    }

    pub fn is_locked(&self) -> bool {
        self.is_locked.load(Ordering::Relaxed)
    }
}

pub struct SleepMutexGuard<'a, T> {
    lock: &'a SleepMutex<T>,
}

impl<'a, T> Deref for SleepMutexGuard<'a, T> {
    type Target = T;
    fn deref(&self) -> &Self::Target {
        unsafe { &*self.lock.data.get() }
    }
}

impl<'a, T> DerefMut for SleepMutexGuard<'a, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<'a, T> Drop for SleepMutexGuard<'a, T> {
    fn drop(&mut self) {
        // holder_tid FIRST (see SpinLockGuard drop): avoids the
        // stale-tid false reentry panic when the holder is
        // preempted mid-drop and re-acquires on another CPU.
        self.lock.holder_tid.store(0, Ordering::Relaxed);
        self.lock.holder_cpu.store(u8::MAX, Ordering::Relaxed);
        self.lock.holder_line.store(0, Ordering::Relaxed);
        self.lock.is_locked.store(false, Ordering::Release);
    }
}
